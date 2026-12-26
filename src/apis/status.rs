//! Refusals under `/apis` in the shape the frontend reads them: a `Status` with a reason, which
//! is how its save dialog tells a forbidden or invalid save from any other failure.
//! Dependencies: none. Main function: refusals. Side effects: None.

use axum::{
    Json,
    body::to_bytes,
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use serde_json::{Value, json};

pub(crate) async fn refusals(response: Response) -> Response {
    let code = response.status();
    if !code.is_client_error() && !code.is_server_error() {
        return response;
    }
    let body = to_bytes(response.into_body(), 1 << 16).await.unwrap_or_default();
    let parsed = serde_json::from_slice::<Value>(&body).ok();
    if let Some(status) = parsed
        .as_ref()
        .filter(|value| value["kind"] == "Status" && value["status"] == "Failure" && value["code"] == code.as_u16())
    {
        return (code, Json(status)).into_response();
    }
    // A body the extractors refuse is told in plain text.
    let message = parsed
        .and_then(|body| body["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
    let reason = match code {
        StatusCode::BAD_REQUEST => "BadRequest",
        StatusCode::UNAUTHORIZED => "Unauthorized",
        StatusCode::FORBIDDEN => "Forbidden",
        StatusCode::NOT_FOUND => "NotFound",
        // A change made in between, or else a name that is taken.
        StatusCode::CONFLICT if message == super::STALE => "Conflict",
        StatusCode::CONFLICT => "AlreadyExists",
        StatusCode::PRECONDITION_FAILED => "Conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "RequestEntityTooLarge",
        StatusCode::UNPROCESSABLE_ENTITY => "Invalid",
        _ => "InternalError",
    };
    let status = json!({ "kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
                         "message": message, "reason": reason, "code": code.as_u16() });
    (code, Json(status)).into_response()
}
