//! Both reports apply identical filters to the original ledger rows.

use super::{WorkspaceDatabase, db_error};
use crate::workspace::{
    WorkspaceId,
    usage::{UsageFilter, UsageRequest, UsageTotals},
};
use ethos_core::Error;
use rusqlite::params;
use uuid::Uuid;

const FILTER: &str = "FROM model_requests
    WHERE (?1 IS NULL OR project_id = ?1)
      AND (?2 IS NULL OR session_id = ?2)
      AND (?3 IS NULL OR provider_id || '/' || model_name = ?3)
      AND (?4 IS NULL OR started_at >= ?4)
      AND (?5 IS NULL OR started_at < ?5)";

impl WorkspaceDatabase {
    pub(in crate::workspace) fn usage_totals(
        &self,
        filter: &UsageFilter,
    ) -> Result<UsageTotals, Error> {
        let sql = format!("SELECT count(*), count(*) FILTER (WHERE purpose='summary'),
            count(*) FILTER (WHERE input_tokens IS NULL OR output_tokens IS NULL),
            count(*) FILTER (WHERE estimated_cost_usd IS NULL),
            count(*) FILTER (WHERE cost_basis='partial'),
            count(*) FILTER (WHERE cost_basis='estimated_usage'),
            sum(input_tokens), sum(output_tokens), sum(cached_input_tokens), sum(reasoning_output_tokens),
            sum(input_tokens_estimate), sum(output_tokens_estimate), sum(estimated_cost_usd)
            {FILTER}");
        self.connection
            .query_row(
                &sql,
                params![
                    filter.project.map(|id| id.to_string()),
                    filter.session.map(|id| id.to_string()),
                    filter.model,
                    filter.from,
                    filter.until
                ],
                |r| {
                    Ok(UsageTotals {
                        requests: r.get(0)?,
                        summary_requests: r.get(1)?,
                        missing_usage_requests: r.get(2)?,
                        missing_cost_requests: r.get(3)?,
                        partial_cost_requests: r.get(4)?,
                        estimated_usage_cost_requests: r.get(5)?,
                        input_tokens: r.get(6)?,
                        output_tokens: r.get(7)?,
                        cached_input_tokens: r.get(8)?,
                        reasoning_output_tokens: r.get(9)?,
                        input_tokens_estimate: r.get(10)?,
                        output_tokens_estimate: r.get(11)?,
                        estimated_cost_usd: r.get(12)?,
                    })
                },
            )
            .map_err(db_error)
    }

    pub(in crate::workspace) fn usage_requests(
        &self,
        workspace: WorkspaceId,
        filter: &UsageFilter,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<UsageRequest>, Error> {
        let sql = format!(
            "SELECT nullif(project_id,'default'), session_id, turn_id, id, purpose,
            provider_id, model_name, api_surface, state, started_at, ended_at, failure_code,
            finish_reason, metadata_revision, metadata_source, input_tokens, output_tokens,
            cached_input_tokens, reasoning_output_tokens, input_tokens_estimate,
            output_tokens_estimate, estimated_cost_usd, cost_basis
            {FILTER} AND id > ?6 ORDER BY id LIMIT ?7"
        );
        let mut stmt = self.connection.prepare(&sql).map_err(db_error)?;
        stmt.query_map(
            params![
                filter.project.map(|id| id.to_string()),
                filter.session.map(|id| id.to_string()),
                filter.model,
                filter.from,
                filter.until,
                after.map(|id| id.to_string()).unwrap_or_default(),
                limit
            ],
            |r| {
                let input_tokens: Option<u64> = r.get(15)?;
                let output_tokens: Option<u64> = r.get(16)?;
                let estimated_cost_usd: Option<f64> = r.get(21)?;
                let cost_basis: String = r.get(22)?;
                Ok(UsageRequest {
                    workspace_id: workspace.to_string(),
                    project_id: r.get(0)?,
                    session_id: r.get(1)?,
                    turn_id: r.get(2)?,
                    request_id: r.get(3)?,
                    purpose: r.get(4)?,
                    provider_id: r.get(5)?,
                    model_name: r.get(6)?,
                    api_surface: r.get(7)?,
                    state: r.get(8)?,
                    started_at: r.get(9)?,
                    ended_at: r.get(10)?,
                    failure_code: r.get(11)?,
                    finish_reason: r.get(12)?,
                    metadata_revision: r.get(13)?,
                    metadata_source: r.get(14)?,
                    missing_usage: input_tokens.is_none() || output_tokens.is_none(),
                    missing_cost: estimated_cost_usd.is_none(),
                    partial_cost: cost_basis == "partial",
                    input_tokens,
                    output_tokens,
                    cached_input_tokens: r.get(17)?,
                    reasoning_output_tokens: r.get(18)?,
                    input_tokens_estimate: r.get(19)?,
                    output_tokens_estimate: r.get(20)?,
                    estimated_cost_usd,
                    cost_basis,
                })
            },
        )
        .map_err(db_error)?
        .collect::<Result<_, _>>()
        .map_err(db_error)
    }
}
