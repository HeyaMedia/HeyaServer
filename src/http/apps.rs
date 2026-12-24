//! What the APIs for apps of other servers share: turning them on and off, and
//! answers that travel small.

pub(super) mod music;
pub(super) mod playlists;

use axum::{
    body::{Body, HttpBody, to_bytes},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use flate2::{Compression, write::GzEncoder};
use sqlx::{PgConnection, PgExecutor};
use std::io::Write;

/// A smaller answer gains little.
const SMALL: u64 = 4 * 1024;

/// One of these APIs.
pub(super) struct Switch {
    /// The server setting. Only `true` answers the apps, so a setting that is
    /// missing or damaged counts as off.
    pub(super) setting: &'static str,
    /// What its sign-ins have in `account_sessions.app`.
    pub(super) app: &'static str,
    /// Nobody can turn the API on while this has entries.
    pub(super) missing: &'static [&'static str],
}

impl Switch {
    /// Asked with each request, so that turning the setting off closes the
    /// routes at once.
    pub(super) async fn enabled<'e>(&self, db: impl PgExecutor<'e>) -> sqlx::Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM config WHERE account_id IS NULL AND key=$1 AND value='true')",
        )
        .bind(self.setting)
        .fetch_one(db)
        .await
    }

    /// Store the setting. The caller checks `missing`, audits and commits.
    /// Turning it off also stops what the apps are playing. Their sign-ins stay,
    /// so nobody has to type a password when it is turned on again.
    pub(super) async fn set(&self, conn: &mut PgConnection, on: bool) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
             ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
        )
        .bind(self.setting)
        .bind(on.to_string())
        .execute(&mut *conn)
        .await?;
        if !on {
            sqlx::query(
                "DELETE FROM playback_sessions p USING account_sessions s
                 WHERE s.id=p.account_session_id AND s.app=$1",
            )
            .bind(self.app)
            .execute(conn)
            .await?;
        }
        Ok(())
    }
}

/// Whether an app said that it reads gzip.
pub(super) fn reads_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|way| {
            let mut parts = way.split(';').map(str::trim);
            parts
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("gzip"))
                && !parts.any(|part| {
                    part.strip_prefix("q=")
                        .is_some_and(|weight| weight.trim().parse::<f32>() == Ok(0.0))
                })
        })
}

/// A long list as gzip. An app that copies a large library reads hundreds of
/// megabytes of lists, and those shrink to about a sixth. Files, pictures and
/// streams stay as they are.
pub(super) async fn compress(gzip: bool, mut response: Response) -> Response {
    let headers = response.headers();
    let list = headers
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .is_some_and(|kind| {
            kind.starts_with("application/json") || kind.starts_with("application/xml")
        });
    let whole = response.body().size_hint().exact();
    if !list || headers.contains_key(header::CONTENT_ENCODING) || whole.is_none_or(|n| n < SMALL) {
        return response;
    }
    response
        .headers_mut()
        .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if !gzip {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(plain) = to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let text = plain.clone();
    let small = tokio::task::spawn_blocking(move || {
        let mut out = GzEncoder::new(Vec::with_capacity(text.len() / 6), Compression::fast());
        out.write_all(&text)?;
        out.finish()
    })
    .await;
    let Ok(Ok(small)) = small else {
        return Response::from_parts(parts, Body::from(plain));
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    Response::from_parts(parts, Body::from(small))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn answer(kind: &'static str, length: usize) -> Response {
        let mut response = Response::new(Body::from("song ".repeat(length / 5)));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
        response
    }

    #[test]
    fn an_app_must_ask_for_gzip() {
        let reads = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            reads_gzip(&headers)
        };
        assert!(reads("gzip"));
        assert!(reads("br;q=1.0, GZIP;q=0.8, *;q=0.1"));
        assert!(!reads("gzip;q=0, br"));
        assert!(!reads("gzip; q=0.000"));
        assert!(!reads("identity"));
        assert!(!reads_gzip(&HeaderMap::new()));
    }

    #[tokio::test]
    async fn long_lists_travel_as_gzip_and_nothing_else_does() {
        let small = compress(true, answer("application/json; charset=utf-8", 50_000)).await;
        assert_eq!(small.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(small.headers()[header::VARY], "Accept-Encoding");
        let bytes = to_bytes(small.into_body(), usize::MAX).await.unwrap();
        assert!(bytes.len() < 5_000);
        let mut text = String::new();
        flate2::read::GzDecoder::new(&bytes[..])
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "song ".repeat(10_000));

        for (gzip, kind, length) in [
            (false, "application/json", 50_000),
            (true, "application/json", 100),
            (true, "audio/mp4", 50_000),
            (true, "image/jpeg", 50_000),
        ] {
            let same = compress(gzip, answer(kind, length)).await;
            assert!(!same.headers().contains_key(header::CONTENT_ENCODING));
            let bytes = to_bytes(same.into_body(), usize::MAX).await.unwrap();
            assert_eq!(bytes.len(), length);
        }
    }
}
