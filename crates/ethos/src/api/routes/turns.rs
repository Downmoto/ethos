use super::*;
use crate::api::stream_io::StreamDeadline;
use are::{AreHandle, TurnKey};
use axum::{
    Extension,
    response::sse::{Event, KeepAlive, Sse},
};
use futures_util::stream;
use tokio::sync::watch;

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
        ErrorCode::ProviderCredentialInvalid | ErrorCode::ProviderCredentialMissing => {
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

fn last_event_id(headers: &HeaderMap) -> Result<Option<u64>, ApiFailure> {
    let mut values = headers.get_all("last-event-id").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let invalid = ApiFailure::new(StatusCode::BAD_REQUEST, "invalid_last_event_id");
    if values.next().is_some() || !value.as_bytes().iter().all(u8::is_ascii_digit) {
        return Err(invalid);
    }
    value
        .to_str()
        .ok()
        .and_then(|id| id.parse().ok())
        .map(Some)
        .ok_or(invalid)
}

pub(super) async fn turn_events_route(
    Extension(are): Extension<AreHandle>,
    axum::extract::ConnectInfo(deadline): axum::extract::ConnectInfo<StreamDeadline>,
    Extension(shutdown): Extension<watch::Receiver<()>>,
    Path(ids): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiFailure> {
    let key = turn_key(ids)?;
    let after = last_event_id(&headers)?;
    // Validate ownership before committing the HTTP status.
    let subscription = are.subscribe(key, after).await.map_err(turn_error)?;
    deadline.enable();
    // Pull from the bounded replay page only as the HTTP body is polled.
    let events = stream::try_unfold(
        (subscription, shutdown),
        |(mut subscription, mut shutdown)| async move {
            let next = tokio::select! {
                biased;
                _ = shutdown.changed() => None,
                result = subscription.next() => result?,
            };
            let Some(event) = next else {
                return Ok::<_, axum::BoxError>(None);
            };
            if event.kind.contains(['\r', '\n']) {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidData).into());
            }
            let frame = Event::default()
                .id(event.sequence.to_string())
                .event(event.kind)
                .json_data(event.payload)?;
            Ok(Some((frame, (subscription, shutdown))))
        },
    );
    Ok((
        [("x-accel-buffering", "no"), ("connection", "close")],
        Sse::new(events).keep_alive(KeepAlive::default()),
    )
        .into_response())
}

pub(super) async fn turn_context_route(
    State(state): State<ApiState>,
    Path(ids): Path<(String, String, String)>,
) -> Result<Response, ApiFailure> {
    let key = turn_key(ids)?;
    let context = state
        .workspaces
        .get(key.workspace)
        .map_err(workspace_error)?
        .run(move |owner| owner.turn_context(key.session, key.turn))
        .await
        .map_err(turn_error)?;
    Ok(Json(context).into_response())
}
