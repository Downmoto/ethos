//! Local HTTP listener and authenticated resource endpoints.

use crate::workspace_service::WorkspaceHandle;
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
    routing::get,
};
use ethos_core::{
    Error, ErrorCode,
    health::{Admission, Health, State as HealthState},
    lifecycle::{Service, ServiceSpec, StopOutcome},
    token::ActiveCredential,
};
use ethos_domain::workspace::{
    WorkspaceId,
    agent::{AgentDefinition, AgentId, AgentInput},
    project::ProjectId,
    revision::FileRevision,
    session::{Session, SessionId},
};
use serde::Deserialize;
use serde_json::json;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;
use tokio::{net::TcpListener, sync::Notify};

pub const NAME: &str = "api";

/// Lifecycle ownership of the bound local listener.
pub struct ApiService {
    address: SocketAddr,
    listener: Arc<Mutex<Option<StdTcpListener>>>,
    started: Arc<Notify>,
    shutdown: Arc<Notify>,
    finished: mpsc::Receiver<bool>,
}

/// Runs the HTTP server on the async runtime after lifecycle binding.
pub struct ApiHandle {
    listener: Arc<Mutex<Option<StdTcpListener>>>,
    started: Arc<Notify>,
    shutdown: Arc<Notify>,
    finished: mpsc::Sender<bool>,
    credential: ActiveCredential,
    workspaces: WorkspaceHandle,
}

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

struct ApiFailure {
    status: StatusCode,
    code: &'static str,
}

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        api_error(self.status, self.code)
    }
}

impl ApiService {
    pub fn new(
        address: SocketAddr,
        credential: ActiveCredential,
        workspaces: WorkspaceHandle,
    ) -> (Self, ApiHandle) {
        let listener = Arc::new(Mutex::new(None));
        let started = Arc::new(Notify::new());
        let shutdown = Arc::new(Notify::new());
        let (sender, receiver) = mpsc::channel();
        (
            Self {
                address,
                listener: Arc::clone(&listener),
                started: Arc::clone(&started),
                shutdown: Arc::clone(&shutdown),
                finished: receiver,
            },
            ApiHandle {
                listener,
                started,
                shutdown,
                finished: sender,
                credential,
                workspaces,
            },
        )
    }
}

impl Service for ApiService {
    fn spec(&self) -> ServiceSpec {
        ServiceSpec {
            name: NAME,
            dependencies: &[crate::workspace_service::NAME],
            critical: true,
        }
    }

    fn start(&mut self) -> Result<(), Error> {
        let listener = StdTcpListener::bind(self.address)
            .map_err(|error| Error::new(ErrorCode::Unavailable, format!("API bind: {error}")))?;
        listener.set_nonblocking(true).map_err(api_io)?;
        *self.listener.lock().unwrap() = Some(listener);
        self.started.notify_one();
        Ok(())
    }

    fn recover(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        if self.listener.lock().unwrap().is_some() {
            Ok(())
        } else {
            Err(Error::new(ErrorCode::Unavailable, "API listener is closed"))
        }
    }

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        if self.listener.lock().unwrap().is_none() {
            return Ok(StopOutcome::Completed);
        }
        self.shutdown.notify_one();
        match self
            .finished
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(true) => {
                self.listener.lock().unwrap().take();
                Ok(StopOutcome::Completed)
            }
            Ok(false) => Err(Error::new(ErrorCode::CriticalFailure, "API server failed")),
            Err(_) => {
                // The server may still own accepted requests and admission permits.
                eprintln!("deadline_expired: API requests did not drain before shutdown");
                std::process::exit(4);
            }
        }
    }
}

impl ApiHandle {
    pub async fn serve(self, health: Health) -> Result<(), Error> {
        let result = self.serve_inner(health).await;
        let _ = self.finished.send(result.is_ok());
        result
    }

    async fn serve_inner(&self, health: Health) -> Result<(), Error> {
        self.started.notified().await;
        let listener = self
            .listener
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(|| Error::new(ErrorCode::CriticalFailure, "API listener did not start"))?
            .try_clone()
            .map_err(api_io)?;
        let listener = TcpListener::from_std(listener).map_err(api_io)?;
        let shutdown = Arc::clone(&self.shutdown);
        let server = axum::serve(
            listener,
            router(
                ApiState {
                    health,
                    workspaces: self.workspaces.clone(),
                },
                self.credential.clone(),
            ),
        )
        .with_graceful_shutdown(async move { shutdown.notified().await });
        #[cfg(feature = "test-fixtures")]
        if crate::fixtures::api_exit_armed() {
            tokio::select! {
                result = server => return result.map_err(api_io),
                _ = crate::fixtures::wait_api_exit() => {
                    return Err(Error::new(ErrorCode::CriticalFailure, "API listener fixture exited"));
                }
            }
        }
        server.await.map_err(api_io)
    }
}

fn router(state: ApiState, credential: ActiveCredential) -> Router {
    Router::new()
        .route("/v1/health", get(health_route))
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

async fn workspaces_route(
    State(state): State<ApiState>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_query");
    };
    let cursor = match query.cursor {
        Some(cursor) => match cursor.parse::<WorkspaceId>() {
            Ok(id) => Some(id),
            Err(_) => return api_error(StatusCode::BAD_REQUEST, "invalid_cursor"),
        },
        None => None,
    };
    let entries = match state.workspaces.list() {
        Ok(entries) => entries,
        Err(error) => return workspace_error(error),
    };
    let page: Vec<_> = entries
        .into_iter()
        .filter(|entry| cursor.is_none_or(|cursor| entry.id > cursor))
        .take(101)
        .collect();
    let has_more = page.len() > 100;
    let mut items = Vec::with_capacity(page.len().min(100));
    for entry in page.into_iter().take(100) {
        let id = entry.id;
        let Some(workspace) = entry.cell else {
            items.push(json!({"id": id.to_string(), "name": null, "status": "isolated"}));
            continue;
        };
        match workspace.run(|owner| owner.current_manifest()).await {
            Ok(manifest) => items
                .push(json!({"id": id.to_string(), "name": manifest.name, "status": "available"})),
            Err(error) if error.code == ErrorCode::InvalidConfig => {
                items.push(json!({"id": id.to_string(), "name": null, "status": "isolated"}));
            }
            Err(error) => return workspace_error(error),
        }
    }
    let next_cursor = if has_more {
        items.last().and_then(|item| item["id"].as_str())
    } else {
        None
    };
    Json(json!({"items": items, "next_cursor": next_cursor})).into_response()
}

async fn workspace_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
) -> Response {
    let Ok(id) = workspace_id.parse::<WorkspaceId>() else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let workspace = match state.workspaces.get(id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace.run(|owner| owner.current_manifest()).await {
        Ok(manifest) => file_response(
            json!({"id": manifest.id.to_string(), "name": manifest.name}),
            manifest.revision,
        ),
        Err(error) => workspace_error(error),
    }
}

async fn create_workspace_route(
    State(state): State<ApiState>,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(failure) => return failure.into_response(),
    };
    let admission = match admit(&state.health) {
        Ok(admission) => admission,
        Err(failure) => return failure.into_response(),
    };
    match state.workspaces.create(body.name, admission).await {
        Ok(manifest) => created_response(
            file_response(
                json!({"id": manifest.id.to_string(), "name": manifest.name}),
                manifest.revision,
            ),
            format!("/v1/workspaces/{}", manifest.id),
        ),
        Err(error) => workspace_error(error),
    }
}

async fn rename_workspace_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Response {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let revision = match required_revision(&headers) {
        Ok(revision) => revision,
        Err(failure) => return failure.into_response(),
    };
    let body = match json_body(body) {
        Ok(body) => body,
        Err(failure) => return failure.into_response(),
    };
    let admission = match admit(&state.health) {
        Ok(admission) => admission,
        Err(failure) => return failure.into_response(),
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace
        .run(move |owner| {
            let _admission = admission;
            owner.rename_workspace(revision, &body.name)
        })
        .await
    {
        Ok(manifest) => file_response(
            json!({"id": manifest.id.to_string(), "name": manifest.name}),
            manifest.revision,
        ),
        Err(error) => workspace_error(error),
    }
}

async fn project_route(
    State(state): State<ApiState>,
    Path((workspace_id, project_id)): Path<(String, String)>,
) -> Response {
    let (Ok(workspace_id), Ok(ProjectId::Visible(project_id))) = (
        workspace_id.parse::<WorkspaceId>(),
        project_id.parse::<ProjectId>(),
    ) else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace
        .run(move |owner| owner.project(ProjectId::Visible(project_id)))
        .await
    {
        Ok(project) => file_response(
            json!({
                "id": project.id.to_string(),
                "workspace_id": project.workspace_id.to_string(),
                "name": project.name,
            }),
            project.revision,
        ),
        Err(error) => project_error(error),
    }
}

async fn projects_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let Ok(Query(query)) = query else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_query");
    };
    let cursor = match query.cursor {
        Some(cursor) => match cursor.parse::<ProjectId>() {
            Ok(ProjectId::Visible(id)) => Some(ProjectId::Visible(id)),
            _ => return api_error(StatusCode::BAD_REQUEST, "invalid_cursor"),
        },
        None => None,
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    let listing = match workspace.run(|owner| owner.projects()).await {
        Ok(listing) => listing,
        Err(error) => return project_error(error),
    };
    let page: Vec<_> = listing
        .items
        .into_iter()
        .filter(|project| cursor.is_none_or(|cursor| project.id > cursor))
        .take(101)
        .collect();
    let has_more = page.len() > 100;
    let items: Vec<_> = page
        .into_iter()
        .take(100)
        .map(|project| {
            json!({
                "id": project.id.to_string(),
                "workspace_id": project.workspace_id.to_string(),
                "name": project.name,
            })
        })
        .collect();
    let next_cursor = if has_more {
        items.last().and_then(|item| item["id"].as_str())
    } else {
        None
    };
    Json(json!({"items": items, "next_cursor": next_cursor})).into_response()
}

async fn create_project_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Response {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let body = match json_body(body) {
        Ok(body) => body,
        Err(failure) => return failure.into_response(),
    };
    let admission = match admit(&state.health) {
        Ok(admission) => admission,
        Err(failure) => return failure.into_response(),
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace
        .run(move |owner| {
            let _admission = admission;
            owner.create_project(&body.name)
        })
        .await
    {
        Ok(project) => created_response(
            file_response(
                json!({
                    "id": project.id.to_string(),
                    "workspace_id": project.workspace_id.to_string(),
                    "name": project.name,
                }),
                project.revision,
            ),
            format!("/v1/workspaces/{workspace_id}/projects/{}", project.id),
        ),
        Err(error) => project_error(error),
    }
}

async fn rename_project_route(
    State(state): State<ApiState>,
    Path((workspace_id, project_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Response {
    let (Ok(workspace_id), Ok(ProjectId::Visible(project_id))) = (
        workspace_id.parse::<WorkspaceId>(),
        project_id.parse::<ProjectId>(),
    ) else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let revision = match required_revision(&headers) {
        Ok(revision) => revision,
        Err(failure) => return failure.into_response(),
    };
    let body = match json_body(body) {
        Ok(body) => body,
        Err(failure) => return failure.into_response(),
    };
    let admission = match admit(&state.health) {
        Ok(admission) => admission,
        Err(failure) => return failure.into_response(),
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace
        .run(move |owner| {
            let _admission = admission;
            owner.rename_project(ProjectId::Visible(project_id), revision, &body.name)
        })
        .await
    {
        Ok(project) => file_response(
            json!({
                "id": project.id.to_string(),
                "workspace_id": project.workspace_id.to_string(),
                "name": project.name,
            }),
            project.revision,
        ),
        Err(error) => project_error(error),
    }
}

async fn agent_route(
    State(state): State<ApiState>,
    Path((workspace_id, agent_id)): Path<(String, String)>,
) -> Response {
    let (Ok(workspace_id), Ok(agent_id)) = (
        workspace_id.parse::<WorkspaceId>(),
        agent_id.parse::<AgentId>(),
    ) else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace.run(move |owner| owner.agent(agent_id)).await {
        Ok(agent) => file_response(agent_json(&agent), agent.revision),
        Err(error) => agent_error(error),
    }
}

async fn agents_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let Ok(Query(query)) = query else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_query");
    };
    let cursor = match query.cursor {
        Some(cursor) => match cursor.parse::<AgentId>() {
            Ok(id) => Some(id),
            Err(_) => return api_error(StatusCode::BAD_REQUEST, "invalid_cursor"),
        },
        None => None,
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    let listing = match workspace.run(|owner| owner.agents()).await {
        Ok(listing) => listing,
        Err(error) => return agent_error(error),
    };
    let page: Vec<_> = listing
        .items
        .into_iter()
        .filter(|agent| cursor.is_none_or(|cursor| agent.id > cursor))
        .take(101)
        .collect();
    let has_more = page.len() > 100;
    let items: Vec<_> = page.iter().take(100).map(agent_json).collect();
    let next_cursor = if has_more {
        items.last().and_then(|item| item["id"].as_str())
    } else {
        None
    };
    Json(json!({"items": items, "next_cursor": next_cursor})).into_response()
}

async fn create_agent_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    body: Result<Json<AgentInput>, JsonRejection>,
) -> Response {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let input = match json_body(body) {
        Ok(input) => input,
        Err(failure) => return failure.into_response(),
    };
    let admission = match admit(&state.health) {
        Ok(admission) => admission,
        Err(failure) => return failure.into_response(),
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace
        .run(move |owner| {
            let _admission = admission;
            owner.create_agent(input)
        })
        .await
    {
        Ok(agent) => created_response(
            file_response(agent_json(&agent), agent.revision),
            format!("/v1/workspaces/{workspace_id}/agents/{}", agent.id),
        ),
        Err(error) => agent_error(error),
    }
}

async fn replace_agent_route(
    State(state): State<ApiState>,
    Path((workspace_id, agent_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<AgentInput>, JsonRejection>,
) -> Response {
    let (Ok(workspace_id), Ok(agent_id)) = (
        workspace_id.parse::<WorkspaceId>(),
        agent_id.parse::<AgentId>(),
    ) else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let revision = match required_revision(&headers) {
        Ok(revision) => revision,
        Err(failure) => return failure.into_response(),
    };
    let input = match json_body(body) {
        Ok(input) => input,
        Err(failure) => return failure.into_response(),
    };
    let admission = match admit(&state.health) {
        Ok(admission) => admission,
        Err(failure) => return failure.into_response(),
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace
        .run(move |owner| {
            let _admission = admission;
            owner.replace_agent(agent_id, revision, input)
        })
        .await
    {
        Ok(agent) => file_response(agent_json(&agent), agent.revision),
        Err(error) => agent_error(error),
    }
}

fn agent_json(agent: &AgentDefinition) -> serde_json::Value {
    json!({
        "id": agent.id.to_string(),
        "workspace_id": agent.workspace_id.to_string(),
        "name": agent.input.name,
        "model": agent.input.model,
        "options": agent.input.options,
        "capabilities": agent.input.capabilities,
    })
}

async fn session_route(
    State(state): State<ApiState>,
    Path((workspace_id, session_id)): Path<(String, String)>,
) -> Response {
    let (Ok(workspace_id), Ok(session_id)) = (
        workspace_id.parse::<WorkspaceId>(),
        session_id.parse::<SessionId>(),
    ) else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace.run(move |owner| owner.session(session_id)).await {
        Ok(session) => Json(session_json(&session)).into_response(),
        Err(error) => session_error(error),
    }
}

async fn sessions_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    query: Result<Query<SessionQuery>, QueryRejection>,
) -> Response {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let Ok(Query(query)) = query else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_query");
    };
    let cursor = match query.cursor {
        Some(cursor) => match cursor.parse::<SessionId>() {
            Ok(id) => Some(id),
            Err(_) => return api_error(StatusCode::BAD_REQUEST, "invalid_cursor"),
        },
        None => None,
    };
    let project_id = match query.project_id {
        Some(project_id) => match project_id.parse::<ProjectId>() {
            Ok(id) => Some(id),
            Err(_) => return api_error(StatusCode::BAD_REQUEST, "invalid_project_id"),
        },
        None => None,
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace
        .run(move |owner| owner.session_page(project_id, cursor))
        .await
    {
        Ok(page) => Json(json!({
            "items": page.items.iter().map(session_json).collect::<Vec<_>>(),
            "next_cursor": page.next_cursor.map(|id| id.to_string()),
        }))
        .into_response(),
        Err(error) => session_error(error),
    }
}

async fn create_session_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    body: Result<Json<SessionInput>, JsonRejection>,
) -> Response {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return api_error(StatusCode::NOT_FOUND, "not_found");
    };
    let body = match json_body(body) {
        Ok(body) => body,
        Err(failure) => return failure.into_response(),
    };
    let agent_id = match body.agent_id.parse::<AgentId>() {
        Ok(id) => id,
        Err(_) => return api_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"),
    };
    let project_id = match body.project_id {
        Some(project_id) => match project_id.parse::<ProjectId>() {
            Ok(ProjectId::Visible(id)) => Some(ProjectId::Visible(id)),
            _ => return api_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"),
        },
        None => None,
    };
    let admission = match admit(&state.health) {
        Ok(admission) => admission,
        Err(failure) => return failure.into_response(),
    };
    let workspace = match state.workspaces.get(workspace_id) {
        Ok(workspace) => workspace,
        Err(error) => return workspace_error(error),
    };
    match workspace
        .run(move |owner| {
            let _admission = admission;
            #[cfg(feature = "test-fixtures")]
            crate::fixtures::before_session_create();
            owner.create_session(project_id, agent_id)
        })
        .await
    {
        Ok(session) => {
            let mut response = Json(session_json(&session)).into_response();
            response.headers_mut().insert(
                ETAG,
                HeaderValue::from_str(&format!("\"{}\"", session.revision)).unwrap(),
            );
            created_response(
                response,
                format!("/v1/workspaces/{workspace_id}/sessions/{}", session.id),
            )
        }
        Err(error) => session_error(error),
    }
}

fn session_json(session: &Session) -> serde_json::Value {
    let project_id = match session.project_id {
        ProjectId::Default => None,
        id => Some(id.to_string()),
    };
    json!({
        "id": session.id.to_string(),
        "workspace_id": session.workspace_id.to_string(),
        "project_id": project_id,
        "agent_id": session.agent_id.to_string(),
        "created_at": session.created_at,
        "updated_at": session.updated_at,
        "revision": session.revision,
    })
}

fn file_response(body: serde_json::Value, revision: FileRevision) -> Response {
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
        return Err(ApiFailure {
            status: StatusCode::PRECONDITION_REQUIRED,
            code: "precondition_required",
        });
    };
    if values.next().is_some() {
        return Err(ApiFailure {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_precondition",
        });
    }
    value
        .to_str()
        .ok()
        .and_then(|text| text.strip_prefix('"')?.strip_suffix('"'))
        .and_then(|text| text.parse().ok())
        .ok_or(ApiFailure {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_precondition",
        })
}

fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiFailure> {
    body.map(|Json(body)| body).map_err(json_error)
}

fn admit(health: &Health) -> Result<Admission, ApiFailure> {
    match health.admit() {
        Ok(admission) => Ok(admission),
        Err(_) if health.status().state == HealthState::Maintenance => Err(ApiFailure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "maintenance",
        }),
        Err(_) => Err(ApiFailure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "unavailable",
        }),
    }
}

fn agent_error(error: Error) -> Response {
    domain_error(error, "agent_unavailable")
}

fn session_error(error: Error) -> Response {
    domain_error(error, "session_unavailable")
}

fn project_error(error: Error) -> Response {
    domain_error(error, "project_unavailable")
}

fn json_error(error: JsonRejection) -> ApiFailure {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ApiFailure {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            code: "body_too_large",
        }
    } else {
        ApiFailure {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_json",
        }
    }
}

fn workspace_error(error: Error) -> Response {
    domain_error(error, "workspace_isolated")
}

fn domain_error(error: Error, damaged_code: &'static str) -> Response {
    match error.code {
        ErrorCode::NotFound => api_error(StatusCode::NOT_FOUND, "not_found"),
        ErrorCode::InvalidRequest => api_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"),
        ErrorCode::StaleRevision => api_error(StatusCode::PRECONDITION_FAILED, "stale_revision"),
        ErrorCode::InvalidConfig => api_error(StatusCode::SERVICE_UNAVAILABLE, damaged_code),
        ErrorCode::DependencyUnavailable => {
            api_error(StatusCode::SERVICE_UNAVAILABLE, "workspace_isolated")
        }
        ErrorCode::WorkspaceOverloaded => {
            api_error(StatusCode::SERVICE_UNAVAILABLE, "workspace_overloaded")
        }
        ErrorCode::Unavailable => api_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        _ => api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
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

fn api_io(error: std::io::Error) -> Error {
    Error::new(ErrorCode::CriticalFailure, format!("API listener: {error}"))
}
