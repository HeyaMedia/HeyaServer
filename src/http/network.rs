//! Who sends a request, by the networks that an administrator named.
use std::{
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    sync::{Arc, LazyLock, Mutex, PoisonError, RwLock},
    time::Duration,
};

use aide::OperationInput;
use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{HeaderMap, request::Parts},
};
use sqlx::PgPool;

use crate::addresses::{Client, Forwarded, Networks, Range};

static NETWORKS: LazyLock<RwLock<Arc<Networks>>> = LazyLock::new(RwLock::default);
/// The last address that sent forwarding headers without being trusted.
static IGNORED: Mutex<Option<(IpAddr, crate::Timestamp)>> = Mutex::new(None);

pub(super) fn networks() -> Arc<Networks> {
    NETWORKS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(super) fn ignored() -> Option<(IpAddr, crate::Timestamp)> {
    *IGNORED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Read the networks before the first request, and then follow changes that
/// another process makes.
pub(crate) async fn follow(pool: &PgPool) -> sqlx::Result<()> {
    load(pool).await?;
    let pool = pool.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if let Err(error) = load(&pool).await {
                tracing::warn!(%error, "could not read the home networks");
            }
        }
    });
    Ok(())
}

pub(super) async fn load(pool: &PgPool) -> sqlx::Result<()> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind,range::text FROM network_ranges
         UNION SELECT 'edge',unnest(proxy_ranges)::text FROM server_cloudflare WHERE proxied
         ORDER BY 2",
    )
    .fetch_all(pool)
    .await?;
    let named = |kind| {
        rows.iter()
            .filter(|row| row.0 == kind)
            .filter_map(|row| row.1.parse().ok())
            .collect()
    };
    let networks = Networks::new(named("home"), named("proxy"), &own()).with_edges(named("edge"));
    {
        let mut now = NETWORKS.write().unwrap_or_else(PoisonError::into_inner);
        if **now != networks {
            *now = Arc::new(networks);
        }
    }
    super::secure::load(pool).await
}

/// The networks of this computer.
fn own() -> Vec<Range> {
    let Ok(cards) = sysinfo::Networks::new_with_refreshed_list() else {
        return Vec::new();
    };
    cards
        .values()
        .flat_map(|card| card.ip_networks())
        .filter_map(|net| Range::new(net.addr, net.prefix))
        .collect()
}

/// All lines of a header as one list.
fn joined(headers: &HeaderMap, name: &str) -> Option<String> {
    let lines: Vec<_> = headers
        .get_all(name)
        .iter()
        // What is not text is no address, and must not vanish from the list.
        .map(|line| line.to_str().unwrap_or("?"))
        .collect();
    (!lines.is_empty()).then(|| lines.join(","))
}

/// Who sends this request.
pub(super) fn client(parts: &Parts) -> Client {
    let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
    let peer = peer.map(|info| info.0.ip().to_canonical());
    let [addresses, scheme, host, visitor] = [
        "x-forwarded-for",
        "x-forwarded-proto",
        "x-forwarded-host",
        "cf-connecting-ip",
    ]
    .map(|name| joined(&parts.headers, name));
    let mut client = networks().client(
        peer,
        Forwarded {
            addresses: addresses.as_deref(),
            scheme: scheme.as_deref(),
            host: host.as_deref(),
            visitor: visitor.as_deref(),
            other: ["forwarded", "x-real-ip", "cf-connecting-ip"]
                .iter()
                .any(|name| parts.headers.contains_key(*name)),
        },
    );
    // What a trusted proxy says about the client's connection goes before.
    if client.proxy.is_none() {
        client.https = parts.extensions.get::<super::door::Tls>().is_some();
    }
    if client.ignored
        && let Some(peer) = peer
    {
        *IGNORED.lock().unwrap_or_else(PoisonError::into_inner) = Some((peer, chrono::Utc::now()));
    }
    client
}

/// Let the rights of the account know whether the request comes from outside.
pub(super) async fn place(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let (parts, body) = request.into_parts();
    let outside = !client(&parts).home;
    let request = axum::extract::Request::from_parts(parts, body);
    crate::rights::asked_from(outside, next.run(request)).await
}

/// The sender of a request, for a handler.
pub(super) struct Asked(pub(super) Client);
impl OperationInput for Asked {}
impl<S: Sync> FromRequestParts<S> for Asked {
    type Rejection = Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self(client(parts)))
    }
}
