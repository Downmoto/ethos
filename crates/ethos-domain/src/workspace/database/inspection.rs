//! Read-only projections of the session log and saved context decisions.

use super::{WorkspaceOwner, db_error};
use crate::workspace::{
    session::{SessionEvent, SessionEventPage, SessionId},
    turn::{RequestContext, SummaryLineage, TurnContext, TurnId},
};
use ethos_core::{Error, ErrorCode};
use rusqlite::{OptionalExtension, params};

impl WorkspaceOwner {
    /// Return raw session events in ascending durable sequence order.
    pub fn session_events(
        &self,
        session: SessionId,
        after: Option<u64>,
    ) -> Result<SessionEventPage, Error> {
        self.session(session)?;
        const PAGE: usize = 100;
        let mut stmt = self
            .database
            .connection
            .prepare(
                "SELECT sequence, turn_id, kind, payload_json, created_at FROM session_events
                 WHERE session_id = ?1 AND sequence > ?2 ORDER BY sequence LIMIT ?3",
            )
            .map_err(db_error)?;
        let mut rows = stmt
            .query(params![session.to_string(), after.unwrap_or(0), PAGE + 1])
            .map_err(db_error)?;
        let mut items: Vec<SessionEvent> = Vec::new();
        let mut next_cursor = None;
        while let Some(row) = rows.next().map_err(db_error)? {
            if items.len() == PAGE {
                next_cursor = items.last().map(|event| event.sequence);
                break;
            }
            items.push(SessionEvent {
                sequence: row.get(0).map_err(db_error)?,
                turn_id: row.get(1).map_err(db_error)?,
                kind: row.get(2).map_err(db_error)?,
                payload: row.get(3).map_err(db_error)?,
                created_at: row.get(4).map_err(db_error)?,
            });
        }
        Ok(SessionEventPage { items, next_cursor })
    }

    /// Preserve inspection when the original agent definition has since disappeared.
    pub fn turn_context(&self, session: SessionId, turn: TurnId) -> Result<TurnContext, Error> {
        let scope = params![session.to_string(), turn.to_string()];
        let (agent_id, snapshot_revision): (String, String) = self
            .database
            .connection
            .query_row(
                "SELECT agent_id, agent_revision FROM turns WHERE session_id = ?1 AND id = ?2",
                scope,
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| Error::new(ErrorCode::NotFound, "turn not found in this session"))?;
        let mut stmt = self.database.connection.prepare(
            "SELECT r.id, r.purpose, r.state, r.provider_id, r.model_name, c.sources_json, c.budget_json,
                    r.input_tokens_estimate, r.output_tokens_estimate, r.input_tokens, r.output_tokens,
                    r.cached_input_tokens, r.reasoning_output_tokens
             FROM model_requests r JOIN context_snapshots c ON c.request_id = r.id AND c.turn_id = r.turn_id
             WHERE r.session_id = ?1 AND r.turn_id = ?2 ORDER BY r.rowid"
        ).map_err(db_error)?;
        let requests = stmt
            .query_map(scope, |r| {
                Ok(RequestContext {
                    request_id: r.get(0)?,
                    purpose: r.get(1)?,
                    state: r.get(2)?,
                    provider_id: r.get(3)?,
                    model_name: r.get(4)?,
                    sources: r.get(5)?,
                    budget: r.get(6)?,
                    input_tokens_estimate: r.get(7)?,
                    output_tokens_estimate: r.get(8)?,
                    input_tokens: r.get(9)?,
                    output_tokens: r.get(10)?,
                    cached_input_tokens: r.get(11)?,
                    reasoning_output_tokens: r.get(12)?,
                })
            })
            .map_err(db_error)?
            .collect::<Result<_, _>>()
            .map_err(db_error)?;
        let mut stmt = self
            .database
            .connection
            .prepare(include_str!("lineage.sql"))
            .map_err(db_error)?;
        let summaries = stmt
            .query_map(scope, |r| {
                Ok(SummaryLineage {
                    request_id: r.get(0)?,
                    first_sequence: r.get(1)?,
                    last_sequence: r.get(2)?,
                    source_ids: r.get(3)?,
                    parents: r.get(4)?,
                    prompt_revision: r.get(5)?,
                    before_tokens: r.get(6)?,
                    after_tokens: r.get(7)?,
                    provider_id: r.get(8)?,
                    model_name: r.get(9)?,
                    created_at: r.get(10)?,
                })
            })
            .map_err(db_error)?
            .collect::<Result<_, _>>()
            .map_err(db_error)?;
        let current_revision = match self.agent(agent_id.parse()?) {
            Ok(agent) => Some(agent.revision.to_string()),
            Err(error) if matches!(error.code, ErrorCode::NotFound | ErrorCode::InvalidConfig) => {
                None
            }
            Err(error) => return Err(error),
        };
        Ok(TurnContext {
            agent_id,
            snapshot_revision,
            current_revision,
            requests,
            summaries,
        })
    }
}
