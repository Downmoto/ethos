use super::*;
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, Request, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{AUTHORIZATION, ETAG, IF_MATCH, LOCATION},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ethos_core::{
    Error, ErrorCode,
    health::{Admission, Health, State as HealthState},
    token::ActiveCredential,
};
use ethos_domain::workspace::{
    WorkspaceId,
    agent::{AgentDefinition, AgentSpec},
    project::ProjectId,
    revision::FileRevision,
    session::Session,
};
use ethos_domain::workspace::{owner::WorkspaceOwner, worker::WorkspaceCell};
use serde::Deserialize;
use serde_json::json;
use std::str::FromStr;

mod agents;
mod projects;
mod sessions;
mod turns;
mod usage;
mod workspaces;

use agents::*;
use projects::*;
use sessions::*;
use turns::*;
use usage::*;
use workspaces::*;

#[derive(Clone)]
struct ApiState {
    health: Health,
    workspaces: WorkspaceHandle,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionQuery {
    cursor: Option<String>,
    project_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameInput {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionInput {
    agent_id: String,
    project_id: Option<String>,
}

fn parse_id<T: FromStr>(value: &str) -> Result<T, ApiFailure> {
    value.parse().map_err(|_| NOT_FOUND)
}

impl ApiState {
    async fn write<T: Send + 'static>(
        &self,
        id: WorkspaceId,
        error: fn(Error) -> ApiFailure,
        operation: impl FnOnce(&mut WorkspaceOwner) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, ApiFailure> {
        let admission = admit(&self.health)?;
        self.workspace(id)?
            .run(move |owner| {
                // Keep admission until the blocking work finishes, even on disconnect.
                let _admission = admission;
                operation(owner)
            })
            .await
            .map_err(error)
    }

    fn workspace(&self, id: WorkspaceId) -> Result<Arc<WorkspaceCell>, ApiFailure> {
        self.workspaces.get(id).map_err(workspace_error)
    }
}

fn query_params<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, ApiFailure> {
    query.map(|Query(params)| params).map_err(|_| INVALID_QUERY)
}

fn optional_id<T: FromStr>(
    value: Option<&str>,
    error: ApiFailure,
) -> Result<Option<T>, ApiFailure> {
    value.map(str::parse).transpose().map_err(|_| error)
}

fn visible_project(value: &str, error: ApiFailure) -> Result<ProjectId, ApiFailure> {
    match value.parse() {
        Ok(id @ ProjectId::Visible(_)) => Ok(id),
        _ => Err(error),
    }
}

const PAGE: usize = 100;
const INVALID_QUERY: ApiFailure = ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_query");
const INVALID_CURSOR: ApiFailure = ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_cursor");
const INVALID_REQUEST: ApiFailure =
    ApiFailure::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request");
const NOT_FOUND: ApiFailure = ApiFailure::new(StatusCode::NOT_FOUND, "not_found");

fn listing_page<T, Id: Ord + Copy>(
    items: Vec<T>,
    cursor: Option<Id>,
    id: impl Fn(&T) -> Id,
    render: impl Fn(&T) -> serde_json::Value,
) -> Response {
    let mut remaining = items
        .iter()
        .filter(|item| cursor.is_none_or(|after| id(item) > after));
    let items = remaining.by_ref().take(PAGE).map(render).collect();
    page_response(items, remaining.next().is_some())
}

fn page_response(items: Vec<serde_json::Value>, has_more: bool) -> Response {
    let next_cursor = items.last().filter(|_| has_more).map(|item| &item["id"]);
    Json(json!({"items": items, "next_cursor": next_cursor})).into_response()
}

struct ApiFailure {
    status: StatusCode,
    code: &'static str,
}

impl ApiFailure {
    const fn new(status: StatusCode, code: &'static str) -> Self {
        Self { status, code }
    }
}

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        api_error(self.status, self.code)
    }
}

pub(super) fn router(
    health: Health,
    workspaces: WorkspaceHandle,
    credential: ActiveCredential,
) -> Router {
    let state = ApiState { health, workspaces };
    Router::new()
        .route("/v1/health", get(health_route))
        .route("/v1/usage", get(usage_route))
        .route("/v1/usage/requests", get(usage_requests_route))
        .route(
            "/v1/workspaces",
            get(workspaces_route).post(create_workspace_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}",
            get(workspace_route).patch(rename_workspace_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/projects",
            get(projects_route).post(create_project_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/projects/{project_id}",
            get(project_route).patch(rename_project_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/agents",
            get(agents_route).post(create_agent_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/agents/{agent_id}",
            get(agent_route).put(replace_agent_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions",
            get(sessions_route).post(create_session_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions/{session_id}",
            get(session_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions/{session_id}/events",
            get(session_events_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions/{session_id}/turns",
            post(turn_submit_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions/{session_id}/turns/{turn_id}",
            get(turn_status_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions/{session_id}/turns/{turn_id}/cancel",
            post(turn_cancel_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions/{session_id}/turns/{turn_id}/events",
            get(turn_events_route),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions/{session_id}/turns/{turn_id}/context",
            get(turn_context_route),
        )
        .fallback(|| async { api_error(StatusCode::NOT_FOUND, "not_found") })
        .method_not_allowed_fallback(|| async {
            api_error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed")
        })
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(credential, authenticate))
        .with_state(state)
}

async fn health_route(State(state): State<ApiState>) -> Json<serde_json::Value> {
    Json(json!({"api_version": 1, "status": state.health.status()}))
}

fn revision_response(body: serde_json::Value, revision: impl std::fmt::Display) -> Response {
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        ETAG,
        HeaderValue::from_str(&format!("\"{revision}\"")).unwrap(),
    );
    response
}

fn created_response(mut response: Response, location: String) -> Response {
    *response.status_mut() = StatusCode::CREATED;
    response
        .headers_mut()
        .insert(LOCATION, HeaderValue::from_str(&location).unwrap());
    response
}

fn required_revision(headers: &HeaderMap) -> Result<FileRevision, ApiFailure> {
    let mut values = headers.get_all(IF_MATCH).iter();
    let Some(value) = values.next() else {
        return Err(ApiFailure::new(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
        ));
    };
    let invalid = ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_precondition");
    if values.next().is_some() {
        return Err(invalid);
    }
    value
        .to_str()
        .ok()
        .and_then(|text| text.strip_prefix('"')?.strip_suffix('"'))
        .and_then(|text| text.parse().ok())
        .ok_or(invalid)
}

fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiFailure> {
    body.map(|Json(body)| body).map_err(json_error)
}

fn admit(health: &Health) -> Result<Admission, ApiFailure> {
    match health.admit() {
        Ok(admission) => Ok(admission),
        Err(_) if health.status().state == HealthState::Maintenance => Err(ApiFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "maintenance",
        )),
        Err(_) => Err(ApiFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
        )),
    }
}

fn agent_error(error: Error) -> ApiFailure {
    domain_error(error, "agent_unavailable")
}

fn session_error(error: Error) -> ApiFailure {
    domain_error(error, "session_unavailable")
}

fn project_error(error: Error) -> ApiFailure {
    domain_error(error, "project_unavailable")
}

fn json_error(error: JsonRejection) -> ApiFailure {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ApiFailure::new(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large")
    } else {
        ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_json")
    }
}

fn workspace_error(error: Error) -> ApiFailure {
    domain_error(error, "workspace_isolated")
}

fn domain_error(error: Error, damaged_code: &'static str) -> ApiFailure {
    let (status, code) = match error.code {
        ErrorCode::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        ErrorCode::InvalidRequest => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"),
        ErrorCode::ContextOverflow => (StatusCode::UNPROCESSABLE_ENTITY, "context_overflow"),
        ErrorCode::SessionBusy | ErrorCode::IdempotencyConflict => {
            (StatusCode::CONFLICT, error.code.as_str())
        }
        ErrorCode::StaleRevision => (StatusCode::PRECONDITION_FAILED, "stale_revision"),
        ErrorCode::InvalidConfig => (StatusCode::SERVICE_UNAVAILABLE, damaged_code),
        ErrorCode::DependencyUnavailable => (StatusCode::SERVICE_UNAVAILABLE, "workspace_isolated"),
        ErrorCode::WorkspaceOverloaded => (StatusCode::SERVICE_UNAVAILABLE, "workspace_overloaded"),
        ErrorCode::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    ApiFailure::new(status, code)
}

async fn authenticate(
    State(credential): State<ActiveCredential>,
    request: Request,
    next: Next,
) -> Response {
    let mut headers = request.headers().get_all(AUTHORIZATION).iter();
    let token = headers
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if headers.next().is_none() && token.is_some_and(|token| credential.accepts(token)) {
        next.run(request).await
    } else {
        api_error(StatusCode::UNAUTHORIZED, "unauthorized")
    }
}

fn api_error(status: StatusCode, code: &'static str) -> Response {
    (
        status,
        Json(json!({"error": {"code": code, "message": code}})),
    )
        .into_response()
}
