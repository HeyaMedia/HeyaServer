//! Which networks are home, and which proxies are believed about a client.
use sha2::{Digest, Sha256};

use super::*;
use crate::{
    addresses::Range,
    http::network::{self, Asked},
};

const MOST: usize = 64;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/network",
        get_with(read, |op| {
            admin(op, "adminNetwork")
                .summary("Show which networks are home and which proxies are trusted")
                .response::<200, Json<Network>>()
        })
        .put_with(change, |op| {
            admin(op, "adminSetNetwork")
                .summary("Set the home networks and the trusted proxies")
                .description("Send both lists whole. An entry is an address or a network, such as `192.168.1.0/24`. With `invalid_network`, `value` holds the entry that is wrong. `changed_meanwhile` means that `revision` is not the latest one. The change counts at once.")
                .response::<200, Json<Network>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct Network {
    /// The networks that an administrator named. Empty means `home_usual`.
    home: Vec<String>,
    /// What counts as home while `home` is empty.
    home_usual: Vec<String>,
    /// Proxies whose `X-Forwarded-For`, `-Proto` and `-Host` count. Empty means
    /// that these headers never count.
    proxies: Vec<String>,
    /// Send it back with a change.
    revision: u64,
    you: You,
    /// The last sender of forwarding headers that is no trusted proxy, since
    /// this process started. Such requests do not count as home.
    ignored_proxy: Option<IgnoredProxy>,
}

/// How the server sees this very request.
#[derive(Serialize, JsonSchema)]
struct You {
    address: Option<String>,
    home: bool,
    /// The trusted proxy that the request came through.
    proxy: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct IgnoredProxy {
    address: String,
    at: crate::Timestamp,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetNetwork {
    /// At most 64.
    home: Vec<String>,
    /// At most 64.
    proxies: Vec<String>,
    revision: u64,
}

fn texts(ranges: &[Range]) -> Vec<String> {
    ranges.iter().map(ToString::to_string).collect()
}

/// A number that JavaScript holds exactly, and that changes with the lists.
pub(super) fn revision(rows: &[(String, String)]) -> u64 {
    let mut hash = Sha256::new();
    for (kind, range) in rows {
        hash.update(format!("{kind} {range}\n"));
    }
    hash.finalize()[..6]
        .iter()
        .fold(0, |all, byte| all << 8 | u64::from(*byte))
}

async fn rows(conn: &mut PgConnection) -> Result<Vec<(String, String)>> {
    let rows = sqlx::query_as("SELECT kind,range::text FROM network_ranges ORDER BY kind,range");
    Ok(rows.fetch_all(conn).await?)
}

async fn read(_: Admin, State(pool): State<PgPool>, Asked(you): Asked) -> Result<Json<Network>> {
    let rows = rows(&mut *pool.acquire().await?).await?;
    let named = |kind: &str| {
        let of_kind = rows.iter().filter(|row| row.0 == kind);
        of_kind.map(|row| row.1.clone()).collect()
    };
    Ok(Json(Network {
        home: named("home"),
        home_usual: texts(&network::networks().usual),
        proxies: named("proxy"),
        revision: revision(&rows),
        you: You {
            address: you.address.map(|ip| ip.to_string()),
            home: you.home,
            proxy: you.proxy.map(|ip| ip.to_string()),
        },
        ignored_proxy: network::ignored().map(|(address, at)| IgnoredProxy {
            address: address.to_string(),
            at,
        }),
    }))
}

fn parsed(list: Vec<String>) -> Result<Vec<String>> {
    if list.len() > MOST {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "too_many"));
    }
    let mut ranges = Vec::new();
    for entry in list {
        match entry.parse::<Range>() {
            Ok(range) if !range.too_wide() => ranges.push(range),
            _ => {
                let entry = entry.chars().take(100).collect();
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_network").about(entry));
            }
        }
    }
    Ok(texts(&ranges))
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    parts: Head,
    Json(input): Json<SetNetwork>,
) -> Result<Json<Network>> {
    let lists = [
        ("home", parsed(input.home)?),
        ("proxy", parsed(input.proxies)?),
    ];
    let mut tx = pool.begin().await?;
    // Two administrators must not write over each other.
    sqlx::query("LOCK TABLE network_ranges IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    if revision(&rows(&mut tx).await?) != input.revision {
        return Err(conflict("changed_meanwhile"));
    }
    for (kind, ranges) in &lists {
        sqlx::query("DELETE FROM network_ranges WHERE kind=$1 AND range<>ALL($2::text[]::cidr[])")
            .bind(kind)
            .bind(ranges)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO network_ranges(kind,range) SELECT $1,r::cidr FROM unnest($2::text[]) r
             ON CONFLICT DO NOTHING",
        )
        .bind(kind)
        .bind(ranges)
        .execute(&mut *tx)
        .await?;
    }
    audit(&mut tx, &actor, "network.configured", "network").await?;
    tx.commit().await?;
    network::load(&pool).await?;
    // Judged again, by the new lists.
    let you = Asked(network::client(&parts.0));
    read(actor, State(pool), you).await
}

/// The head of the request, which is judged after the change.
struct Head(Parts);
impl OperationInput for Head {}
impl<S: Sync> FromRequestParts<S> for Head {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        Ok(Self(parts.clone()))
    }
}
