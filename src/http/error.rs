use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Serialize, JsonSchema)]
pub struct Problem {
    pub code: &'static str,
    /// With `folder_in_use`: the library that has the folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// With `invalid_network` and `invalid_address`: the entry that is wrong.
    /// With `request_refused`: the reason, in English.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

pub struct ApiError(StatusCode, Problem);

impl ApiError {
    pub(in crate::http) fn into_problem(self) -> (StatusCode, Problem) {
        (self.0, self.1)
    }

    pub fn status(&self) -> StatusCode {
        self.0
    }

    pub fn new(status: StatusCode, code: &'static str) -> Self {
        Self(
            status,
            Problem {
                code,
                library: None,
                value: None,
            },
        )
    }

    /// Names the library that a refusal is about.
    pub(in crate::http) fn naming(mut self, library: String) -> Self {
        self.1.library = Some(library);
        self
    }

    /// Names the value that a refusal is about.
    pub(in crate::http) fn about(mut self, value: String) -> Self {
        self.1.value = Some(value);
        self
    }

    pub fn unavailable(error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "service unavailable");
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        match error {
            sqlx::Error::RowNotFound => Self::new(StatusCode::NOT_FOUND, "not_found"),
            sqlx::Error::Database(ref e) if e.is_unique_violation() => {
                Self::new(StatusCode::CONFLICT, "already_exists")
            }
            sqlx::Error::Database(ref e)
                if e.is_foreign_key_violation() || e.is_check_violation() =>
            {
                Self::new(StatusCode::BAD_REQUEST, "invalid_input")
            }
            e => Self::unavailable(e),
        }
    }
}

// Routes declare the status codes they can return.
impl aide::OperationOutput for ApiError {
    type Inner = Problem;
}
