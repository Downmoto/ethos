use super::*;
use are::{AreHandle, TurnKey};
use axum::Extension;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TurnInput {
    content: String,
}

fn parse_id<T: std::str::FromStr>(value: &str) -> Result<T, ApiFailure> {
    value
        .parse()
        .map_err(|_| ApiFailure::new(StatusCode::NOT_FOUND, "not_found"))
}

fn turn_key((workspace, session, turn): (String, String, String)) -> Result<TurnKey, ApiFailure> {
    Ok(TurnKey {
        workspace: parse_id(&workspace)?,
        session: parse_id(&session)?,
        turn: parse_id(&turn)?,
    })
}

fn turn_error(error: Error) -> ApiFailure {
    match error.code {
        ErrorCode::ProviderCredentialMissing => {
            ApiFailure::new(StatusCode::SERVICE_UNAVAILABLE, error.code.as_str())
        }
        _ => domain_error(error, "turn_unavailable"),
    }
}

pub(super) async fn turn_submit_route(
    Extension(are): Extension<AreHandle>,
    Path((workspace, session)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<TurnInput>, JsonRejection>,
) -> Result<Response, ApiFailure> {
    let workspace = parse_id(&workspace)?;
    let session = parse_id(&session)?;
    let mut keys = headers.get_all("idempotency-key").iter();
    let key = keys
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|key| !key.trim().is_empty() && keys.next().is_none())
        .ok_or(ApiFailure::new(
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
        ))?;
    let input = json_body(body)?;
    let admitted = are
        .submit(workspace, session, key.to_owned(), input.content)
        .await
        .map_err(turn_error)?;
    let id = admitted.turn.to_string();
    let location = format!("/v1/workspaces/{workspace}/sessions/{session}/turns/{id}");
    Ok((
        StatusCode::ACCEPTED,
        [(LOCATION, location)],
        Json(json!({"id": id})),
    )
        .into_response())
}

pub(super) async fn turn_status_route(
    Extension(are): Extension<AreHandle>,
    Path(ids): Path<(String, String, String)>,
) -> Result<Response, ApiFailure> {
    let status = are.get(turn_key(ids)?).await.map_err(turn_error)?;
    Ok(Json(status).into_response())
}

pub(super) async fn turn_cancel_route(
    Extension(are): Extension<AreHandle>,
    Path(ids): Path<(String, String, String)>,
) -> Result<StatusCode, ApiFailure> {
    are.cancel(turn_key(ids)?).await.map_err(turn_error)?;
    Ok(StatusCode::NO_CONTENT)
}
