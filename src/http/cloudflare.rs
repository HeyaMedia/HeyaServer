//! Points the own domain at this server, with a token for one zone at
//! Cloudflare. The server changes only the records that it made itself.
use std::{
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::reach;
use crate::smb::secret::{self, Password};

const API: &str = "https://api.cloudflare.com/client/v4";
const SCOPE: &[u8] = b"cloudflare token";
const WHAT: &str = "the token for Cloudflare";
const TURN: &str = "3 minutes";
const AGAIN: i64 = 5;
/// Until every name server of Cloudflare knows a new record.
const SPREAD: Duration = Duration::from_secs(20);

pub(super) type Done<T> = Result<T, Trouble>;

/// Shows a person in the list of Cloudflare where a record comes from, and tells
/// the records of this server from those of another Heya.
fn comment() -> Done<String> {
    let id = secret::mac("heya.cloudflare.comment", &[]).map_err(|error| {
        tracing::error!(%error, "could not read the server key");
        Trouble("failed", String::new())
    })?;
    Ok(format!("made by Heya ({})", hex::encode(&id[..4])))
}

/// A code for the client, and the words of Cloudflare.
#[derive(Debug)]
pub(super) struct Trouble(pub(super) &'static str, pub(super) String);

impl From<reqwest::Error> for Trouble {
    fn from(error: reqwest::Error) -> Self {
        Self("cloudflare_unreachable", error.without_url().to_string())
    }
}

impl From<sqlx::Error> for Trouble {
    fn from(error: sqlx::Error) -> Self {
        tracing::warn!(%error, "could not store what Cloudflare needs");
        Self("failed", String::new())
    }
}

pub(super) struct Api {
    client: reqwest::Client,
    root: String,
    token: Password,
}

#[derive(Deserialize)]
struct Answer<T> {
    success: bool,
    #[serde(default)]
    errors: Vec<Fault>,
    result: Option<T>,
}

#[derive(Deserialize)]
struct Fault {
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
pub(super) struct Zone {
    pub(super) id: String,
    pub(super) name: String,
}

impl Zone {
    pub(super) fn holds(&self, name: &str) -> bool {
        within(name, &self.name)
    }
}

pub(super) fn within(name: &str, zone: &str) -> bool {
    name.strip_suffix(zone)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

#[derive(Deserialize)]
struct Record {
    id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    content: String,
    #[serde(default)]
    proxied: bool,
    comment: Option<String>,
}

impl Record {
    /// Two records of these kinds cannot say different things about one name.
    fn leads_somewhere(&self) -> bool {
        matches!(self.kind.as_str(), "A" | "AAAA" | "CNAME")
    }
}

impl Api {
    pub(super) fn new(token: Password) -> Done<Self> {
        let client = crate::outbound::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()?;
        let root = std::env::var("HEYA_TEST_CLOUDFLARE_URL").unwrap_or_else(|_| API.into());
        Ok(Self {
            client,
            root,
            token,
        })
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Done<T> {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.root))
            .bearer_auth(self.token.expose());
        if !query.is_empty() {
            let mut url = reqwest::Url::parse(&format!("{}{path}", self.root))
                .map_err(|_| Trouble("failed", String::new()))?;
            url.query_pairs_mut().extend_pairs(query);
            request = self.client.get(url).bearer_auth(self.token.expose());
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let answer = request.send().await?;
        let status = answer.status();
        let answer: Option<Answer<T>> = answer.json().await.ok();
        let words = |errors: Vec<Fault>| {
            let words: Vec<_> = errors.into_iter().map(|fault| fault.message).collect();
            words.join("; ")
        };
        match answer {
            Some(answer) if answer.success && status.is_success() => answer
                .result
                .ok_or_else(|| Trouble("cloudflare_failed", String::new())),
            answer => {
                let detail = answer.map_or_else(|| status.to_string(), |a| words(a.errors));
                Err(Trouble(
                    match status {
                        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => "token_refused",
                        StatusCode::NOT_FOUND => "not_there",
                        // An answer to a token that has not even the right form.
                        StatusCode::BAD_REQUEST if path == "/zones" => "token_refused",
                        _ => "cloudflare_failed",
                    },
                    detail,
                ))
            }
        }
    }

    /// The one zone that the token opens.
    pub(super) async fn zone(&self) -> Done<Zone> {
        let mut zones: Vec<Zone> = self
            .call(Method::GET, "/zones", &[("per_page", "5")], None)
            .await?;
        if zones.len() > 1 {
            return Err(Trouble("token_too_wide", String::new()));
        }
        zones
            .pop()
            .ok_or_else(|| Trouble("zone_not_found", String::new()))
    }

    async fn records(&self, zone: &str, name: &str) -> Done<Vec<Record>> {
        let path = format!("/zones/{zone}/dns_records");
        let query = [("name.exact", name), ("per_page", "100")];
        let mut found: Vec<Record> = self.call(Method::GET, &path, &query, None).await?;
        // Records can be deleted because of this list, so do not rely on the filter.
        found.retain(|record| record.name.eq_ignore_ascii_case(name));
        Ok(found)
    }

    async fn create(&self, zone: &str, record: &Value) -> Done<Record> {
        let path = format!("/zones/{zone}/dns_records");
        self.call(Method::POST, &path, &[], Some(record)).await
    }

    async fn change(&self, zone: &str, id: &str, record: &Value) -> Done<Record> {
        let path = format!("/zones/{zone}/dns_records/{id}");
        self.call(Method::PATCH, &path, &[], Some(record)).await
    }

    /// Also fine when somebody deleted it before.
    async fn delete(&self, zone: &str, id: &str) -> Done<()> {
        let path = format!("/zones/{zone}/dns_records/{id}");
        match self.call::<Value>(Method::DELETE, &path, &[], None).await {
            Ok(_) | Err(Trouble("not_there", _)) => Ok(()),
            Err(trouble) => Err(trouble),
        }
    }

    /// What is at this name and not made by this server, as a person reads it.
    pub(super) async fn taken(&self, pool: &PgPool, zone: &str, name: &str) -> Done<Vec<String>> {
        let own = own_record(pool, name, "A").await?;
        let comment = comment()?;
        let found = self.records(zone, name).await?;
        let others = found
            .iter()
            .filter(|r| r.leads_somewhere() && Some(&r.id) != own.as_ref());
        Ok(others
            .filter(|r| r.comment.as_ref() != Some(&comment))
            .map(|r| format!("{} {}", r.kind, r.content))
            .collect())
    }

    /// The networks from which Cloudflare's proxies ask.
    async fn networks(&self) -> Done<Vec<String>> {
        #[derive(Deserialize)]
        struct Ranges {
            ipv4_cidrs: Vec<String>,
            ipv6_cidrs: Vec<String>,
        }
        let ranges: Ranges = self.call(Method::GET, "/ips", &[], None).await?;
        Ok([ranges.ipv4_cidrs, ranges.ipv6_cidrs].concat())
    }
}

async fn own_record(pool: &PgPool, name: &str, kind: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT record_id FROM server_dns_records WHERE name=$1 AND kind=$2")
        .bind(name)
        .bind(kind)
        .fetch_optional(pool)
        .await
}

async fn remember(
    pool: &PgPool,
    name: &str,
    kind: &str,
    zone: &str,
    record: &Record,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO server_dns_records(name,kind,zone_id,record_id,content)
         VALUES($1,$2,$3,$4,$5)
         ON CONFLICT (name,kind) DO UPDATE SET zone_id=excluded.zone_id,
             record_id=excluded.record_id,content=excluded.content",
    )
    .bind(name)
    .bind(kind)
    .bind(zone)
    .bind(&record.id)
    .bind(&record.content)
    .execute(pool)
    .await?;
    Ok(())
}

/// How the domain stands at Cloudflare.
#[derive(Serialize, JsonSchema)]
pub(super) struct Cloudflare {
    zone: String,
    /// The public address that the domain leads to.
    address: Option<IpAddr>,
    /// The second name, which leads to the server inside the home.
    home_name: Option<String>,
    home_address: Option<IpAddr>,
    /// Requests go through Cloudflare, which hides the address.
    proxied: bool,
    /// The records that the server made.
    records: Vec<OwnRecord>,
    /// Why the records are not as they should be. With `name_taken`, `detail`
    /// holds the records of somebody else.
    problem: Option<String>,
    detail: Option<String>,
    next_at: DateTime<Utc>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct OwnRecord {
    name: String,
    content: String,
}

#[derive(sqlx::FromRow)]
struct Row {
    zone_id: String,
    zone_name: String,
    sealed_token: String,
    home_address: Option<String>,
    proxied: bool,
    take_over: bool,
    address: Option<String>,
    problem: Option<String>,
    detail: Option<String>,
    next_at: DateTime<Utc>,
    changed_at: DateTime<Utc>,
    domain: String,
}

const COLUMNS: &str = "c.zone_id,c.zone_name,c.sealed_token,host(c.home_address) home_address,
    c.proxied,c.take_over,host(c.address) address,c.problem,c.detail,c.next_at,c.changed_at,
    d.name domain";

impl Row {
    fn api(&self) -> Done<Api> {
        Api::new(open(&self.sealed_token)?)
    }
}

fn open(sealed: &str) -> Done<Password> {
    let lost = || Trouble("token_lost", String::new());
    let token = secret::open(SCOPE, sealed, WHAT).map_err(|error| {
        tracing::error!(%error, "could not open the token for Cloudflare");
        lost()
    })?;
    let token = std::str::from_utf8(&token).map_err(|_| lost())?;
    Ok(Password::new(token.to_owned()))
}

async fn row(pool: &PgPool) -> sqlx::Result<Option<Row>> {
    let text = format!("SELECT {COLUMNS} FROM server_cloudflare c CROSS JOIN server_domain d");
    sqlx::query_as(sqlx::AssertSqlSafe(text))
        .fetch_optional(pool)
        .await
}

pub(super) fn home_name(domain: &str) -> String {
    format!("home.{domain}")
}

pub(super) async fn read(pool: &PgPool) -> sqlx::Result<Option<Cloudflare>> {
    let Some(row) = row(pool).await? else {
        return Ok(None);
    };
    let records =
        sqlx::query_as("SELECT name,content FROM server_dns_records WHERE kind='A' ORDER BY name")
            .fetch_all(pool)
            .await?;
    let ip = |text: Option<String>| text.and_then(|text| text.parse().ok());
    let home_address = ip(row.home_address);
    Ok(Some(Cloudflare {
        zone: row.zone_name,
        address: ip(row.address),
        home_name: home_address.map(|_| home_name(&row.domain)),
        home_address,
        proxied: row.proxied,
        records,
        problem: row.problem,
        detail: row.detail,
        next_at: row.next_at,
    }))
}

/// The stored token, for a change that does not send it again.
pub(super) async fn token(pool: &PgPool) -> Done<Option<Password>> {
    row(pool)
        .await?
        .map(|row| open(&row.sealed_token))
        .transpose()
}

pub(super) fn seal(token: &Password) -> anyhow::Result<String> {
    secret::seal(SCOPE, token.expose().as_bytes(), WHAT)
}

/// Point the names at this server, when it is time.
pub(super) async fn turn(pool: &PgPool) -> sqlx::Result<()> {
    let due: Option<DateTime<Utc>> = sqlx::query_scalar(
        "UPDATE server_cloudflare SET busy_until=now()+$1::text::interval
         WHERE next_at<=now() AND (busy_until IS NULL OR busy_until<=now())
         RETURNING changed_at",
    )
    .bind(TURN)
    .fetch_optional(pool)
    .await?;
    if due.is_none() {
        return Ok(());
    }
    let Some(row) = row(pool).await? else {
        return Ok(());
    };
    let result = tokio::time::timeout(Duration::from_secs(150), point(pool, &row))
        .await
        .unwrap_or_else(|_| Err(Trouble("cloudflare_unreachable", String::new())));
    let (problem, detail) = match result {
        Ok(()) => (None, None),
        Err(Trouble(code, detail)) => {
            tracing::warn!(code, detail, "the domain does not follow this server");
            let detail: String = detail.chars().take(1000).collect();
            (Some(code), (!detail.is_empty()).then_some(detail))
        }
    };
    sqlx::query(
        "UPDATE server_cloudflare SET next_at=now()+make_interval(mins=>$2),busy_until=NULL,
             problem=$3,detail=$4
         WHERE changed_at=$1",
    )
    .bind(row.changed_at)
    .bind(i32::try_from(AGAIN).unwrap_or(5))
    .bind(problem)
    .bind(detail)
    .execute(pool)
    .await?;
    Ok(())
}

async fn point(pool: &PgPool, row: &Row) -> Done<()> {
    let api = row.api()?;
    if row.proxied {
        let ranges = api.networks().await?;
        sqlx::query(
            "UPDATE server_cloudflare SET proxy_ranges=$2::text[]::cidr[] WHERE changed_at=$1",
        )
        .bind(row.changed_at)
        .bind(ranges)
        .execute(pool)
        .await?;
    }
    let public = reach::public_address()
        .await
        .map_err(|error| Trouble("address_unknown", error.without_url().to_string()))?;
    let Some(IpAddr::V4(public)) = public else {
        return Err(Trouble("address_unknown", String::new()));
    };
    sqlx::query("UPDATE server_cloudflare SET address=$2::text::inet WHERE changed_at=$1")
        .bind(row.changed_at)
        .bind(public.to_string())
        .execute(pool)
        .await?;
    let mut wanted = vec![(row.domain.clone(), public, row.proxied)];
    let home: Option<Ipv4Addr> = row.home_address.as_ref().and_then(|ip| ip.parse().ok());
    if let Some(home) = home {
        wanted.push((home_name(&row.domain), home, false));
    }
    // The permission is for once, whatever comes of it.
    sqlx::query("UPDATE server_cloudflare SET take_over=false WHERE changed_at=$1")
        .bind(row.changed_at)
        .execute(pool)
        .await?;
    for (name, address, proxied) in &wanted {
        set(pool, &api, row, name, *address, *proxied).await?;
    }
    // Names from before a change of the domain.
    let names: Vec<&str> = wanted.iter().map(|(name, ..)| name.as_str()).collect();
    let old: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT name,zone_id,record_id FROM server_dns_records
         WHERE kind='A' AND name NOT IN (SELECT unnest($1::text[]))",
    )
    .bind(&names)
    .fetch_all(pool)
    .await?;
    for (name, zone, id) in old {
        api.delete(&zone, &id).await?;
        forget(pool, &name, "A").await?;
    }
    Ok(())
}

async fn forget(pool: &PgPool, name: &str, kind: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM server_dns_records WHERE name=$1 AND kind=$2")
        .bind(name)
        .bind(kind)
        .execute(pool)
        .await?;
    Ok(())
}

/// Keeps an administrator's change waiting until a record is made and noted, so
/// that none is left behind. An error when the settings have changed already.
async fn hold(
    pool: &PgPool,
    changed_at: DateTime<Utc>,
) -> Done<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    let same: Option<bool> =
        sqlx::query_scalar("SELECT true FROM server_cloudflare WHERE changed_at=$1 FOR SHARE")
            .bind(changed_at)
            .fetch_optional(&mut *tx)
            .await?;
    same.map(|_| tx)
        .ok_or_else(|| Trouble("failed", "the settings have changed".into()))
}

/// Make this name lead to this address, and leave the records of others alone
/// unless an administrator allowed it.
async fn set(
    pool: &PgPool,
    api: &Api,
    row: &Row,
    name: &str,
    address: Ipv4Addr,
    proxied: bool,
) -> Done<()> {
    let _held = hold(pool, row.changed_at).await?;
    let comment = comment()?;
    let zone = &row.zone_id;
    let address = address.to_string();
    let known = own_record(pool, name, "A").await?;
    let found = api.records(zone, name).await?;
    let (own, others): (Vec<Record>, Vec<Record>) = found
        .into_iter()
        .filter(Record::leads_somewhere)
        // With the comment, it was made just before this server stopped.
        .partition(|r| {
            Some(&r.id) == known.as_ref()
                || known.is_none() && r.kind == "A" && r.comment.as_ref() == Some(&comment)
        });
    if !others.is_empty() && !row.take_over {
        let taken: Vec<_> = others
            .iter()
            .map(|r| format!("{} {}", r.kind, r.content))
            .collect();
        return Err(Trouble("name_taken", taken.join(", ")));
    }
    for other in others {
        api.delete(zone, &other.id).await?;
    }
    // One minute, since the address of a home can change at any time. Behind the
    // proxy only "automatic" is possible.
    let record = json!({"type":"A","name":name,"content":address,"proxied":proxied,
        "ttl":if proxied { 1 } else { 60 },"comment":comment});
    let record = match own.into_iter().next() {
        Some(own) if own.content == address && own.proxied == proxied => own,
        Some(own) => api.change(zone, &own.id, &record).await?,
        None => api.create(zone, &record).await?,
    };
    remember(pool, name, "A", zone, &record).await?;
    Ok(())
}

/// Delete the records of this server. `conn` holds the settings, so that no
/// record is made meanwhile. Gives back the names that stay, when
/// Cloudflare does not let it.
pub(super) async fn clear(pool: &PgPool, conn: &mut PgConnection) -> sqlx::Result<Vec<String>> {
    sqlx::query("SELECT FROM server_cloudflare FOR UPDATE")
        .execute(conn)
        .await?;
    let api = row(pool).await?.and_then(|row| row.api().ok());
    let own: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT name,kind,zone_id,record_id FROM server_dns_records ORDER BY name")
            .fetch_all(pool)
            .await?;
    let mut left = Vec::new();
    for (name, kind, zone, id) in own {
        let gone = match &api {
            Some(api) => api.delete(&zone, &id).await.is_ok(),
            None => false,
        };
        if !gone {
            left.push(name.clone());
        }
        forget(pool, &name, &kind).await?;
    }
    Ok(left)
}

/// The proofs for the certificate authority, as records of the zone.
pub(super) struct Proofs {
    api: Api,
    zone: String,
    changed_at: DateTime<Utc>,
    /// The second name, which leads into the home.
    pub(super) home: Option<String>,
}

impl Proofs {
    /// Nothing without a token.
    pub(super) async fn new(pool: &PgPool) -> Done<Option<Self>> {
        let Some(row) = row(pool).await? else {
            return Ok(None);
        };
        Ok(Some(Self {
            api: row.api()?,
            home: row.home_address.is_some().then(|| home_name(&row.domain)),
            zone: row.zone_id,
            changed_at: row.changed_at,
        }))
    }

    pub(super) async fn publish(&self, pool: &PgPool, name: &str, value: &str) -> Done<()> {
        let _held = hold(pool, self.changed_at).await?;
        let comment = comment()?;
        let name = format!("_acme-challenge.{name}");
        // What an order that broke off left behind.
        for old in self.api.records(&self.zone, &name).await? {
            if old.kind == "TXT" && old.comment.as_ref() == Some(&comment) {
                self.api.delete(&self.zone, &old.id).await?;
            }
        }
        let record = json!({"type":"TXT","name":name,"content":format!("\"{value}\""),
            "ttl":60,"comment":comment});
        let record = self.api.create(&self.zone, &record).await?;
        remember(pool, &name, "TXT", &self.zone, &record).await?;
        Ok(())
    }

    pub(super) async fn spread(&self) {
        if std::env::var_os("HEYA_TEST_CLOUDFLARE_URL").is_none() {
            tokio::time::sleep(SPREAD).await;
        }
    }

    pub(super) async fn remove(&self, pool: &PgPool) {
        let removed = async {
            let own: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT name,zone_id,record_id FROM server_dns_records WHERE kind='TXT'",
            )
            .fetch_all(pool)
            .await?;
            for (name, zone, id) in own {
                self.api.delete(&zone, &id).await?;
                forget(pool, &name, "TXT").await?;
            }
            Done::Ok(())
        };
        if let Err(Trouble(code, detail)) = removed.await {
            tracing::warn!(
                code,
                detail,
                "a proof for the certificate stays in the zone"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::within;

    #[test]
    fn a_name_is_in_its_zone_only() {
        assert!(within("example.com", "example.com"));
        assert!(within("heya.example.com", "example.com"));
        assert!(!within("badexample.com", "example.com"));
        assert!(!within("example.com", "heya.example.com"));
    }
}
