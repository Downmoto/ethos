//! Scoped status and bounded replay for a single turn.

use super::{WorkspaceDatabase, db_error};
use crate::workspace::{
    session::SessionId,
    turn::{self, EventPage, TurnEvent, TurnId, TurnStatus},
};
use ethos_core::{Error, ErrorCode};
use rusqlite::{OptionalExtension, params};

fn missing() -> Error {
    Error::new(ErrorCode::NotFound, "turn not found in this session")
}

impl WorkspaceDatabase {
    pub(in crate::workspace) fn turn(
        &self,
        session: SessionId,
        turn: TurnId,
    ) -> Result<TurnStatus, Error> {
        self.connection.query_row(
            "SELECT t.state,t.created_at,t.updated_at,t.terminal_cause,
              (SELECT coalesce(group_concat(json_extract(e.payload_json,'$.text'),'' ORDER BY e.sequence),'')
               FROM session_events e WHERE e.session_id=t.session_id AND e.turn_id=t.id AND e.kind='assistant_delta'),
              r.finish_reason,r.input_tokens,r.output_tokens
             FROM turns t LEFT JOIN model_requests r ON r.turn_id=t.id AND r.session_id=t.session_id
               AND r.purpose='generation' AND r.state='completed'
             WHERE t.session_id=?1 AND t.id=?2",
            params![session.to_string(),turn.to_string()], |row| Ok(TurnStatus {
                state: row.get(0)?, created_at:row.get(1)?, updated_at:row.get(2)?,terminal_cause:row.get(3)?,
                output:row.get(4)?, finish_reason:row.get(5)?, input_tokens:row.get(6)?, output_tokens:row.get(7)?,
            })).optional().map_err(db_error)?.ok_or_else(missing)
    }

    pub(in crate::workspace) fn turn_terminal(
        &self,
        session: SessionId,
        turn: TurnId,
    ) -> Result<bool, Error> {
        let state: String = self
            .connection
            .query_row(
                "SELECT state FROM turns WHERE session_id=?1 AND id=?2",
                params![session.to_string(), turn.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(missing)?;
        Ok(turn::terminal(&state))
    }

    pub(in crate::workspace) fn turn_events(
        &self,
        session: SessionId,
        turn: TurnId,
        after: Option<u64>,
    ) -> Result<EventPage, Error> {
        const PAGE: usize = 32;
        let terminal = self.turn_terminal(session, turn)?;
        let session = session.to_string();
        let turn = turn.to_string();
        if let Some(cursor) = after {
            let valid = cursor <= i64::MAX as u64
                && self
                    .connection
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM session_events
                 WHERE session_id=?1 AND turn_id=?2 AND sequence=?3)",
                        params![session, turn, cursor],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(db_error)?;
            if !valid {
                return Err(Error::new(
                    ErrorCode::InvalidRequest,
                    "event cursor does not belong to this turn",
                ));
            }
        }
        let mut query = self
            .connection
            .prepare(
                "SELECT sequence, kind, payload_json FROM session_events
             WHERE session_id=?1 AND turn_id=?2 AND sequence>?3 ORDER BY sequence LIMIT ?4",
            )
            .map_err(db_error)?;
        let mut rows = query
            .query(params![session, turn, after.unwrap_or(0), PAGE])
            .map_err(db_error)?;
        let mut events = std::collections::VecDeque::new();
        while let Some(row) = rows.next().map_err(db_error)? {
            let json: String = row.get(2).map_err(db_error)?;
            events.push_back(TurnEvent {
                sequence: row.get(0).map_err(db_error)?,
                kind: row.get(1).map_err(db_error)?,
                payload: serde_json::from_str(&json)
                    .map_err(|_| Error::new(ErrorCode::InvalidConfig, "invalid turn event"))?,
            });
        }
        Ok(EventPage {
            terminal,
            full: events.len() == PAGE,
            events,
        })
    }
}
