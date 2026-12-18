//! Ordered conversation snapshot for a single preparing turn.

use super::{WorkspaceDatabase, db_error};
use crate::workspace::{
    session::SessionId,
    turn::{HistoryContent, HistoryEvent, HistoryState, TurnId},
};
use ethos_core::{Error, ErrorCode};
use rusqlite::params;

impl WorkspaceDatabase {
    pub(in crate::workspace) fn turn_history(
        &self,
        session: SessionId,
        turn: TurnId,
    ) -> Result<Vec<HistoryEvent>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT e.sequence, t.id, t.state, e.kind, json_extract(e.payload_json, '$.text')
             FROM sessions s
             JOIN turns active ON active.session_id = s.id AND active.id = s.active_turn_id
             JOIN session_events e ON e.session_id = s.id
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
            let state = match string(2)?.as_str() {
                "preparing" if id == turn => HistoryState::Active,
                "completed" => HistoryState::Completed,
                "cancelled" => HistoryState::Cancelled,
                "interrupted" => HistoryState::Interrupted,
                "failed" => HistoryState::Failed,
                _ => {
                    return Err(Error::new(
                        ErrorCode::InvalidConfig,
                        "invalid conversation state",
                    ));
                }
            };
            let content = match string(3)?.as_str() {
                "user_input_original" => HistoryContent::Original(string(4)?),
                "user_input_effective" => HistoryContent::Effective(string(4)?),
                "assistant_delta" => HistoryContent::Delta(string(4)?),
                "provider_reasoning" => HistoryContent::Reasoning(string(4)?),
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
            .find(|event| !matches!(event.content, HistoryContent::Reasoning(_)))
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
