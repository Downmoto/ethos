use super::*;

pub(super) async fn workspaces_route(
    State(state): State<ApiState>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiFailure> {
    let Ok(Query(query)) = query else {
        return Err(ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_query"));
    };
    let cursor = match query.cursor {
        Some(cursor) => match cursor.parse::<WorkspaceId>() {
            Ok(id) => Some(id),
            Err(_) => return Err(ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_cursor")),
        },
        None => None,
    };
    let entries = state.workspaces.list().map_err(workspace_error)?;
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
            Err(error) => return Err(workspace_error(error)),
        }
    }
    let next_cursor = if has_more {
        items.last().and_then(|item| item["id"].as_str())
    } else {
        None
    };
    Ok(Json(json!({"items": items, "next_cursor": next_cursor})).into_response())
}

pub(super) async fn workspace_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
) -> Result<Response, ApiFailure> {
    let Ok(id) = workspace_id.parse::<WorkspaceId>() else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let workspace = state.workspaces.get(id).map_err(workspace_error)?;
    let manifest = workspace
        .run(|owner| owner.current_manifest())
        .await
        .map_err(workspace_error)?;
    Ok(revision_response(
        json!({"id": manifest.id.to_string(), "name": manifest.name}),
        manifest.revision,
    ))
}

pub(super) async fn create_workspace_route(
    State(state): State<ApiState>,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let body = json_body(body)?;
    let admission = admit(&state.health)?;
    let manifest = state
        .workspaces
        .create(body.name, admission)
        .await
        .map_err(workspace_error)?;
    Ok(created_response(
        revision_response(
            json!({"id": manifest.id.to_string(), "name": manifest.name}),
            manifest.revision,
        ),
        format!("/v1/workspaces/{}", manifest.id),
    ))
}

pub(super) async fn rename_workspace_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let Ok(workspace_id) = workspace_id.parse::<WorkspaceId>() else {
        return Err(ApiFailure::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let revision = required_revision(&headers)?;
    let body = json_body(body)?;
    let admission = admit(&state.health)?;
    let workspace = state
        .workspaces
        .get(workspace_id)
        .map_err(workspace_error)?;
    let manifest = workspace
        .run(move |owner| {
            let _admission = admission;
            owner.rename_workspace(revision, &body.name)
        })
        .await
        .map_err(workspace_error)?;
    Ok(revision_response(
        json!({"id": manifest.id.to_string(), "name": manifest.name}),
        manifest.revision,
    ))
}
