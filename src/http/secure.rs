//! Secure connections: whether somebody outside has to use HTTPS. The rule
//! protects the passwords and sign-ins of people who are not at home. At home
//! plain HTTP stays, because most homes have no name with a certificate.
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{
    ApiError, door,
    network::{self, networks},
    server,
};

/// The server setting.
pub(super) const SETTING: &str = "secure_connections";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Secure {
    /// HTTP works from everywhere.
    #[default]
    Off,
    /// A browser outside moves to the `https` address of the same name, when an
    /// administrator added one. Everything else works as before.
    Preferred,
    /// Nobody outside gets an answer over HTTP.
    Required,
}

impl Secure {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Preferred => "preferred",
            Self::Required => "required",
        }
    }

    fn named(name: &str) -> Self {
        match name {
            "preferred" => Self::Preferred,
            "required" => Self::Required,
            _ => Self::Off,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Rule {
    secure: Secure,
    /// The `https` addresses that an administrator added.
    addresses: Vec<String>,
}

static RULE: LazyLock<RwLock<Arc<Rule>>> = LazyLock::new(RwLock::default);

/// Read the rule. The home networks are read at the same time.
pub(super) async fn load(pool: &PgPool) -> sqlx::Result<()> {
    let secure = stored(pool).await?;
    let addresses = if secure == Secure::Off {
        Vec::new()
    } else {
        let all = server::own(&mut *pool.acquire().await?).await?;
        let all = all.into_iter().map(|address| address.url);
        all.filter(|url| url.starts_with("https://")).collect()
    };
    let rule = Rule { secure, addresses };
    let mut now = RULE.write().unwrap_or_else(PoisonError::into_inner);
    if **now != rule {
        *now = Arc::new(rule);
    }
    Ok(())
}

pub(super) async fn stored(pool: &PgPool) -> sqlx::Result<Secure> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
            .bind(SETTING)
            .fetch_optional(pool)
            .await?;
    Ok(value.map_or(Secure::Off, |name| Secure::named(&name)))
}

/// HTTPS works in some way: with a certificate here, or through a proxy.
pub(super) fn possible() -> bool {
    let networks = networks();
    door::has_tls() || !networks.proxies.is_empty() || !networks.edges.is_empty()
}

/// Whether a request may come over HTTP.
pub(super) fn safe(parts: &Parts) -> bool {
    let client = network::client(parts);
    client.home || client.https || (client.ignored && proxy_at_home(parts))
}

/// A proxy at home that nobody named, such as the one of Tailscale, says that
/// it speaks HTTPS to the person. This rule only protects the one who asks, so
/// a wrong word about it harms nobody else.
fn proxy_at_home(parts: &Parts) -> bool {
    let near = parts
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|peer| networks().at_home(peer.0.ip().to_canonical()));
    near && last(&parts.headers, "x-forwarded-proto")
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
}

fn last<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let line = headers.get_all(name).iter().next_back()?.to_str().ok()?;
    line.rsplit(',').next().map(str::trim)
}

/// These hold no secret, and the checks of an address need them over HTTP.
fn open(path: &str) -> bool {
    path.starts_with("/health/") || matches!(path, "/v1/server/reach" | "/v1/server/proof")
}

/// The same page at the `https` address with the name that the browser used.
fn secure_page(addresses: &[String], parts: &Parts) -> Option<String> {
    let page = matches!(parts.method, Method::GET | Method::HEAD)
        && parts
            .headers
            .get(header::ACCEPT)
            .and_then(|kinds| kinds.to_str().ok())
            .is_some_and(|kinds| kinds.contains("text/html"));
    let asked = parts.headers.get(header::HOST)?.to_str().ok()?;
    let asked = reqwest::Url::parse(&format!("http://{asked}")).ok()?;
    let to = addresses
        .iter()
        .find(|address| reqwest::Url::parse(address).is_ok_and(|url| url.host() == asked.host()))?;
    let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    page.then(|| format!("{to}{path}"))
}

const HSTS: HeaderValue = HeaderValue::from_static("max-age=31536000");

fn should_send_hsts(secure: Secure, parts: &Parts) -> bool {
    secure == Secure::Required && network::client(parts).https
}

/// Keep the rule for every request.
pub(super) async fn guard(request: Request, next: Next) -> Response {
    let rule = RULE.read().unwrap_or_else(PoisonError::into_inner).clone();
    if rule.secure == Secure::Off || open(request.uri().path()) {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let hsts = should_send_hsts(rule.secure, &parts);
    if safe(&parts) {
        let mut response = next.run(Request::from_parts(parts, body)).await;
        if hsts {
            response
                .headers_mut()
                .insert(header::STRICT_TRANSPORT_SECURITY, HSTS);
        }
        return response;
    }
    if let Some(page) = secure_page(&rule.addresses, &parts) {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [
                (header::LOCATION, page),
                (header::CACHE_CONTROL, "no-store".into()),
            ],
            Body::empty(),
        )
            .into_response();
    }
    if rule.secure == Secure::Preferred {
        return next.run(Request::from_parts(parts, body)).await;
    }
    ApiError::new(StatusCode::FORBIDDEN, "https_required").into_response()
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::extract::ConnectInfo;

    use super::*;

    fn asked(peer: &str, headers: &[(&str, &str)]) -> Parts {
        let mut request = Request::builder().uri("/movies?genre=Drama");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut parts = request.body(Body::empty()).unwrap().into_parts().0;
        let peer: SocketAddr = peer.parse().unwrap();
        parts.extensions.insert(ConnectInfo(peer));
        parts
    }

    #[test]
    fn home_keeps_http_and_outside_needs_https() {
        // At home, through Tailscale, and over TLS from outside.
        assert!(safe(&asked("192.168.1.20:5000", &[])));
        assert!(safe(&asked("100.90.1.2:5000", &[])));
        assert!(!safe(&asked("8.8.8.8:5000", &[])));
        let mut tls = asked("8.8.8.8:5000", &[]);
        tls.extensions.insert(door::Tls);
        assert!(safe(&tls));
        // A proxy at home that nobody named.
        let through = |scheme| {
            safe(&asked(
                "127.0.0.1:5000",
                &[
                    ("x-forwarded-for", "8.8.8.8"),
                    ("x-forwarded-proto", scheme),
                ],
            ))
        };
        assert!(through("https"));
        assert!(!through("http"));
        // The same words from a stranger do not count.
        assert!(!safe(&asked(
            "8.8.8.8:5000",
            &[("x-forwarded-proto", "https")]
        )));
    }

    #[test]
    fn hsts_is_sent_only_when_required_and_over_https() {
        let plain = asked("8.8.8.8:5000", &[]);
        let mut tls = asked("8.8.8.8:5000", &[]);
        tls.extensions.insert(door::Tls);
        assert!(!should_send_hsts(Secure::Off, &tls));
        assert!(!should_send_hsts(Secure::Preferred, &tls));
        assert!(!should_send_hsts(Secure::Required, &plain));
        assert!(should_send_hsts(Secure::Required, &tls));
    }

    #[test]
    fn a_page_moves_only_to_an_address_of_the_same_name() {
        let addresses = ["https://heya.example.com:8443".to_owned()];
        let page = |host, accept| {
            secure_page(
                &addresses,
                &asked("8.8.8.8:5000", &[("host", host), ("accept", accept)]),
            )
        };
        assert_eq!(
            page("Heya.example.com:3070", "text/html,*/*").as_deref(),
            Some("https://heya.example.com:8443/movies?genre=Drama")
        );
        assert_eq!(page("other.example.com", "text/html"), None);
        assert_eq!(page("heya.example.com", "application/json"), None);
    }

    #[test]
    fn checks_of_an_address_stay_open() {
        assert!(open("/health/ready") && open("/v1/server/proof") && open("/v1/server/reach"));
        assert!(!open("/v1/sessions") && !open("/v1/server/addresses"));
    }
}
