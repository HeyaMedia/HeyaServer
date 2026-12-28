//! What accounts ask for that the libraries lack. HeyArr keeps the requests and
//! answers them. This server asks it, never the other way round, and works
//! without it.
use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};

use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Method, Url, redirect::Policy};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    ApiError, Problem,
    client::{
        PreviewQuery, Session, protected, remote_poster, remote_poster_query, remote_poster_source,
    },
};
use crate::{
    rights::Named,
    smb::{self, Password},
};

const ADDRESS: &str = "requests_address";
const KEY: &str = "requests_key";
/// HeyArr may have to ask heya.media about a title first.
const PATIENCE: Duration = Duration::from_secs(30);

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/requests",
            get_with(list, |op| {
                protected(op)
                    .id("requests")
                    .tag("Library")
                    .summary("List what this account requested, newest first")
                    .description("Only administrators can list the requests of all accounts.")
                    .response::<200, Json<Requests>>()
                    .response::<403, Json<Problem>>()
            })
            .post_with(ask, |op| {
                protected(op)
                    .id("request")
                    .tag("Library")
                    .summary("Request a film, a series or an album")
                    .description("The same title again gives the same request, with the seasons of both. Problem codes include `request_not_allowed`, `requests_not_connected`, `requests_unavailable`, `request_unknown` for a title that nobody can find by this ID yet, and `request_refused` with the reason in `value`.")
                    .response::<200, Json<Asked>>()
                    .response::<400, Json<Problem>>()
                    .response::<403, Json<Problem>>()
                    .response::<404, Json<Problem>>()
                    .response::<409, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/requests/{id}",
            delete_with(withdraw, |op| {
                protected(op)
                    .id("withdrawRequest")
                    .tag("Library")
                    .summary("Take a request back")
                    .description("An account can do this until its request is approved, and an administrator with every request. No file is deleted.")
                    .response::<204, ()>()
                    .response::<404, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/requests/search",
            get_with(search, |op| {
                protected(op)
                    .id("searchRequestable")
                    .tag("Library")
                    .summary("Find titles that can be requested and that this account does not have")
                    .description("The words go through HeyArr to heya.media. It takes an account that may request.")
                    .response::<200, Json<Requestable>>()
                    .response::<400, Json<Problem>>()
                    .response::<403, Json<Problem>>()
                    .response::<409, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/requests/pictures/{code}/{source}",
            get_with(picture, |op| {
                protected(op)
                    .id("requestPicture")
                    .tag("Library")
                    .summary("Read the poster or cover of a title that can be requested")
                    .description("The other answers about requests give this address.")
                    .response::<200, ()>()
                    .response::<404, Json<Problem>>()
            }),
        )
}

/// HeyArr, as an administrator connected it.
pub(super) struct Desk {
    pub address: String,
    key: Password,
}

/// Why HeyArr gave no answer to use.
#[derive(Debug, PartialEq)]
pub(super) enum Fault {
    Unreachable,
    KeyRefused,
    /// HeyArr does not know the name under which this server calls it.
    AddressRefused,
    NotFound,
    /// In the words of HeyArr.
    Said(String),
}

impl Fault {
    pub(super) fn state(&self) -> &'static str {
        match self {
            Fault::KeyRefused => "key_refused",
            Fault::AddressRefused => "address_refused",
            _ => "unreachable",
        }
    }
}

impl From<Fault> for ApiError {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::NotFound => Self::new(StatusCode::NOT_FOUND, "not_found"),
            Fault::Said(why) => Self::new(StatusCode::CONFLICT, "request_refused").about(why),
            _ => Self::new(StatusCode::SERVICE_UNAVAILABLE, "requests_unavailable"),
        }
    }
}

fn scope(address: &str) -> Vec<u8> {
    format!("requests:{address}").into_bytes()
}

impl Desk {
    pub(super) fn new(address: String, key: Password) -> Self {
        Self { address, key }
    }

    pub(super) async fn read(pool: &PgPool) -> sqlx::Result<Option<Self>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT key,value FROM config WHERE account_id IS NULL AND key IN ($1,$2)",
        )
        .bind(ADDRESS)
        .bind(KEY)
        .fetch_all(pool)
        .await?;
        let value = |name: &str| rows.iter().find(|row| row.0 == name).map(|row| &*row.1);
        let (Some(address), Some(sealed)) = (value(ADDRESS), value(KEY)) else {
            return Ok(None);
        };
        // A key is sealed for its address, so that it cannot go to another one.
        let key = match smb::open(&scope(address), sealed, "key of HeyArr") {
            Ok(plain) => String::from_utf8(plain.to_vec()).unwrap_or_default(),
            Err(error) => {
                tracing::warn!(%error, "the key of HeyArr cannot be read");
                return Ok(None);
            }
        };
        Ok(Some(Self::new(address.to_owned(), Password::new(key))))
    }

    /// The caller commits and audits.
    pub(super) async fn save(&self, conn: &mut PgConnection) -> anyhow::Result<()> {
        let key = self.key.expose().as_bytes();
        let sealed = smb::seal(&scope(&self.address), key, "key of HeyArr")?;
        for (name, value) in [(ADDRESS, &self.address), (KEY, &sealed)] {
            sqlx::query(
                "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
                 ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
            )
            .bind(name)
            .bind(value)
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }

    pub(super) async fn forget(conn: &mut PgConnection) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM config WHERE account_id IS NULL AND key IN ($1,$2)")
            .bind(ADDRESS)
            .bind(KEY)
            .execute(conn)
            .await?;
        Ok(())
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        account: Option<Uuid>,
        body: Option<Value>,
    ) -> Result<Value, Fault> {
        let mut url =
            Url::parse(&format!("{}{path}", self.address)).map_err(|_| Fault::Unreachable)?;
        if let Some(account) = account {
            url.query_pairs_mut()
                .append_pair("account", &account.to_string());
        }
        // The key goes to this address and nowhere else.
        let client = crate::outbound::direct()
            .redirect(Policy::none())
            .timeout(PATIENCE)
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| Fault::Unreachable)?;
        let mut ask = client
            .request(method, url)
            .header("x-api-key", self.key.expose());
        if let Some(body) = body {
            ask = ask.json(&body);
        }
        let answer = ask.send().await.map_err(|error| {
            tracing::warn!(error = %error.without_url(), "HeyArr does not answer");
            Fault::Unreachable
        })?;
        let status = answer.status();
        let value: Value = match status {
            StatusCode::NO_CONTENT => return Ok(Value::Null),
            StatusCode::UNAUTHORIZED => return Err(Fault::KeyRefused),
            StatusCode::FORBIDDEN => return Err(Fault::AddressRefused),
            StatusCode::NOT_FOUND => return Err(Fault::NotFound),
            _ => answer.json().await.map_err(|_| Fault::Unreachable)?,
        };
        if status.is_success() {
            return Ok(value);
        }
        match value["message"].as_str() {
            Some(why) => Err(Fault::Said(why.chars().take(300).collect())),
            None => Err(Fault::Unreachable),
        }
    }

    async fn wishes(&self, account: Option<Uuid>) -> Result<Vec<Wish>, Fault> {
        let mut all = self.call(Method::GET, "/api/wishes", account, None).await?;
        serde_json::from_value(all["wishes"].take()).map_err(|_| Fault::Unreachable)
    }

    /// Whether HeyArr is there, takes the key and knows requests.
    pub(super) async fn test(&self) -> Result<(), Fault> {
        self.wishes(Some(Uuid::nil())).await.map(drop)
    }
}

/// How often HeyArr is asked what changed. It never calls this server.
const LOOK: Duration = Duration::from_secs(120);

/// Tell the clients when a request goes on, and scan when a title is there, so
/// that nobody waits for the next scheduled scan.
pub(crate) async fn follow(pool: PgPool, stop: CancellationToken) -> anyhow::Result<()> {
    let look = std::env::var("HEYA_REQUESTS_LOOK_MS").ok();
    let look = look
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis);
    let mut known: Option<HashMap<i64, Step>> = None;
    loop {
        tokio::select! {
            () = stop.cancelled() => return Ok(()),
            () = tokio::time::sleep(look.unwrap_or(LOOK)) => {}
        }
        let Some(desk) = Desk::read(&pool).await? else {
            known = None;
            continue;
        };
        // Without an answer the next look compares with what was known before.
        let Ok(wishes) = desk.wishes(None).await else {
            continue;
        };
        if let Some(known) = &known {
            changed(&pool, known, &wishes).await?;
        }
        known = Some(wishes.iter().map(|wish| (wish.id, wish.state)).collect());
    }
}

async fn changed(pool: &PgPool, known: &HashMap<i64, Step>, wishes: &[Wish]) -> anyhow::Result<()> {
    let new = |wish: &&Wish| known.get(&wish.id).is_some_and(|old| *old != wish.state);
    let new: Vec<&Wish> = wishes.iter().filter(new).collect();
    let accounts: BTreeSet<Uuid> = new.iter().map(|wish| wish.account).collect();
    let arrived = new.iter().filter(|wish| wish.state == Step::InLibrary);
    let kinds: BTreeSet<&str> = arrived
        .flat_map(|wish| match wish.kind {
            Kind::Movie => &["movies"][..],
            Kind::Series => &["tv", "anime"],
            Kind::Album => &["music"],
        })
        .copied()
        .collect();
    let mut tx = pool.begin().await?;
    for account in accounts {
        // An account can be gone while its requests are still in HeyArr.
        let there: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM accounts WHERE id=$1)")
            .bind(account)
            .fetch_one(&mut *tx)
            .await?;
        if there {
            super::note_change(&mut tx, Some(account), "/v1/requests").await?;
        }
    }
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM libraries WHERE removed_at IS NULL AND kind::text=ANY($1) ORDER BY id",
    )
    .bind(kinds.into_iter().collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    for library in libraries {
        crate::library::request(pool, &mut tx, library, false, false).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A request as HeyArr tells it.
#[derive(Deserialize)]
struct Wish {
    id: i64,
    account: Uuid,
    name: String,
    kind: Kind,
    /// Its record at heya.media, or a number.
    key: String,
    tmdb_id: Option<i64>,
    release_group: Option<Uuid>,
    title: String,
    artist: Option<String>,
    released: Option<String>,
    poster: Option<String>,
    seasons: Vec<u32>,
    state: Step,
    note: Option<String>,
    asked_at: crate::Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "RequestKind")]
enum Kind {
    Movie,
    Series,
    Album,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Movie => "movie",
            Kind::Series => "series",
            Kind::Album => "album",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "RequestState")]
enum Step {
    /// Waits for a yes.
    Asked,
    Declined,
    /// HeyArr looks for it.
    Approved,
    Loading,
    /// All that was requested is there.
    InLibrary,
}

#[derive(Serialize, JsonSchema)]
struct Requests {
    /// `ready`, `not_connected`, `unreachable`, `key_refused` or
    /// `address_refused`. Only with `ready` can something be requested.
    state: &'static str,
    /// Whether this account may request.
    allowed: bool,
    requests: Vec<Asked>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "Request")]
struct Asked {
    /// 0 when the title was there already. Then no request was made.
    id: i64,
    kind: Kind,
    /// Its record at heya.media, as the search names it.
    record: Option<Uuid>,
    tmdb_id: Option<i64>,
    /// Of an album, at MusicBrainz.
    release_group: Option<Uuid>,
    title: String,
    artist: Option<String>,
    /// A date, a month or a year.
    released: Option<String>,
    /// The path of its poster.
    image: Option<String>,
    /// Empty is the whole series.
    seasons: Vec<u32>,
    state: Step,
    /// In English, why it still waits or what went wrong. Only for
    /// administrators.
    note: Option<String>,
    asked_at: crate::Timestamp,
    /// Who asked. Only for administrators.
    account: Option<String>,
    /// The title in the libraries of this account.
    item_id: Option<Uuid>,
}

#[derive(Deserialize, JsonSchema)]
struct RequestId {
    id: i64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Listed {
    /// The requests of all accounts.
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "NewRequest")]
struct New {
    kind: Kind,
    /// Of a film or a series, unless `item_id` is given.
    tmdb_id: Option<u64>,
    /// A series in a library, to request seasons that it lacks.
    item_id: Option<Uuid>,
    /// Of an album, at MusicBrainz.
    release_group: Option<Uuid>,
    /// Instead of the others, from the search.
    record: Option<Uuid>,
    /// Empty is the whole series.
    #[serde(default)]
    #[schemars(length(max = 200))]
    seasons: Vec<u32>,
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

async fn desk(pool: &PgPool) -> Result<Desk, ApiError> {
    Desk::read(pool)
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "requests_not_connected"))
}

async fn list(
    session: Session,
    State(pool): State<PgPool>,
    Query(which): Query<Listed>,
) -> Result<Json<Requests>, ApiError> {
    if which.all && !session.admin {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "admin_required"));
    }
    let mut answer = Requests {
        state: "not_connected",
        allowed: session.rights.permissions.may_request,
        requests: Vec::new(),
    };
    let Some(desk) = Desk::read(&pool).await? else {
        return Ok(Json(answer));
    };
    match desk.wishes((!which.all).then_some(session.user)).await {
        Ok(wishes) => {
            answer.state = "ready";
            answer.requests = shown(&pool, &session, wishes).await?;
        }
        Err(fault) => answer.state = fault.state(),
    }
    Ok(Json(answer))
}

/// The requests as this account sees them, with its own copies of the titles.
async fn shown(
    pool: &PgPool,
    session: &Session,
    wishes: Vec<Wish>,
) -> Result<Vec<Asked>, ApiError> {
    let marks: Vec<Mark> = wishes
        .iter()
        .map(|wish| Mark {
            kind: wish.kind,
            record: wish.key.parse().ok(),
            number: match wish.kind {
                Kind::Album => wish.release_group.map(|id| id.to_string()),
                _ => wish.tmdb_id.map(|id| id.to_string()),
            },
        })
        .collect();
    let items = held(pool, session.user, &marks).await?;
    let all = wishes.into_iter().zip(items);
    Ok(all
        .map(|(wish, item_id)| Asked {
            image: wish.poster.as_deref().and_then(image),
            id: wish.id,
            record: wish.key.parse().ok().or(wish.release_group),
            tmdb_id: wish.tmdb_id,
            release_group: wish.release_group,
            title: wish.title,
            artist: wish.artist,
            released: wish.released,
            // The own library is right about what is there. Of a series it can
            // be another season.
            state: match item_id {
                Some(_) if wish.kind != Kind::Series => Step::InLibrary,
                _ => wish.state,
            },
            kind: wish.kind,
            seasons: wish.seasons,
            note: wish.note.filter(|_| session.admin),
            asked_at: wish.asked_at,
            account: session.admin.then_some(wish.name),
            item_id,
        })
        .collect())
}

async fn ask(
    session: Session,
    State(pool): State<PgPool>,
    Json(new): Json<New>,
) -> Result<Json<Asked>, ApiError> {
    if !session.rights.permissions.may_request {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "request_not_allowed"));
    }
    if new.kind != Kind::Series && (!new.seasons.is_empty() || new.item_id.is_some())
        || new.seasons.len() > 200
    {
        return Err(invalid());
    }
    let desk = desk(&pool).await?;
    let unknown = || ApiError::new(StatusCode::NOT_FOUND, "request_unknown");
    let mark = Mark {
        kind: new.kind,
        record: new.record,
        number: new.tmdb_id.map(|number| number.to_string()),
    };
    // What the account does not get to see, it cannot ask for.
    if new.item_id.is_none() && kept_back(&pool, &session, &[mark]).await? == [true] {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "request_not_allowed"));
    }
    let given = (new.tmdb_id, new.item_id, new.release_group, new.record);
    let key = match (new.kind, given) {
        (_, (None, None, None, Some(record))) => record.to_string(),
        (Kind::Album, (None, None, Some(group), None)) => format!("musicbrainz-{group}"),
        (Kind::Movie | Kind::Series, (Some(number), None, None, None)) => {
            format!("tmdb-{number}")
        }
        (Kind::Series, (None, Some(item), None, None)) => {
            let number: Option<Option<String>> = sqlx::query_scalar(concat!(
                "SELECT (SELECT d.value FROM entities_details d WHERE d.entity_id=e.id
                     AND d.key='tmdb' ORDER BY d.value LIMIT 1)
                 FROM entities e JOIN library_access a ON a.library_id=e.library_id AND a.account_id=$1
                 WHERE e.id=$2 AND e.kind='series' AND e.available",
                crate::rights::age_open!("e", "$1"),
            ))
            .bind(session.user)
            .bind(item)
            .fetch_optional(&pool)
            .await?;
            let number = number
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))?
                .and_then(|number| number.parse::<u64>().ok());
            format!("tmdb-{}", number.ok_or_else(unknown)?)
        }
        _ => return Err(invalid()),
    };
    let name: String = sqlx::query_scalar("SELECT username FROM accounts WHERE id=$1")
        .bind(session.user)
        .fetch_one(&pool)
        .await?;
    let body = json!({"account": session.user, "name": name, "kind": new.kind, "key": key,
        "seasons": new.seasons});
    let made = desk
        .call(Method::POST, "/api/wishes", None, Some(body))
        .await;
    let made = made.map_err(|fault| match fault {
        Fault::NotFound => unknown(),
        fault => fault.into(),
    })?;
    let wish: Wish = serde_json::from_value(made).map_err(ApiError::unavailable)?;
    let mut shown = shown(&pool, &session, vec![wish]).await?;
    shown.pop().map(Json).ok_or_else(unknown)
}

async fn withdraw(
    session: Session,
    State(pool): State<PgPool>,
    Path(RequestId { id }): Path<RequestId>,
) -> Result<StatusCode, ApiError> {
    let desk = desk(&pool).await?;
    let account = (!session.admin).then_some(session.user);
    let path = format!("/api/wishes/{id}");
    desk.call(Method::DELETE, &path, account, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The path of a picture here. The server signs which one, so that a client
/// never chooses what it downloads.
fn image(poster: &str) -> Option<String> {
    let image = json!({"source": "", "path": poster, "thumbnail": poster});
    let source = remote_poster_source(&image)?;
    Some(format!(
        "/v1/requests/pictures/{}/{}?{}",
        sign(&source)?,
        URL_SAFE_NO_PAD.encode(&source),
        remote_poster_query(&source)
    ))
}

fn sign(source: &str) -> Option<String> {
    let code = smb::secret::mac("heya.request.picture", source.as_bytes()).ok()?;
    Some(hex::encode(code))
}

#[derive(Deserialize, JsonSchema)]
struct RequestPicture {
    code: String,
    source: String,
}

fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

async fn picture(
    _: Session,
    Path(RequestPicture { code, source }): Path<RequestPicture>,
    Query(query): Query<PreviewQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let source = URL_SAFE_NO_PAD.decode(source).ok();
    let source = source
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|source| {
            sign(source).is_some_and(|right| same_bytes(right.as_bytes(), code.as_bytes()))
        })
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    remote_poster(0, &source, query, &headers).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Words {
    /// 1 to 200 bytes.
    q: String,
}

#[derive(Serialize, JsonSchema)]
struct Requestable {
    /// Best first, at most 20.
    titles: Vec<Lacking>,
}

/// Send the one of `record`, `tmdb_id` and `release_group` that is not null
/// to request it.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RequestableTitle")]
struct Lacking {
    kind: Kind,
    record: Option<Uuid>,
    tmdb_id: Option<u64>,
    release_group: Option<Uuid>,
    title: String,
    artist: Option<String>,
    /// A date, a month or a year.
    released: Option<String>,
    /// The path of its poster or cover.
    image: Option<String>,
}

/// What HeyArr finds. It also finds artists, which nobody can request.
#[derive(Deserialize)]
struct Card {
    kind: String,
    key: String,
    title: String,
    artist: Option<String>,
    date: Option<String>,
    poster: Option<String>,
}

async fn search(
    session: Session,
    State(pool): State<PgPool>,
    Query(words): Query<Words>,
) -> Result<Json<Requestable>, ApiError> {
    if !session.rights.permissions.may_request {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "request_not_allowed"));
    }
    let q = words.q.trim();
    if q.is_empty() || q.len() > 200 || q.chars().any(char::is_control) {
        return Err(invalid());
    }
    let desk = desk(&pool).await?;
    let mut path = Url::parse("http://heyarr/api/wishes/search").map_err(ApiError::unavailable)?;
    path.query_pairs_mut().append_pair("q", q);
    let path = format!("{}?{}", path.path(), path.query().unwrap_or_default());
    let found = desk.call(Method::GET, &path, None, None).await?;
    let cards: Vec<Card> = serde_json::from_value(found).map_err(ApiError::unavailable)?;
    let mut titles: Vec<Lacking> = cards
        .into_iter()
        .filter_map(|card| {
            let kind = serde_json::from_value(json!(card.kind)).ok()?;
            let number = card.key.strip_prefix("tmdb-");
            let group = card.key.strip_prefix("musicbrainz-");
            let title = Lacking {
                kind,
                record: card.key.parse().ok(),
                tmdb_id: number.and_then(|n| n.parse().ok()),
                release_group: group.and_then(|id| id.parse().ok()),
                title: card.title,
                artist: card.artist,
                released: card.date,
                image: card.poster.as_deref().and_then(image),
            };
            let known = title.record.or(title.release_group).is_some() || title.tmdb_id.is_some();
            known.then_some(title)
        })
        .collect();
    let marks: Vec<Mark> = titles
        .iter()
        .map(|title| Mark {
            kind: title.kind,
            record: title.record,
            number: match title.kind {
                Kind::Album => title.release_group.map(|id| id.to_string()),
                _ => title.tmdb_id.map(|id| id.to_string()),
            },
        })
        .collect();
    let here = held(&pool, session.user, &marks).await?;
    let back = kept_back(&pool, &session, &marks).await?;
    let mut lacks = here
        .iter()
        .zip(back)
        .map(|(item, back)| item.is_none() && !back);
    titles.retain(|_| lacks.next() == Some(true));
    titles.truncate(20);
    Ok(Json(Requestable { titles }))
}

/// By what a title is known, here and in HeyArr.
struct Mark {
    kind: Kind,
    /// Its record at heya.media.
    record: Option<Uuid>,
    /// Its number at TMDB, or the release group of an album.
    number: Option<String>,
}

/// The copy of each title in the libraries that the account can open.
async fn held(pool: &PgPool, user: Uuid, marks: &[Mark]) -> sqlx::Result<Vec<Option<Uuid>>> {
    let kinds: Vec<&str> = marks.iter().map(|mark| mark.kind.name()).collect();
    let keys: Vec<&str> = marks
        .iter()
        .map(|mark| match mark.kind {
            Kind::Album => "musicbrainz",
            _ => "tmdb",
        })
        .collect();
    let numbers: Vec<Option<&str>> = marks.iter().map(|mark| mark.number.as_deref()).collect();
    let records: Vec<Option<Uuid>> = marks.iter().map(|mark| mark.record).collect();
    sqlx::query_scalar(concat!(
        "SELECT (SELECT e.id FROM (
                 SELECT d.entity_id FROM entities_details d WHERE d.key=w.key AND d.value=w.number
                 UNION SELECT m.entity_id FROM entity_metadata m WHERE m.provider_entity_key=w.record
             ) f JOIN entities e ON e.id=f.entity_id
             JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
             JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
             WHERE e.kind::text=w.kind AND e.available",
        crate::rights::age_open!("e", "$1"),
        "ORDER BY e.id LIMIT 1)
         FROM unnest($2::text[],$3::text[],$4::text[],$5::uuid[])
             WITH ORDINALITY AS w(kind,key,number,record,n)
         ORDER BY w.n",
    ))
    .bind(user)
    .bind(kinds)
    .bind(keys)
    .bind(numbers)
    .bind(records)
    .fetch_all(pool)
    .await
}

/// Whether the age limit of the account hides each title. Albums have no
/// rating.
async fn kept_back(pool: &PgPool, session: &Session, marks: &[Mark]) -> sqlx::Result<Vec<bool>> {
    let titles: Vec<Named> = marks
        .iter()
        .map(|mark| {
            let number = mark
                .number
                .as_deref()
                .and_then(|number| number.parse().ok());
            match number.filter(|_| mark.kind != Kind::Album) {
                Some(number) => Named::tmdb(mark.kind == Kind::Movie, number, mark.record),
                None => Named::record(mark.record),
            }
        })
        .collect();
    let back = session.rights.age.keeps_back(pool, &titles).await?;
    let limited = marks.iter().map(|mark| mark.kind != Kind::Album);
    Ok(back
        .into_iter()
        .zip(limited)
        .map(|(back, may)| back && may)
        .collect())
}
