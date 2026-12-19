//! Write-ahead model requests and accounting from immutable price snapshots.

use super::{WorkspaceDatabase, db_error, encode_json};
use crate::workspace::{
    request::{MAX_SUMMARY_CALLS, Purpose, RequestCompletion, RequestSnapshot},
    session::SessionId,
    turn::TurnId,
};
use ethos_core::{Error, ErrorCode};
use model_provider::{metadata::download::SOURCE, provider::OpenAiProvider};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;
use uuid::Uuid;

mod pricing;

fn invalid() -> Error {
    Error::new(
        ErrorCode::InvalidRequest,
        "model request does not match the active turn or request state",
    )
}

impl WorkspaceDatabase {
    pub(in crate::workspace) fn prepare_request(
        &mut self,
        session: SessionId,
        turn: TurnId,
        snapshot: RequestSnapshot<'_>,
    ) -> Result<String, Error> {
        let provider = snapshot.generation.provider();
        let body = std::str::from_utf8(snapshot.generation.body()).map_err(|_| invalid())?;
        if !snapshot.budget.is_object() {
            return Err(invalid());
        }
        let session = session.to_string();
        let turn = turn.to_string();
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let (project, model): (String, String) = tx.query_row(
            "SELECT s.project_id, t.model_name FROM sessions s JOIN turns t ON t.id = s.active_turn_id
             WHERE s.id = ?1 AND t.id = ?2 AND t.state = 'preparing' AND t.provider_id = ?3
             AND t.connection_json = ?4 AND t.model_name = json_extract(?5, '$.model')
             AND NOT EXISTS (SELECT 1 FROM model_requests WHERE turn_id = ?2 AND state IN ('prepared','streaming'))",
            params![session, turn, provider.id().as_str(), encode_json(provider)?, body],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(db_error)?.ok_or_else(invalid)?;
        if matches!(snapshot.purpose, Purpose::Summary) {
            let attempts: usize = tx
                .query_row(
                    "SELECT COUNT(*) FROM model_requests WHERE turn_id=?1 AND purpose='summary'",
                    [&turn],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            if attempts >= MAX_SUMMARY_CALLS {
                return Err(Error::new(
                    ErrorCode::ContextOverflow,
                    "summary call limit reached",
                ));
            }
        }
        let protocol = snapshot.generation.protocol().as_str();
        let cache = snapshot.metadata.catalogue.as_ref();
        let prices = cache
            .and_then(|c| c.metadata().find(provider.id().as_str(), &model))
            .filter(|m| m.protocols.iter().any(|p| p == protocol) && !m.prices.is_empty())
            .map(|m| encode_json(&m.prices))
            .transpose()?;
        let id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO model_requests (id, project_id, session_id, turn_id, purpose, provider_id,
                model_name, api_surface, state, started_at, input_tokens_estimate, metadata_revision, metadata_source, price_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'prepared', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?9, ?10, ?11, ?12)",
            params![id, project, session, turn, snapshot.purpose.as_str(), provider.id().as_str(), model,
                protocol, snapshot.input_tokens_estimate, cache.map(|c| c.revision()), cache.map(|_| SOURCE), prices],
        ).map_err(db_error)?;
        tx.execute(
            "INSERT INTO context_snapshots (request_id, turn_id, sources_json, outbound_request_json, budget_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, turn, encode_json(&snapshot.sources)?, body, encode_json(snapshot.budget)?],
        ).map_err(db_error)?;
        if let Some(original) = snapshot.assembly {
            if original.provider() != provider
                || original.protocol() != snapshot.generation.protocol()
            {
                return Err(invalid());
            }
            if original.body() != snapshot.generation.body() {
                let original = std::str::from_utf8(original.body()).map_err(|_| invalid())?;
                tx.execute(
                    "INSERT INTO context_assemblies (request_id, assembled_request_json) VALUES (?1, ?2)",
                    params![id, original],
                ).map_err(db_error)?;
            }
        }
        tx.commit().map_err(db_error)?;
        Ok(id)
    }

    pub(in crate::workspace) fn fail_attempt(
        &mut self,
        session: SessionId,
        turn: TurnId,
        request: &str,
        code: &str,
    ) -> Result<(), Error> {
        if code.trim().is_empty() {
            return Err(invalid());
        }
        let changed = self.connection.execute(
            "UPDATE model_requests SET state = 'failed', failure_code = ?4, ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE session_id = ?1 AND turn_id = ?2 AND id = ?3 AND state = 'prepared'
             AND EXISTS (SELECT 1 FROM turns WHERE id = ?2 AND state = 'preparing')",
            params![session.to_string(), turn.to_string(), request, code],
        ).map_err(db_error)?;
        if changed != 1 {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(super) fn complete(
    tx: &Transaction<'_>,
    session: &str,
    turn: &str,
    purpose: Purpose,
    result: RequestCompletion<'_>,
) -> Result<(), Error> {
    account(tx, session, turn, purpose, result)?;
    tx.execute("UPDATE model_requests SET state='completed', ended_at=strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id=?1", [result.request_id]).map_err(db_error)?;
    Ok(())
}

/// Record a terminal provider response independently of summary validation.
pub(super) fn account(
    tx: &Transaction<'_>,
    session: &str,
    turn: &str,
    purpose: Purpose,
    result: RequestCompletion<'_>,
) -> Result<(), Error> {
    if result.finish_reason.trim().is_empty() {
        return Err(invalid());
    }
    let (request_state, turn_state) = match purpose {
        Purpose::Generation => ("streaming", "streaming"),
        Purpose::Summary => ("prepared", "preparing"),
    };
    let (prices, input, tier, global): (Option<String>, u64, Option<String>, bool) = tx.query_row(
        "SELECT r.price_json, r.input_tokens_estimate, json_extract(c.outbound_request_json, '$.service_tier'),
                r.provider_id = 'openai' AND rtrim(json_extract(t.connection_json, '$.base_url'), '/') IS ?7
         FROM model_requests r JOIN context_snapshots c ON c.request_id = r.id
         JOIN turns t ON t.id = r.turn_id JOIN sessions s ON s.active_turn_id = t.id
         WHERE r.id = ?1 AND s.id = ?2 AND t.id = ?3 AND r.purpose = ?4 AND r.state = ?5 AND t.state = ?6",
        params![result.request_id, session, turn, purpose.as_str(), request_state, turn_state, OpenAiProvider::default().base_url],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional().map_err(db_error)?.ok_or_else(invalid)?;
    let usage = result.usage;
    if usage.is_some_and(|u| !crate::workspace::request::valid_usage(u)) {
        return Err(invalid());
    }
    let prices = prices
        .as_deref()
        .map(serde_json::from_str::<Value>)
        .transpose()
        .map_err(|_| invalid())?;
    let (cost, basis) = pricing::cost(
        prices.as_ref(),
        pricing::Qualifiers {
            tier: tier.as_deref(),
            // A proxy URL cannot establish the upstream processing region.
            region: global.then_some("global"),
        },
        input,
        result.output_tokens_estimate,
        usage,
    );
    tx.execute(
        "UPDATE model_requests SET finish_reason = ?2,
            input_tokens = ?3, output_tokens = ?4, cached_input_tokens = ?5, reasoning_output_tokens = ?6,
            output_tokens_estimate = ?7, estimated_cost_usd = ?8, cost_basis = ?9 WHERE id = ?1",
        params![result.request_id, result.finish_reason, usage.map(|u| u.input_tokens),
            usage.map(|u| u.output_tokens), usage.and_then(|u| u.cached_input_tokens),
            usage.and_then(|u| u.reasoning_output_tokens), result.output_tokens_estimate, cost, basis],
    ).map_err(db_error)?;
    Ok(())
}
