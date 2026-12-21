use super::*;

pub(super) async fn agent_route(
    State(state): State<ApiState>,
    Path((workspace_id, agent_id)): Path<(String, String)>,
) -> Result<Response, ApiFailure> {
    let workspace_id = parse_id(&workspace_id)?;
    let agent_id = parse_id(&agent_id)?;
    let agent = state
        .workspace(workspace_id)?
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
    let workspace_id = parse_id(&workspace_id)?;
    let query = query_params(query)?;
    let cursor = optional_id(query.cursor.as_deref(), INVALID_CURSOR)?;
    let listing = state
        .workspace(workspace_id)?
        .run(|owner| owner.agents())
        .await
        .map_err(agent_error)?;
    Ok(listing_page(
        listing.items,
        cursor,
        |item| item.id,
        agent_json,
    ))
}

pub(super) async fn create_agent_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    body: Result<Json<AgentSpec>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let workspace_id = parse_id(&workspace_id)?;
    let input = json_body(body)?;
    let agent = state
        .write(workspace_id, agent_error, move |owner| {
            owner.create_agent(input)
        })
        .await?;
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
    let workspace_id = parse_id(&workspace_id)?;
    let agent_id = parse_id(&agent_id)?;
    let revision = required_revision(&headers)?;
    let input = json_body(body)?;
    let agent = state
        .write(workspace_id, agent_error, move |owner| {
            owner.replace_agent(agent_id, revision, input)
        })
        .await?;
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
