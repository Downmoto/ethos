//! Ordered conversation snapshot for a single preparing turn.

use super::{WorkspaceDatabase, db_error};
use crate::workspace::{
    session::SessionId,
    turn::{HistoryContent, HistoryEvent, HistoryKind, HistoryState, TurnId},
};
use ethos_core::{Error, ErrorCode};
use rusqlite::params;

impl WorkspaceDatabase {
    pub(in crate::workspace) fn turn_history(
        &self,
        session: SessionId,
        turn: TurnId,
    ) -> Result<Vec<HistoryEvent>, Error> {
        // Active summary ranges are disjoint. Only the last range starting at
        // or before this event can cover it. The context planner verifies coverage.
        let mut statement = self.connection.prepare(
            "SELECT e.sequence, t.id, t.state, e.kind,
                CASE WHEN e.kind IN ('user_input_effective','assistant_final')
                      AND t.state!='cancelled'
                      AND NOT (t.state='failed' AND t.terminal_cause IS 'context_overflow')
                      AND e.sequence > coalesce((
                          SELECT last_sequence FROM context_summaries
                          WHERE session_id=e.session_id AND superseded_by IS NULL AND first_sequence<=e.sequence
                          ORDER BY first_sequence DESC LIMIT 1
                      ), 0)
                THEN json_extract(e.payload_json, '$.text')
                ELSE length(CAST(json_extract(e.payload_json, '$.text') AS BLOB)) END,
                t.terminal_cause
             FROM sessions s
             JOIN turns active ON active.session_id = s.id AND active.id = s.active_turn_id
             JOIN session_events e INDEXED BY session_history ON e.session_id = s.id AND e.turn_id IS NOT NULL
             JOIN turns t ON t.id = e.turn_id AND t.session_id = s.id
             WHERE s.id = ?1 AND active.id = ?2 AND active.state = 'preparing'
               AND (e.kind IN ('user_input_original','user_input_effective','assistant_delta','assistant_final','provider_reasoning')
                    OR (e.kind = 'turn_state' AND json_extract(e.payload_json, '$.state') = 'interrupted'))
             ORDER BY e.sequence"
        ).map_err(db_error)?;
        let mut rows = statement
            .query(params![session.to_string(), turn.to_string()])
            .map_err(db_error)?;
        let mut events = Vec::new();
        while let Some(row) = rows.next().map_err(db_error)? {
            let string = |column: usize| row.get::<_, String>(column).map_err(db_error);
            let id = string(1)?.parse()?;
            let cause: Option<String> = row.get(5).map_err(db_error)?;
            let state = match string(2)?.as_str() {
                "preparing" if id == turn => HistoryState::Active,
                "completed" => HistoryState::Completed,
                "cancelled" => HistoryState::Cancelled,
                "interrupted" => HistoryState::Interrupted,
                "failed" if cause.as_deref() == Some("context_overflow") => HistoryState::Overflow,
                "failed" => HistoryState::Failed,
                _ => {
                    return Err(Error::new(
                        ErrorCode::InvalidConfig,
                        "invalid conversation state",
                    ));
                }
            };
            let omitted = |kind| {
                row.get(4)
                    .map(|bytes| HistoryContent::Omitted(kind, bytes))
                    .map_err(db_error)
            };
            let projected =
                row.get_ref(4).map_err(db_error)?.data_type() == rusqlite::types::Type::Integer;
            let content = match string(3)?.as_str() {
                "user_input_original" => omitted(HistoryKind::Original)?,
                "assistant_delta" => omitted(HistoryKind::Delta)?,
                "provider_reasoning" => omitted(HistoryKind::Reasoning)?,
                "user_input_effective" if projected => omitted(HistoryKind::Effective)?,
                "assistant_final" if projected => omitted(HistoryKind::Final)?,
                "user_input_effective" => HistoryContent::Effective(string(4)?),
                "assistant_final" => HistoryContent::Final(string(4)?),
                "turn_state" => HistoryContent::Interrupted,
                _ => {
                    return Err(Error::new(
                        ErrorCode::InvalidConfig,
                        "invalid conversation event",
                    ));
                }
            };
            events.push(HistoryEvent {
                turn: id,
                state,
                sequence: row.get(0).map_err(db_error)?,
                content,
            });
        }
        // Summary attempts can append inspection metadata after the current input.
        if events
            .iter()
            .rev()
            .find(|event| {
                !matches!(
                    event.content,
                    HistoryContent::Omitted(HistoryKind::Reasoning, _)
                )
            })
            .is_none_or(|event| {
                event.turn != turn || !matches!(event.content, HistoryContent::Effective(_))
            })
        {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "turn is not preparing in this session",
            ));
        }
        Ok(events)
    }
}
