//! Short, atomic workspace operations for execution and restart recovery.

use super::{WorkspaceDatabase, db_error, encode_json, insert_event};
use crate::workspace::{
    session::SessionId,
    turn::{FailureEvent, FinalMessage, StateEvent, TextEvent, TurnId, TurnUpdate},
};
use ethos_core::{Error, ErrorCode};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

const MAX_DELTA_BYTES: usize = 64 * 1024;

fn invalid_transition() -> Error {
    Error::new(
        ErrorCode::InvalidRequest,
        "invalid turn or request transition",
    )
}

impl WorkspaceDatabase {
    pub(in crate::workspace) fn update_turn(
        &mut self,
        session: SessionId,
        turn: TurnId,
        update: TurnUpdate<'_>,
    ) -> Result<(), Error> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let session = session.to_string();
        let turn = turn.to_string();
        let state: String = tx
            .query_row(
                "SELECT t.state FROM turns t JOIN sessions s ON s.id = t.session_id
             WHERE s.id = ?1 AND t.id = ?2 AND s.active_turn_id = t.id",
                params![session, turn],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(invalid_transition)?;
        apply(&tx, &session, &turn, &state, update)?;
        tx.commit().map_err(db_error)
    }

    pub(in crate::workspace) fn recover_turns(&mut self) -> Result<(), Error> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        // Include requests without a turn. A prepared request may already have left the process.
        tx.execute(
            "UPDATE model_requests SET state = 'unknown', failure_code = 'interrupted',
                    ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE state IN ('prepared', 'streaming')",
            [],
        )
        .map_err(db_error)?;
        let active = {
            let mut statement = tx
                .prepare(
                    "SELECT session_id, id FROM turns
                 WHERE state IN ('queued', 'preparing', 'streaming')",
                )
                .map_err(db_error)?;
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?
        };
        for (session, turn) in active {
            transition(&tx, &session, &turn, "interrupted", Some("restart"))?;
        }
        tx.commit().map_err(db_error)
    }
}

fn apply(
    tx: &Transaction<'_>,
    session: &str,
    turn: &str,
    state: &str,
    update: TurnUpdate<'_>,
) -> Result<(), Error> {
    use TurnUpdate::*;
    let event = |kind, payload: &str| insert_event(tx, session, Some(turn), kind, payload);
    let (next, cause) = match (state, update) {
        ("queued", Prepare) => {
            let original: String = tx
                .query_row(
                    "SELECT payload_json FROM session_events WHERE session_id = ?1 AND turn_id = ?2
                 AND kind = 'user_input_original'",
                    params![session, turn],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            event("user_input_effective", &original)?;
            ("preparing", None)
        }
        ("preparing", StartStreaming { request_id }) => {
            let changed = tx.execute(
                "UPDATE model_requests SET state = 'streaming'
                 WHERE id = ?1 AND turn_id = ?2 AND purpose = 'generation' AND state = 'prepared'
                 AND EXISTS (SELECT 1 FROM context_snapshots WHERE request_id = ?1 AND turn_id = ?2)",
                params![request_id, turn],
            ).map_err(db_error)?;
            if changed != 1 {
                return Err(invalid_transition());
            }
            ("streaming", None)
        }
        ("streaming", Delta(text)) if !text.is_empty() && text.len() <= MAX_DELTA_BYTES => {
            return event("assistant_delta", &encode_json(&TextEvent { text })?);
        }
        (
            "streaming",
            Complete {
                request_id,
                finish_reason,
                usage,
            },
        ) if !finish_reason.trim().is_empty() => {
            let changed = tx.execute(
                "UPDATE model_requests SET state = 'completed', finish_reason = ?3,
                    ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                    input_tokens = ?4, output_tokens = ?5, cached_input_tokens = ?6, reasoning_output_tokens = ?7
                 WHERE id = ?1 AND turn_id = ?2 AND state = 'streaming' AND purpose = 'generation'",
                params![request_id, turn, finish_reason, usage.map(|u| u.input_tokens),
                    usage.map(|u| u.output_tokens), usage.and_then(|u| u.cached_input_tokens),
                    usage.and_then(|u| u.reasoning_output_tokens)],
            ).map_err(db_error)?;
            if changed != 1 {
                return Err(invalid_transition());
            }
            let text: String = tx.query_row(
                "SELECT COALESCE(group_concat(json_extract(payload_json, '$.text'), '' ORDER BY sequence), '')
                 FROM session_events WHERE session_id = ?1 AND turn_id = ?2 AND kind = 'assistant_delta'",
                params![session, turn], |row| row.get(0),
            ).map_err(db_error)?;
            event(
                "assistant_final",
                &encode_json(&FinalMessage {
                    text: &text,
                    finish_reason,
                    truncated: finish_reason == "length",
                })?,
            )?;
            ("completed", None)
        }
        ("queued" | "preparing" | "streaming", Fail { code }) if !code.trim().is_empty() => {
            event("failure", &encode_json(&FailureEvent { code })?)?;
            ("failed", Some(code))
        }
        ("queued" | "preparing" | "streaming", Cancel) => ("cancelled", Some("cancelled")),
        ("queued" | "preparing" | "streaming", Interrupt) => ("interrupted", Some("interrupted")),
        _ => return Err(invalid_transition()),
    };
    if let Some(code) = cause {
        tx.execute(
            "UPDATE model_requests SET state = ?2, failure_code = ?3,
                    ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE turn_id = ?1 AND state IN ('prepared', 'streaming')",
            params![
                turn,
                if next == "failed" {
                    "failed"
                } else {
                    "unknown"
                },
                code
            ],
        )
        .map_err(db_error)?;
    }
    transition(tx, session, turn, next, cause)
}

fn transition(
    tx: &Transaction<'_>,
    session: &str,
    turn: &str,
    state: &str,
    cause: Option<&str>,
) -> Result<(), Error> {
    tx.execute(
        "UPDATE turns SET state = ?2, terminal_cause = ?3,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
        params![turn, state, cause],
    )
    .map_err(db_error)?;
    if matches!(state, "completed" | "cancelled" | "failed" | "interrupted") {
        let released = tx
            .execute(
                "UPDATE sessions SET active_turn_id = NULL WHERE id = ?1 AND active_turn_id = ?2",
                params![session, turn],
            )
            .map_err(db_error)?;
        if released != 1 {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "inconsistent active turn",
            ));
        }
    }
    insert_event(
        tx,
        session,
        Some(turn),
        "turn_state",
        &encode_json(&StateEvent { state, cause })?,
    )
}
