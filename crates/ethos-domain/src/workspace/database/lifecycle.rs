//! Short, atomic workspace operations for execution and restart recovery.

use super::{WorkspaceOwner, db_error, encode_json, insert_event};
use crate::workspace::{
    session::SessionId,
    turn::{
        FailureEvent, FinalMessage, MAX_DELTA_BYTES, StateEvent, TextEvent, TurnId, TurnUpdate,
    },
};
use ethos_core::Error;
use rusqlite::{OptionalExtension, Transaction, params};

fn invalid_transition() -> Error {
    Error::invalid_request("invalid turn or request transition")
}

impl WorkspaceOwner {
    /// Commit a turn update before notifying any followers.
    pub fn update_turn(
        &mut self,
        session: SessionId,
        turn_id: TurnId,
        update: TurnUpdate<'_>,
    ) -> Result<(), Error> {
        let tx = self.database.write_transaction()?;
        let session = session.to_string();
        let turn = turn_id.to_string();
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
        // A stale or competing preparation must never close another attempt.
        let update = if let TurnUpdate::FailPreparation { code, request_id } = update {
            let pending = tx.query_row(
                "SELECT id FROM model_requests WHERE turn_id = ?1 AND state IN ('prepared','streaming')",
                [&turn], |row| row.get::<_, String>(0),
            ).optional().map_err(db_error)?;
            if state != "preparing" || pending.as_deref() != request_id {
                return Err(invalid_transition());
            }
            TurnUpdate::Fail { code }
        } else {
            update
        };
        let published = apply(&tx, &session, &turn, &state, update)?;
        tx.commit().map_err(db_error)?;
        if let Some(state) = published {
            self.notify_turn(turn_id, crate::workspace::turn::terminal(state));
        }
        Ok(())
    }

    /// Reconcile unfinished work before accepting submissions after a restart.
    pub fn recover_turns(&mut self) -> Result<(), Error> {
        let tx = self.database.write_transaction()?;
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
        tx.commit().map_err(db_error)?;
        for (_, changes) in self.turn_changes.drain() {
            changes.send_replace(());
        }
        Ok(())
    }
}

/// Return the resulting state only when a durable event was appended.
fn apply<'a>(
    tx: &Transaction<'_>,
    session: &str,
    turn: &str,
    state: &'a str,
    update: TurnUpdate<'_>,
) -> Result<Option<&'a str>, Error> {
    use TurnUpdate::*;
    let event = |kind, payload: &str| insert_event(tx, session, Some(turn), kind, payload);
    let (next, cause) = match (state, update) {
        ("queued", Prepare(text)) => {
            event("user_input_effective", &encode_json(&TextEvent { text })?)?;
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
        (
            "streaming" | "preparing",
            Output {
                text,
                reasoning,
                output_tokens_estimate,
            },
        ) if text.len() <= MAX_DELTA_BYTES && (state == "streaming" || reasoning) => {
            // Persist the latest cumulative estimate supplied by the runtime.
            let summary = state == "preparing";
            let request: String = tx
                .query_row(
                    "UPDATE model_requests SET output_tokens_estimate = ?2
                 WHERE turn_id=?1 AND purpose=?3 AND state=?4
                 RETURNING id",
                    params![
                        turn,
                        output_tokens_estimate,
                        if summary { "summary" } else { "generation" },
                        if summary { "prepared" } else { "streaming" }
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?
                .ok_or_else(invalid_transition)?;
            // Middleware can suppress all visible text while the provider still did work.
            if text.is_empty() {
                return Ok(None);
            }
            let kind = if reasoning {
                "provider_reasoning"
            } else {
                "assistant_delta"
            };
            let payload = if summary {
                encode_json(&serde_json::json!({"request_id": request, "text": text}))?
            } else {
                encode_json(&TextEvent { text })?
            };
            event(kind, &payload)?;
            return Ok(Some(state));
        }
        ("preparing" | "streaming", RejectResponse { code, result }) if !code.trim().is_empty() => {
            super::ledger::account(
                tx,
                session,
                turn,
                if state == "preparing" {
                    crate::workspace::request::Purpose::Summary
                } else {
                    crate::workspace::request::Purpose::Generation
                },
                result,
            )?;
            event("failure", &encode_json(&FailureEvent { code })?)?;
            ("failed", Some(code))
        }
        ("streaming", Complete(result)) => {
            super::ledger::complete(
                tx,
                session,
                turn,
                crate::workspace::request::Purpose::Generation,
                result,
            )?;
            let finish_reason = result.finish_reason;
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
    transition(tx, session, turn, next, cause)?;
    Ok(Some(next))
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
    if crate::workspace::turn::terminal(state) {
        let released = tx
            .execute(
                "UPDATE sessions SET active_turn_id = NULL WHERE id = ?1 AND active_turn_id = ?2",
                params![session, turn],
            )
            .map_err(db_error)?;
        if released != 1 {
            return Err(Error::invalid_config("inconsistent active turn"));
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
