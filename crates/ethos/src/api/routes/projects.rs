use super::*;
use ethos_domain::workspace::project::ProjectManifest;

pub(super) async fn project_route(
    State(state): State<ApiState>,
    Path((workspace_id, project_id)): Path<(String, String)>,
) -> Result<Response, ApiFailure> {
    let (Ok(workspace_id), Ok(ProjectId::Visible(project_id))) = (
        workspace_id.parse::<WorkspaceId>(),
        project_id.parse::<ProjectId>(),
    ) else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let project = workspace
        .run(move |owner| owner.project(ProjectId::Visible(project_id)))
        .await
        .map_err(project_error)?;
    Ok(revision_response(project_json(&project), project.revision))
}

pub(super) async fn projects_route(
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
        Some(cursor) => match cursor.parse::<ProjectId>() {
            Ok(ProjectId::Visible(id)) => Some(ProjectId::Visible(id)),
            _ => return Err(ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_cursor")),
        },
        None => None,
    };
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let listing = workspace
        .run(|owner| owner.projects())
        .await
        .map_err(project_error)?;
    let page: Vec<_> = listing
        .items
        .into_iter()
        .filter(|project| cursor.is_none_or(|cursor| project.id > cursor))
        .take(101)
        .collect();
    let has_more = page.len() > 100;
    let items: Vec<_> = page.iter().take(100).map(project_json).collect();
    let next_cursor = if has_more {
        items.last().and_then(|item| item["id"].as_str())
    } else {
        None
    };
    Ok(Json(json!({"items": items, "next_cursor": next_cursor})).into_response())
}

pub(super) async fn create_project_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let body = json_body(body)?;
    let admission = admit(&state.health)?;
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let project = workspace
        .run(move |owner| {
            let _admission = admission;
            owner.create_project(&body.name)
        })
        .await
        .map_err(project_error)?;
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
    let (Ok(workspace_id), Ok(ProjectId::Visible(project_id))) = (
        workspace_id.parse::<WorkspaceId>(),
        project_id.parse::<ProjectId>(),
    ) else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let revision = required_revision(&headers)?;
    let body = json_body(body)?;
    let admission = admit(&state.health)?;
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let project = workspace
        .run(move |owner| {
            let _admission = admission;
            owner.rename_project(ProjectId::Visible(project_id), revision, &body.name)
        })
        .await
        .map_err(project_error)?;
    Ok(revision_response(project_json(&project), project.revision))
}

fn project_json(project: &ProjectManifest) -> serde_json::Value {
    json!({
        "id": project.id.to_string(),
        "workspace_id": project.workspace_id.to_string(),
        "name": project.name,
    })
}
