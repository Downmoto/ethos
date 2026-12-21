use super::*;
use ethos_domain::workspace::project::ProjectManifest;

pub(super) async fn project_route(
    State(state): State<ApiState>,
    Path((workspace_id, project_id)): Path<(String, String)>,
) -> Result<Response, ApiFailure> {
    let workspace_id = parse_id(&workspace_id)?;
    let project_id = visible_project(&project_id, NOT_FOUND)?;
    let project = state
        .workspace(workspace_id)?
        .run(move |owner| owner.project(project_id))
        .await
        .map_err(project_error)?;
    Ok(revision_response(project_json(&project), project.revision))
}

pub(super) async fn projects_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiFailure> {
    let workspace_id = parse_id(&workspace_id)?;
    let query = query_params(query)?;
    let cursor = query
        .cursor
        .as_deref()
        .map(|id| visible_project(id, INVALID_CURSOR))
        .transpose()?;
    let listing = state
        .workspace(workspace_id)?
        .run(|owner| owner.projects())
        .await
        .map_err(project_error)?;
    Ok(listing_page(
        listing.items,
        cursor,
        |item| item.id,
        project_json,
    ))
}

pub(super) async fn create_project_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let workspace_id = parse_id(&workspace_id)?;
    let body = json_body(body)?;
    let project = state
        .write(workspace_id, project_error, move |owner| {
            owner.create_project(&body.name)
        })
        .await?;
    Ok(created_response(
        revision_response(project_json(&project), project.revision),
        format!("/v1/workspaces/{workspace_id}/projects/{}", project.id),
    ))
}

pub(super) async fn rename_project_route(
    State(state): State<ApiState>,
    Path((workspace_id, project_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let workspace_id = parse_id(&workspace_id)?;
    let project_id = visible_project(&project_id, NOT_FOUND)?;
    let revision = required_revision(&headers)?;
    let body = json_body(body)?;
    let project = state
        .write(workspace_id, project_error, move |owner| {
            owner.rename_project(project_id, revision, &body.name)
        })
        .await?;
    Ok(revision_response(project_json(&project), project.revision))
}

fn project_json(project: &ProjectManifest) -> serde_json::Value {
    json!({
        "id": project.id.to_string(),
        "workspace_id": project.workspace_id.to_string(),
        "name": project.name,
    })
}
