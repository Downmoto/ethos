use super::*;

pub(super) async fn session_route(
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

pub(super) async fn sessions_route(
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

pub(super) async fn create_session_route(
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
