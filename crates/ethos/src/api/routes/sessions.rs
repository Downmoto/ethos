use super::*;

pub(super) async fn session_route(
    State(state): State<ApiState>,
    Path((workspace_id, session_id)): Path<(String, String)>,
) -> Result<Response, ApiFailure> {
    let workspace_id = parse_id(&workspace_id)?;
    let session_id = parse_id(&session_id)?;
    let session = state
        .workspace(workspace_id)?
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
    let workspace_id = parse_id(&workspace_id)?;
    let query = query_params(query)?;
    let cursor = optional_id(query.cursor.as_deref(), INVALID_CURSOR)?;
    let project_id = optional_id(
        query.project_id.as_deref(),
        ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_project_id"),
    )?;
    let page = state
        .workspace(workspace_id)?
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
    let workspace_id = parse_id(&workspace_id)?;
    let body = json_body(body)?;
    let agent_id = body.agent_id.parse().map_err(|_| INVALID_REQUEST)?;
    let project_id = body
        .project_id
        .as_deref()
        .map(|id| visible_project(id, INVALID_REQUEST))
        .transpose()?;
    let session = state
        .write(workspace_id, session_error, move |owner| {
            #[cfg(feature = "test-fixtures")]
            crate::fixtures::before_session_create();
            owner.create_session(project_id, agent_id)
        })
        .await?;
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
    let workspace = parse_id(&workspace)?;
    let session = parse_id(&session)?;
    let query = query_params(query)?;
    let after = query
        .cursor
        .map(|value| {
            value
                .parse::<u64>()
                .ok()
                .filter(|n| (1..=i64::MAX as u64).contains(n) && n.to_string() == value)
                .ok_or(INVALID_CURSOR)
        })
        .transpose()?;
    let page = state
        .workspace(workspace)?
        .run(move |owner| owner.session_events(session, after))
        .await
        .map_err(session_error)?;
    Ok(Json(page).into_response())
}
