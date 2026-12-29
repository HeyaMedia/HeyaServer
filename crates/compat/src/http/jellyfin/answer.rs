//! Answers in the form that Jellyfin's apps read.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use uuid::Uuid;

use crate::http::ApiError;

/// Why a request gets no result.
#[derive(Debug)]
pub(super) enum Refusal {
    /// No sign-in, or one that has ended. Apps then ask for the password.
    SignedOut,
    /// The account may not do this. Apps stay signed in.
    Forbidden,
    /// Unknown, or not open to the account. Both look the same.
    Missing,
    Invalid(&'static str),
    /// Heya does not offer this part of the API.
    Unsupported,
    Unavailable,
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, title) = match self {
            // Real servers send no text with this one.
            Self::SignedOut => return StatusCode::UNAUTHORIZED.into_response(),
            Self::Forbidden => (StatusCode::FORBIDDEN, "Forbidden"),
            Self::Missing => (StatusCode::NOT_FOUND, "Not Found"),
            Self::Invalid(_) => (StatusCode::BAD_REQUEST, "The request is not valid"),
            Self::Unsupported => (StatusCode::NOT_IMPLEMENTED, "Heya does not support this"),
            Self::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "Try again later"),
        };
        let mut body = json!({"title": title, "status": status.as_u16()});
        if let Self::Invalid(field) = self {
            body["errors"] = json!({field: ["The value is not valid."]});
        }
        let mut response = (status, Json(body)).into_response();
        if let Self::Invalid(field) = self {
            response.extensions_mut().insert(super::log::Field(field));
        }
        response
    }
}

impl From<sqlx::Error> for Refusal {
    fn from(error: sqlx::Error) -> Self {
        tracing::error!(target: "heya::http::jellyfin::answer", %error, "a Jellyfin request failed");
        Self::Unavailable
    }
}

/// A refusal by a function behind Heya's own routes.
impl From<ApiError> for Refusal {
    fn from(error: ApiError) -> Self {
        let (status, problem) = error.into_problem();
        match status {
            // Another device has to stop first. The app stays signed in.
            StatusCode::CONFLICT if problem.code == "stream_limit" => Self::Forbidden,
            // The file or a limit changed just now.
            StatusCode::CONFLICT => Self::Unavailable,
            StatusCode::UNAUTHORIZED => Self::SignedOut,
            StatusCode::FORBIDDEN => Self::Forbidden,
            StatusCode::NOT_FOUND => Self::Missing,
            // Too much at once. The app can ask again.
            StatusCode::TOO_MANY_REQUESTS => Self::Unavailable,
            status if status.is_client_error() => Self::Invalid("request"),
            _ => Self::Unavailable,
        }
    }
}

pub(super) type Answer<T = Response> = Result<T, Refusal>;

/// IDs have 32 digits without hyphens.
pub(super) fn id(id: Uuid) -> String {
    id.simple().to_string()
}

/// Times have seven decimal places.
pub(super) fn time(at: crate::Timestamp) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.6f0Z").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_ids_have_the_expected_form() {
        let at = chrono::DateTime::from_timestamp(1_600_000_000, 123_456_789).unwrap();
        assert_eq!(time(at), "2020-09-13T12:26:40.1234560Z");
        assert_eq!(id(Uuid::from_u128(1)), "00000000000000000000000000000001");
    }

    #[test]
    fn a_refused_sign_in_has_no_text() {
        let answer = Refusal::SignedOut.into_response();
        assert_eq!(answer.status(), 401);
        assert!(!answer.headers().contains_key("content-type"));
        assert_eq!(Refusal::Unsupported.into_response().status(), 501);
    }
}
