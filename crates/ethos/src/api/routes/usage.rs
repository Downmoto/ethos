use super::*;
use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use ethos_domain::workspace::usage::{UsageCursor, UsageFilter, UsageTotals};
use ethos_domain::workspace::worker::WorkspaceCell;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UsageQuery {
    workspace_id: Option<String>,
    project_id: Option<String>,
    session_id: Option<String>,
    model: Option<String>,
    from: Option<String>,
    until: Option<String>,
    cursor: Option<String>,
}

fn invalid_query() -> ApiFailure {
    ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_query")
}

fn invalid_cursor() -> ApiFailure {
    ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_cursor")
}

// Match the precision and ordering of SQLite's UTC timestamp strings.
fn timestamp(value: &str) -> Result<String, ApiFailure> {
    let utc = DateTime::parse_from_rfc3339(value)
        .map_err(|_| invalid_query())?
        .with_timezone(&Utc);
    if !(0..=9999).contains(&utc.year())
        || utc.timestamp_subsec_nanos() >= 1_000_000_000
        || !utc.timestamp_subsec_nanos().is_multiple_of(1_000_000)
    {
        return Err(invalid_query());
    }
    Ok(utc.to_rfc3339_opts(SecondsFormat::Millis, true))
}

impl UsageQuery {
    fn filter(&self) -> Result<UsageFilter, ApiFailure> {
        let from = self.from.as_deref().map(timestamp).transpose()?;
        let until = self.until.as_deref().map(timestamp).transpose()?;
        if let (Some(start), Some(end)) = (&from, &until)
            && start >= end
        {
            return Err(invalid_query());
        }
        if let Some(model) = &self.model {
            model_provider::provider::selected_model(model).map_err(|_| invalid_query())?;
        }
        Ok(UsageFilter {
            project: self
                .project_id
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|_| invalid_query())?,
            session: self
                .session_id
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|_| invalid_query())?,
            model: self.model.clone(),
            from,
            until,
        })
    }

    fn workspaces(
        &self,
        handle: &WorkspaceHandle,
    ) -> Result<Vec<(WorkspaceId, Arc<WorkspaceCell>)>, ApiFailure> {
        if let Some(workspace) = &self.workspace_id {
            let id = workspace.parse().map_err(|_| invalid_query())?;
            return Ok(vec![(id, handle.get(id).map_err(workspace_error)?)]);
        }
        // Resolve the whole scope before returning even the first page.
        handle
            .list()
            .map_err(workspace_error)?
            .into_iter()
            .map(|entry| {
                entry
                    .cell
                    .map(|cell| (entry.id, cell))
                    .ok_or(ApiFailure::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "workspace_isolated",
                    ))
            })
            .collect()
    }
}

fn usage_error(error: Error) -> ApiFailure {
    domain_error(error, "usage_unavailable")
}

pub(super) async fn usage_route(
    State(state): State<ApiState>,
    query: Result<Query<UsageQuery>, QueryRejection>,
) -> Result<Response, ApiFailure> {
    let Query(query) = query.map_err(|_| invalid_query())?;
    if query.cursor.is_some() {
        return Err(invalid_query());
    }
    let filter = query.filter()?;
    let mut totals = UsageTotals::default();
    for (_, workspace) in query.workspaces(&state.workspaces)? {
        let filter = filter.clone();
        let part = workspace
            .run(move |owner| owner.usage_totals(&filter))
            .await
            .map_err(usage_error)?;
        totals.merge(part).map_err(usage_error)?;
    }
    Ok(Json(totals).into_response())
}

pub(super) async fn usage_requests_route(
    State(state): State<ApiState>,
    query: Result<Query<UsageQuery>, QueryRejection>,
) -> Result<Response, ApiFailure> {
    const PAGE: usize = 100;
    let Query(query) = query.map_err(|_| invalid_query())?;
    let filter = query.filter()?;
    let cursor = query
        .cursor
        .as_deref()
        .map(str::parse::<UsageCursor>)
        .transpose()
        .map_err(|_| invalid_cursor())?;
    let entries = query.workspaces(&state.workspaces)?;
    if let Some(cursor) = &cursor
        && !entries.iter().any(|(id, _)| *id == cursor.workspace)
    {
        return Err(invalid_cursor());
    }
    let mut items = Vec::new();
    for (id, workspace) in entries {
        if cursor.as_ref().is_some_and(|c| id < c.workspace) {
            continue;
        }
        let after = cursor
            .as_ref()
            .filter(|c| id == c.workspace)
            .map(|c| c.request);
        let limit = PAGE + 1 - items.len();
        let filter = filter.clone();
        let rows = workspace
            .run(move |owner| owner.usage_requests(&filter, after, limit))
            .await
            .map_err(usage_error)?;
        items.extend(rows);
        if items.len() > PAGE {
            break;
        }
    }
    let next_cursor = if items.len() > PAGE {
        items.pop();
        items
            .last()
            .map(|r| format!("{}:{}", r.workspace_id, r.request_id))
    } else {
        None
    };
    Ok(Json(json!({"items":items,"next_cursor":next_cursor})).into_response())
}
