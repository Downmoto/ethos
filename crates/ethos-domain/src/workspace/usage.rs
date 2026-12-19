//! Read-only reporting of recorded model attempts. Prices are never recomputed.

use super::{WorkspaceId, project::ProjectId, session::SessionId};
use ethos_core::{Error, ErrorCode};
use serde::Serialize;
use uuid::Uuid;

#[derive(Clone, Default)]
pub struct UsageFilter {
    pub project: Option<ProjectId>,
    pub session: Option<SessionId>,
    pub model: Option<String>,
    /// Canonical UTC milliseconds, inclusive at the start and exclusive at the end.
    pub from: Option<String>,
    pub until: Option<String>,
}

/// Sort by workspace first so a page can resume without scanning earlier databases.
pub struct UsageCursor {
    pub workspace: WorkspaceId,
    pub request: Uuid,
}

impl std::str::FromStr for UsageCursor {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (workspace, id) = value.split_once(':').ok_or(())?;
        let request = Uuid::parse_str(id).map_err(|_| ())?;
        if request.to_string() != id {
            return Err(());
        }
        Ok(Self {
            workspace: workspace.parse().map_err(|_| ())?,
            request,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct UsageRequest {
    pub workspace_id: String,
    pub project_id: Option<String>,
    pub session_id: Option<String>,
    pub turn_id: Option<String>,
    pub request_id: String,
    pub purpose: String,
    pub provider_id: String,
    pub model_name: String,
    pub api_surface: String,
    pub state: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub failure_code: Option<String>,
    pub finish_reason: Option<String>,
    pub metadata_revision: Option<String>,
    pub metadata_source: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_output_tokens: Option<u64>,
    pub input_tokens_estimate: Option<u64>,
    pub output_tokens_estimate: Option<u64>,
    pub estimated_cost_usd: Option<f64>,
    pub cost_basis: String,
    pub missing_usage: bool,
    pub missing_cost: bool,
    pub partial_cost: bool,
}

/// Each sum includes known values only. Null means no contributing observation.
#[derive(Debug, Default, Serialize)]
pub struct UsageTotals {
    pub requests: u64,
    pub summary_requests: u64,
    pub missing_usage_requests: u64,
    pub missing_cost_requests: u64,
    pub partial_cost_requests: u64,
    pub estimated_usage_cost_requests: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_output_tokens: Option<u64>,
    pub input_tokens_estimate: Option<u64>,
    pub output_tokens_estimate: Option<u64>,
    pub estimated_cost_usd: Option<f64>,
}

impl UsageTotals {
    pub fn merge(&mut self, other: Self) -> Result<(), Error> {
        fn overflow() -> Error {
            Error::new(
                ErrorCode::Unavailable,
                "usage total exceeds the supported range",
            )
        }
        fn add(sum: &mut Option<u64>, value: Option<u64>) -> Result<(), Error> {
            if let Some(n) = value {
                *sum = Some(
                    sum.unwrap_or_default()
                        .checked_add(n)
                        .ok_or_else(overflow)?,
                );
            }
            Ok(())
        }
        self.requests = self
            .requests
            .checked_add(other.requests)
            .ok_or_else(overflow)?;
        // Every count below is a subset of the checked request count.
        self.summary_requests += other.summary_requests;
        self.missing_usage_requests += other.missing_usage_requests;
        self.missing_cost_requests += other.missing_cost_requests;
        self.partial_cost_requests += other.partial_cost_requests;
        self.estimated_usage_cost_requests += other.estimated_usage_cost_requests;
        add(&mut self.input_tokens, other.input_tokens)?;
        add(&mut self.output_tokens, other.output_tokens)?;
        add(&mut self.cached_input_tokens, other.cached_input_tokens)?;
        add(
            &mut self.reasoning_output_tokens,
            other.reasoning_output_tokens,
        )?;
        add(&mut self.input_tokens_estimate, other.input_tokens_estimate)?;
        add(
            &mut self.output_tokens_estimate,
            other.output_tokens_estimate,
        )?;
        if let Some(cost) = other.estimated_cost_usd {
            let sum = self.estimated_cost_usd.unwrap_or_default() + cost;
            if !sum.is_finite() {
                return Err(overflow());
            }
            self.estimated_cost_usd = Some(sum);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_reject_overflow_instead_of_reporting_a_lower_value() {
        let mut totals = UsageTotals {
            requests: 3,
            input_tokens: Some(u64::MAX),
            estimated_cost_usd: Some(f64::MAX),
            ..Default::default()
        };
        for extra in [
            UsageTotals {
                requests: 1,
                input_tokens: Some(1),
                ..Default::default()
            },
            UsageTotals {
                requests: 1,
                estimated_cost_usd: Some(f64::MAX),
                ..Default::default()
            },
        ] {
            assert_eq!(
                totals.merge(extra).unwrap_err().code,
                ErrorCode::Unavailable
            );
        }
    }
}
