use axum::{
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use sqlx::PgPool;

use super::{ApiError, Link, account, lookup_key, owner, party};

pub(super) async fn get(
    State(pool): State<PgPool>,
    Path(Link { secret }): Path<Link>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let checked = async {
        let key = lookup_key(&secret)?;
        let mut tx = super::profile::snapshot(&pool).await?;
        let host = owner(&mut tx, &key).await?;
        party(&mut tx, host, &key).await?;
        Ok::<_, ApiError>(())
    }
    .await;
    match checked {
        Ok(()) => Ok(render(&headers, true)),
        Err(error) if error.status() == StatusCode::NOT_FOUND => Ok(render(&headers, false)),
        Err(error) => Err(error),
    }
}

fn language(headers: &HeaderMap) -> &'static str {
    headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .into_iter()
        .flat_map(|value| value.split(','))
        .filter_map(|value| {
            let (tag, quality) = value.split_once(';').unwrap_or((value, "q=1"));
            let quality = quality.trim().strip_prefix("q=")?.parse::<f32>().ok()?;
            if !(0.0 < quality && quality <= 1.0) {
                return None;
            }
            let primary = tag.trim().split('-').next()?;
            let lang = if primary.eq_ignore_ascii_case("da") {
                "da"
            } else if primary.eq_ignore_ascii_case("en") || primary == "*" {
                "en"
            } else {
                return None;
            };
            Some((lang, quality))
        })
        .fold(
            ("en", 0.0),
            |best, next| if next.1 > best.1 { next } else { best },
        )
        .0
}

pub(super) fn busy(headers: &HeaderMap) -> &'static str {
    if language(headers) == "da" {
        "Vent lidt, og prøv igen."
    } else {
        "Wait a moment and try again."
    }
}

pub(super) fn render(headers: &HeaderMap, open: bool) -> Response {
    let lang = language(headers);
    let (title, ended, message) = if lang == "da" {
        (
            "Heya-fest",
            "Festen er slut",
            "Værten kan dele et nyt link til den næste fest.",
        )
    } else {
        (
            "Heya party",
            "The party is over",
            "The host can share a new link for the next party.",
        )
    };
    let nonce = account::token();
    let html = include_str!("page.html")
        .replace("__SCRIPT__", include_str!("script.html"))
        .replace("__NONCE__", &nonce)
        .replace("__LANG__", lang)
        .replace("__TITLE__", title)
        .replace("__ENDED__", ended)
        .replace("__MESSAGE__", message)
        .replace("__SHELL_HIDDEN__", if open { "" } else { "hidden" })
        .replace("__CLOSED_HIDDEN__", if open { "hidden" } else { "" });
    let policy = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; img-src 'self'; media-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    let status = if open {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    (
        status,
        [
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_str(&policy).expect("guest page policy"),
            ),
            (header::VARY, HeaderValue::from_static("Accept-Language")),
        ],
        Html(html),
    )
        .into_response()
}
