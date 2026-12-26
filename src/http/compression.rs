//! Text travels small. Films, songs, pictures and streams stay as they are.
use axum::{
    body::HttpBody,
    http::{HeaderMap, StatusCode, header},
};
use tower_http::{
    CompressionLevel,
    compression::{CompressionLayer, predicate::Predicate},
};

/// A smaller answer gains little.
const SMALL: u64 = 1024;
/// Higher levels take more time than the smaller answer saves at home.
const LEVEL: CompressionLevel = CompressionLevel::Precise(3);

/// Zstandard, Brotli or gzip, whichever the client names.
pub(super) fn layer() -> CompressionLayer<Text> {
    CompressionLayer::new().quality(LEVEL).compress_when(Text)
}

/// Whole answers of text. An answer that grows while it is sent has no length
/// yet, and one in ranges has to keep its bytes.
#[derive(Clone, Copy)]
pub(super) struct Text;

impl Predicate for Text {
    fn should_compress<B: HttpBody>(&self, response: &axum::http::Response<B>) -> bool {
        text(
            response.status(),
            response.headers(),
            response.body().size_hint().exact(),
        )
    }
}

fn text(status: StatusCode, headers: &HeaderMap, length: Option<u64>) -> bool {
    let kind = headers
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .and_then(|kind| kind.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let written = match kind.as_str() {
        "text/event-stream" => false,
        "application/json"
        | "application/problem+json"
        | "application/xml"
        | "application/javascript"
        | "image/svg+xml" => true,
        other => other.starts_with("text/"),
    };
    written
        && status != StatusCode::PARTIAL_CONTENT
        && length.is_some_and(|length| length >= SMALL)
        && ![
            header::CONTENT_ENCODING,
            header::CONTENT_RANGE,
            header::ACCEPT_RANGES,
        ]
        .iter()
        .any(|name| headers.contains_key(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{HeaderName, Request, Response},
        routing::get,
    };
    use tower::ServiceExt;

    /// The answer to a client that offers `offered`, and its length.
    async fn ask(
        offered: Option<&str>,
        kind: &'static str,
        more: Option<(HeaderName, &'static str)>,
        body: fn() -> Body,
    ) -> (HeaderMap, usize) {
        let app = Router::new()
            .route(
                "/",
                get(move || async move {
                    let mut answer = Response::new(body());
                    let headers = answer.headers_mut();
                    headers.insert(header::CONTENT_TYPE, kind.parse().unwrap());
                    if let Some((name, value)) = more {
                        headers.insert(name, value.parse().unwrap());
                    }
                    answer
                }),
            )
            .layer(layer());
        let mut request = Request::get("/");
        if let Some(offered) = offered {
            request = request.header(header::ACCEPT_ENCODING, offered);
        }
        let answer = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let headers = answer.headers().clone();
        let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        (headers, bytes.len())
    }

    fn list() -> Body {
        Body::from("song ".repeat(10_000))
    }
    fn short() -> Body {
        Body::from("song")
    }
    fn stream() -> Body {
        let parts = (0..100).map(|_| Ok::<_, std::io::Error>("song ".repeat(100)));
        Body::from_stream(futures_util::stream::iter(parts))
    }

    #[tokio::test]
    async fn a_list_travels_in_what_the_client_offers() {
        for (offered, sent) in [
            ("gzip", "gzip"),
            ("gzip, br", "br"),
            ("zstd", "zstd"),
            ("br;q=0, GZIP;q=0.8", "gzip"),
        ] {
            let (headers, length) = ask(Some(offered), "application/json", None, list).await;
            assert_eq!(headers[header::CONTENT_ENCODING], sent, "{offered}");
            assert!(length < 5_000, "{offered}: {length}");
            assert_eq!(headers[header::VARY], "accept-encoding");
        }
        for offered in [None, Some("identity"), Some("lz4"), Some("gzip;q=0")] {
            let (headers, length) = ask(offered, "application/json", None, list).await;
            assert!(
                !headers.contains_key(header::CONTENT_ENCODING),
                "{offered:?}"
            );
            assert_eq!(length, 50_000);
        }
    }

    #[tokio::test]
    async fn films_streams_and_pictures_stay_as_they_are() {
        let range = Some((header::CONTENT_RANGE, "bytes 0-49999/100000"));
        let file = Some((header::ACCEPT_RANGES, "bytes"));
        let packed = Some((header::CONTENT_ENCODING, "br"));
        type Case = (
            &'static str,
            Option<(HeaderName, &'static str)>,
            fn() -> Body,
        );
        let cases: [Case; 11] = [
            ("video/mp4", None, list),
            ("video/mp2t", None, list),
            ("audio/mp4", None, list),
            ("application/vnd.apple.mpegurl", None, list),
            ("image/webp", None, list),
            ("text/event-stream", None, list),
            ("application/json", None, short),
            ("application/json", None, stream),
            ("text/plain", range, list),
            ("text/plain", file, list),
            ("text/javascript", packed, list),
        ];
        for (kind, more, body) in cases {
            let own = more
                .clone()
                .is_some_and(|(name, _)| name == header::CONTENT_ENCODING);
            let plain = to_bytes(body(), usize::MAX).await.unwrap().len();
            let (headers, length) = ask(Some("zstd, br, gzip"), kind, more, body).await;
            assert_eq!(
                headers.contains_key(header::CONTENT_ENCODING),
                own,
                "{kind}"
            );
            assert_eq!(length, plain, "{kind}");
        }
    }
}
