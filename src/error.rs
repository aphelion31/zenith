//! The one error shape of the HTTP API: a status code and `{ "message": "..." }`.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};

#[derive(Debug)]
pub struct Error(StatusCode, &'static str);

impl Error {
    pub const fn new(status: StatusCode, message: &'static str) -> Self {
        Self(status, message)
    }

    pub const fn status(&self) -> StatusCode {
        self.0
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}

impl std::error::Error for Error {}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        // Raised by the quota triggers.
        if error.as_database_error().and_then(|db| db.code()).as_deref() == Some("ZQ001") {
            return Self(StatusCode::FORBIDDEN, "Quota reached");
        }
        tracing::error!(%error, "database error");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
    }
}

/// What a person is told when something unexpected broke, from `log.user_facing_default_error`.
pub static UNEXPECTED: std::sync::OnceLock<String> = std::sync::OnceLock::new();

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let own = UNEXPECTED.get().filter(|_| self.0 == StatusCode::INTERNAL_SERVER_ERROR);
        let message = own.map_or(self.1, String::as_str);
        (self.0, Json(serde_json::json!({ "message": message }))).into_response()
    }
}
