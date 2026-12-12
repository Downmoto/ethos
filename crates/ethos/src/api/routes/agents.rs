use super::*;

pub(super) async fn agent_route(
    State(state): State<ApiState>,
    Path((workspace_id, agent_id)): Path<(String, String)>,
) -> Result<Response, ApiFailure> {
    let (Ok(workspace_id), Ok(agent_id)) = (
        workspace_id.parse::<WorkspaceId>(),
        agent_id.parse::<AgentId>(),
    ) else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let agent = workspace
        .run(move |owner| owner.agent(agent_id))
        .await
        .map_err(agent_error)?;
    Ok(revision_response(agent_json(&agent), agent.revision))
}

pub(super) async fn agents_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiFailure> {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let Ok(Query(query)) = query else {
        return Err(ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_query"));
    };
    let cursor = match query.cursor {
        Some(cursor) => match cursor.parse::<AgentId>() {
            Ok(id) => Some(id),
            Err(_) => return Err(ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_cursor")),
        },
        None => None,
    };
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let listing = workspace
        .run(|owner| owner.agents())
        .await
        .map_err(agent_error)?;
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
    Ok(Json(json!({"items": items, "next_cursor": next_cursor})).into_response())
}

pub(super) async fn create_agent_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    body: Result<Json<AgentSpec>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let input = json_body(body)?;
    let admission = admit(&state.health)?;
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let agent = workspace
        .run(move |owner| {
            let _admission = admission;
            owner.create_agent(input)
        })
        .await
        .map_err(agent_error)?;
    Ok(created_response(
        revision_response(agent_json(&agent), agent.revision),
        format!("/v1/workspaces/{workspace_id}/agents/{}", agent.id),
    ))
}

pub(super) async fn replace_agent_route(
    State(state): State<ApiState>,
    Path((workspace_id, agent_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<AgentSpec>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let (Ok(workspace_id), Ok(agent_id)) = (
        workspace_id.parse::<WorkspaceId>(),
        agent_id.parse::<AgentId>(),
    ) else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let revision = required_revision(&headers)?;
    let input = json_body(body)?;
    let admission = admit(&state.health)?;
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let agent = workspace
        .run(move |owner| {
            let _admission = admission;
            owner.replace_agent(agent_id, revision, input)
        })
        .await
        .map_err(agent_error)?;
    Ok(revision_response(agent_json(&agent), agent.revision))
}

fn agent_json(agent: &AgentDefinition) -> serde_json::Value {
    json!({
        "id": agent.id.to_string(),
        "workspace_id": agent.workspace_id.to_string(),
        "name": agent.spec.name,
        "model": agent.spec.model,
        "options": agent.spec.options,
        "capabilities": agent.spec.capabilities,
    })
}
