use super::*;

pub(super) async fn workspaces_route(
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

pub(super) async fn workspace_route(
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

pub(super) async fn create_workspace_route(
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

pub(super) async fn rename_workspace_route(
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
