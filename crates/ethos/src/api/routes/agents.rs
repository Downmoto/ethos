use super::*;

pub(super) async fn agent_route(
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

pub(super) async fn agents_route(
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

pub(super) async fn create_agent_route(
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

pub(super) async fn replace_agent_route(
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
