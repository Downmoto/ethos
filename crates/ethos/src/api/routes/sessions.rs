use super::*;

pub(super) async fn session_route(
    State(state): State<ApiState>,
    Path((workspace_id, session_id)): Path<(String, String)>,
) -> Result<Response, ApiFailure> {
    let (Ok(workspace_id), Ok(session_id)) = (
        workspace_id.parse::<WorkspaceId>(),
        session_id.parse::<SessionId>(),
    ) else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let session = workspace
        .run(move |owner| owner.session(session_id))
        .await
        .map_err(session_error)?;
    Ok(Json(session_json(&session)).into_response())
}

pub(super) async fn sessions_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    query: Result<Query<SessionQuery>, QueryRejection>,
) -> Result<Response, ApiFailure> {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let Ok(Query(query)) = query else {
        return Err(ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_query"));
    };
    let cursor = match query.cursor {
        Some(cursor) => match cursor.parse::<SessionId>() {
            Ok(id) => Some(id),
            Err(_) => return Err(ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_cursor")),
        },
        None => None,
    };
    let project_id = match query.project_id {
        Some(project_id) => match project_id.parse::<ProjectId>() {
            Ok(id) => Some(id),
            Err(_) => {
                return Err(ApiFailure::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_project_id",
                ));
            }
        },
        None => None,
    };
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let page = workspace
        .run(move |owner| owner.session_page(project_id, cursor))
        .await
        .map_err(session_error)?;
    Ok(Json(json!({
        "items": page.items.iter().map(session_json).collect::<Vec<_>>(),
        "next_cursor": page.next_cursor.map(|id| id.to_string()),
    }))
    .into_response())
}

pub(super) async fn create_session_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    body: Result<Json<SessionInput>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let body = json_body(body)?;
    let agent_id = match body.agent_id.parse::<AgentId>() {
        Ok(id) => id,
        Err(_) => {
            return Err(ApiFailure::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_request",
            ));
        }
    };
    let project_id = match body.project_id {
        Some(project_id) => match project_id.parse::<ProjectId>() {
            Ok(ProjectId::Visible(id)) => Some(ProjectId::Visible(id)),
            _ => {
                return Err(ApiFailure::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_request",
                ));
            }
        },
        None => None,
    };
    let admission = admit(&state.health)?;
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let session = workspace
        .run(move |owner| {
            let _admission = admission;
            #[cfg(feature = "test-fixtures")]
            crate::fixtures::before_session_create();
            owner.create_session(project_id, agent_id)
        })
        .await
        .map_err(session_error)?;
    Ok(created_response(
        revision_response(session_json(&session), session.revision),
        format!("/v1/workspaces/{workspace_id}/sessions/{}", session.id),
    ))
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

pub(super) async fn session_events_route(
    State(state): State<ApiState>,
    Path((workspace, session)): Path<(String, String)>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiFailure> {
    let (Ok(workspace), Ok(session)) = (
        workspace.parse::<WorkspaceId>(),
        session.parse::<SessionId>(),
    ) else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let Query(query) =
        query.map_err(|_| ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_query"))?;
    let after = query
        .cursor
        .map(|value| {
            value
                .parse::<u64>()
                .ok()
                .filter(|n| (1..=i64::MAX as u64).contains(n) && n.to_string() == value)
                .ok_or(ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_cursor"))
        })
        .transpose()?;
    let page = state
        .workspaces
        .get(workspace)
        .map_err(workspace_error)?
        .run(move |owner| owner.session_events(session, after))
        .await
        .map_err(session_error)?;
    Ok(Json(page).into_response())
}
