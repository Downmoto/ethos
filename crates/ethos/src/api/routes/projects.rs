use super::*;

pub(super) async fn project_route(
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

pub(super) async fn projects_route(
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

pub(super) async fn create_project_route(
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

pub(super) async fn rename_project_route(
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
