//! A summary, its accounting, lineage and creation event commit together.
use super::{WorkspaceOwner, db_error, encode_json, insert_event, ledger};
use crate::workspace::{
    request::{Purpose, RequestCompletion, StoredSummary, SummaryDraft},
    session::SessionId,
    turn::TurnId,
};
use ethos_core::Error;
use rusqlite::{OptionalExtension, params};
use serde_json::json;

fn invalid() -> Error {
    Error::invalid_request("invalid summary or stale source range")
}

impl WorkspaceOwner {
    /// Finish an intermediate summary without completing the parent turn.
    pub fn complete_summary(
        &mut self,
        session: SessionId,
        turn_id: TurnId,
        result: RequestCompletion<'_>,
        summary: &SummaryDraft,
    ) -> Result<(), Error> {
        if result.finish_reason != "stop"
            || summary.text.trim().is_empty()
            || summary.prompt_revision.trim().is_empty()
            || summary.source_ids.is_empty()
            || summary.source_ids.iter().any(|s| s.trim().is_empty())
            || summary.after_tokens == 0
            || summary.after_tokens >= summary.before_tokens
        {
            return Err(invalid());
        }
        let session = session.to_string();
        let turn = turn_id.to_string();
        let tx = self.database.write_transaction()?;
        let first = summary.first.to_string();
        let last = summary.last.to_string();
        let (start, end): (i64, i64) = tx
            .query_row(
            "SELECT a.sequence, b.sequence FROM session_events a JOIN session_events b ON b.session_id=a.session_id
             WHERE a.session_id=?1 AND a.turn_id=?2 AND a.kind='user_input_original'
               AND b.turn_id=?3 AND b.kind='turn_state' AND json_extract(b.payload_json,'$.state')='completed'
               AND a.sequence <= b.sequence",
                params![session, first, last],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(invalid)?;
        let incomplete: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_events e JOIN turns t ON e.turn_id=t.id
              WHERE e.session_id=?1 AND e.sequence BETWEEN ?2 AND ?3 AND t.state!='completed')",
                params![session, start, end],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if incomplete {
            return Err(invalid());
        }
        // Require the exact active parents. Partial coverage would discard history.
        let overlaps = {
            let mut stmt = tx.prepare(
                "SELECT request_id, first_sequence, last_sequence FROM context_summaries
                 WHERE session_id=?1 AND superseded_by IS NULL AND first_sequence<=?3 AND last_sequence>=?2
                 ORDER BY first_sequence").map_err(db_error)?;
            stmt.query_map(params![session, start, end], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?
        };
        if overlaps.len() != summary.parents.len()
            || overlaps
                .iter()
                .zip(&summary.parents)
                .any(|((id, a, b), parent)| {
                    id != parent || *a < start || *b > end || !summary.source_ids.contains(id)
                })
        {
            return Err(invalid());
        }
        ledger::complete(&tx, &session, &turn, Purpose::Summary, result)?;
        tx.execute(
            "INSERT INTO context_summaries
             (request_id, session_id, first_turn, last_turn, first_sequence, last_sequence, text,
              prompt_revision, source_ids_json, parent_ids_json, before_tokens, after_tokens)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                result.request_id,
                session,
                first,
                last,
                start,
                end,
                summary.text,
                summary.prompt_revision,
                encode_json(&summary.source_ids)?,
                encode_json(&summary.parents)?,
                summary.before_tokens,
                summary.after_tokens
            ],
        )
        .map_err(db_error)?;
        for parent in &summary.parents {
            tx.execute(
                "UPDATE context_summaries SET superseded_by=?1 WHERE request_id=?2",
                params![result.request_id, parent],
            )
            .map_err(db_error)?;
        }
        insert_event(
            &tx,
            &session,
            Some(&turn),
            "summary_created",
            &encode_json(&json!({
                "request_id":result.request_id,"first_sequence":start,"last_sequence":end,"parents":summary.parents
            }))?,
        )?;
        tx.commit().map_err(db_error)?;
        self.notify_turn(turn_id, false);
        Ok(())
    }

    /// Inspect complete summary lineage, including superseded records.
    pub fn summaries(&self, session: SessionId) -> Result<Vec<StoredSummary>, Error> {
        self.session(session)?;
        let mut stmt = self.database.connection.prepare(
            "SELECT s.request_id,first_turn,last_turn,first_sequence,last_sequence,text,prompt_revision,
             source_ids_json,parent_ids_json,before_tokens,after_tokens,superseded_by,r.provider_id,r.model_name,r.ended_at
             FROM context_summaries s JOIN model_requests r ON s.request_id=r.id AND s.session_id=r.session_id
             WHERE s.session_id=?1 ORDER BY first_sequence,s.rowid").map_err(db_error)?;
        let mut rows = stmt.query([session.to_string()]).map_err(db_error)?;
        let mut summaries = Vec::new();
        while let Some(r) = rows.next().map_err(db_error)? {
            let string = |i: usize| r.get::<_, String>(i).map_err(db_error);
            summaries.push(StoredSummary {
                id: string(0)?,
                first_sequence: r.get(3).map_err(db_error)?,
                last_sequence: r.get(4).map_err(db_error)?,
                superseded_by: r.get(11).map_err(db_error)?,
                provider: string(12)?,
                model: string(13)?,
                created_at: string(14)?,
                draft: SummaryDraft {
                    first: string(1)?.parse()?,
                    last: string(2)?.parse()?,
                    text: string(5)?,
                    prompt_revision: string(6)?,
                    source_ids: serde_json::from_str(&string(7)?).map_err(|_| invalid())?,
                    parents: serde_json::from_str(&string(8)?).map_err(|_| invalid())?,
                    before_tokens: r.get(9).map_err(db_error)?,
                    after_tokens: r.get(10).map_err(db_error)?,
                },
            });
        }
        Ok(summaries)
    }
}
