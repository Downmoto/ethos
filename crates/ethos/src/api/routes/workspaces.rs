use super::*;

pub(super) async fn workspaces_route(
    State(state): State<ApiState>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiFailure> {
    let query = query_params(query)?;
    let cursor = optional_id(query.cursor.as_deref(), INVALID_CURSOR)?;
    let entries = state.workspaces.list().map_err(workspace_error)?;
    let mut remaining = entries
        .into_iter()
        .filter(|entry| cursor.is_none_or(|after| entry.id > after));
    let mut items = Vec::new();
    for entry in remaining.by_ref().take(PAGE) {
        let name = match entry.cell {
            None => None,
            Some(workspace) => match workspace.run(|owner| owner.current_manifest()).await {
                Ok(manifest) => Some(manifest.name),
                Err(error) if error.code == ErrorCode::InvalidConfig => None,
                Err(error) => return Err(workspace_error(error)),
            },
        };
        let status = if name.is_some() {
            "available"
        } else {
            "isolated"
        };
        items.push(json!({"id": entry.id.to_string(), "name": name, "status": status}));
    }
    Ok(page_response(items, remaining.next().is_some()))
}

fn manifest_response(manifest: &ethos_domain::workspace::WorkspaceManifest) -> Response {
    revision_response(
        json!({"id": manifest.id.to_string(), "name": manifest.name}),
        manifest.revision,
    )
}

pub(super) async fn workspace_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
) -> Result<Response, ApiFailure> {
    let id = parse_id(&workspace_id)?;
    let manifest = state
        .workspace(id)?
        .run(|owner| owner.current_manifest())
        .await
        .map_err(workspace_error)?;
    Ok(manifest_response(&manifest))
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
        manifest_response(&manifest),
        format!("/v1/workspaces/{}", manifest.id),
    ))
}

pub(super) async fn rename_workspace_route(
    State(state): State<ApiState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<NameInput>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let workspace_id = parse_id(&workspace_id)?;
    let revision = required_revision(&headers)?;
    let body = json_body(body)?;
    let manifest = state
        .write(workspace_id, workspace_error, move |owner| {
            owner.rename_workspace(revision, &body.name)
        })
        .await?;
    Ok(manifest_response(&manifest))
}
