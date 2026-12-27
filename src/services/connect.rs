//! The servers that an administrator added, the sign-in of an account by PIN and
//! its connection.
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, TimeDelta, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{Stop, plex};
use crate::{db, smb};

pub(crate) const PLEX: &str = "plex";
/// Playlists from files that a person uploaded.
pub(crate) const FILE: &str = "file";
/// The server-wide `config` key that names this server to plex.tv. It is random.
const CLIENT_ID: &str = "plex_client_identifier";
/// How long a person has to allow Heya.
const SIGN_IN: Duration = Duration::from_secs(10 * 60);
const ASK_EVERY: Duration = Duration::from_secs(2);

/// Ten minutes. A test with the imitation may wait less for one to expire.
fn sign_in_time() -> Duration {
    plex::imitated()
        .then(|| {
            std::env::var("HEYA_PLEX_SIGN_IN_SECONDS")
                .ok()?
                .parse()
                .ok()
        })
        .flatten()
        .map_or(SIGN_IN, Duration::from_secs)
}

/// Binds a sealed token to its connection.
fn scope(connection: Uuid) -> Vec<u8> {
    [b"service:".as_slice(), connection.as_bytes()].concat()
}

pub(crate) async fn client_id(pool: &PgPool) -> anyhow::Result<String> {
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
         ON CONFLICT(account_id,key) DO NOTHING",
    )
    .bind(CLIENT_ID)
    .bind(format!("heya-{}", Uuid::new_v4().simple()))
    .execute(pool)
    .await?;
    Ok(
        sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
            .bind(CLIENT_ID)
            .fetch_one(pool)
            .await?,
    )
}

// Servers.

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "ServiceServer")]
pub(crate) struct ServerInfo {
    id: Uuid,
    service: String,
    name: String,
    url: String,
    machine_id: String,
    /// How many accounts are connected to it.
    accounts: i64,
}

macro_rules! servers {
    () => {
        "SELECT s.id,s.service,s.name,s.url,s.machine_id,
            (SELECT count(*) FROM service_connections c WHERE c.server_id=s.id) AS accounts
         FROM service_servers s"
    };
}

pub(crate) async fn servers(pool: &PgPool) -> sqlx::Result<Vec<ServerInfo>> {
    sqlx::query_as(concat!(servers!(), " ORDER BY lower(s.name),s.id"))
        .fetch_all(pool)
        .await
}

pub(crate) async fn server(pool: &PgPool, id: Uuid) -> anyhow::Result<ServerInfo> {
    sqlx::query_as(concat!(servers!(), " WHERE s.id=$1"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Stop("not_found").into())
}

fn named(name: &str) -> anyhow::Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 160 || name.chars().any(char::is_control) {
        return Err(Stop("invalid_input").into());
    }
    Ok(name)
}

/// A server that has answered, ready to be stored.
pub(crate) struct NewServer {
    pub(crate) url: String,
    name: String,
    machine_id: String,
}

/// Ask the address for its machine ID. This is network, so it is done before
/// the transaction.
pub(crate) async fn check_server(url: &str, name: &str) -> anyhow::Result<NewServer> {
    let url = plex::address(url).ok_or(Stop("invalid_input"))?;
    let name = named(name)?.to_owned();
    let machine_id = plex::identity(&url).await?;
    Ok(NewServer {
        url,
        name,
        machine_id,
    })
}

pub(crate) async fn add_server(conn: &mut PgConnection, new: &NewServer) -> anyhow::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO service_servers(service,url,machine_id,name) VALUES('plex',$1,$2,$3)
         ON CONFLICT(service,machine_id) DO NOTHING RETURNING id",
    )
    .bind(&new.url)
    .bind(&new.machine_id)
    .bind(&new.name)
    .fetch_optional(conn)
    .await?
    .ok_or_else(|| Stop("already_added").into())
}

/// A checked change of a server.
pub(crate) struct Change {
    url: Option<String>,
    name: Option<String>,
    machine_id: String,
}

/// A new address must give the machine ID of the old one. This is network, so
/// it is done before the transaction.
pub(crate) async fn check_change(
    pool: &PgPool,
    id: Uuid,
    url: Option<&str>,
    name: Option<&str>,
) -> anyhow::Result<Change> {
    let machine_id = server(pool, id).await?.machine_id;
    let name = name.map(named).transpose()?.map(str::to_owned);
    let url = match url {
        Some(url) => {
            let url = plex::address(url).ok_or(Stop("invalid_input"))?;
            if plex::identity(&url).await? != machine_id {
                return Err(Stop("not_this_server").into());
            }
            Some(url)
        }
        None => None,
    };
    Ok(Change {
        url,
        name,
        machine_id,
    })
}

/// The address before and after.
pub(crate) async fn change_server(
    conn: &mut PgConnection,
    id: Uuid,
    change: &Change,
) -> anyhow::Result<(String, String)> {
    let old: String = sqlx::query_scalar(
        "SELECT url FROM service_servers WHERE id=$1 AND machine_id=$2 FOR UPDATE",
    )
    .bind(id)
    .bind(&change.machine_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(Stop("not_found"))?;
    sqlx::query(
        "UPDATE service_servers SET url=coalesce($2,url),name=coalesce($3,name) WHERE id=$1",
    )
    .bind(id)
    .bind(&change.url)
    .bind(&change.name)
    .execute(conn)
    .await?;
    let new = change.url.clone().unwrap_or_else(|| old.clone());
    Ok((old, new))
}

/// Its connections and their links go with it. Lists stay. Gives the address
/// that it had.
pub(crate) async fn remove_server(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<String> {
    sqlx::query_scalar("DELETE FROM service_servers WHERE id=$1 RETURNING url")
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| Stop("not_found").into())
}

// The connection of an account.

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "ServiceConnection")]
pub(crate) struct Connection {
    pub(crate) server_id: Uuid,
    server_name: String,
    remote_name: Option<String>,
    connected_at: DateTime<Utc>,
    checked_at: Option<DateTime<Utc>>,
    /// Why the server could not be read the last time.
    error: Option<String>,
}

pub(crate) async fn connection(pool: &PgPool, account: Uuid) -> sqlx::Result<Option<Connection>> {
    sqlx::query_as(
        "SELECT c.server_id,s.name AS server_name,c.remote_name,c.connected_at,c.checked_at,c.error
         FROM service_connections c JOIN service_servers s ON s.id=c.server_id
         WHERE c.account_id=$1 AND c.service='plex'",
    )
    .bind(account)
    .fetch_optional(pool)
    .await
}

/// The row that the playlists from files of an account hang on.
pub(crate) async fn file_connection(pool: &PgPool, account: Uuid) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO service_connections(account_id,service) VALUES($1,'file')
         ON CONFLICT(account_id,service) DO UPDATE SET checked_at=clock_timestamp()
         RETURNING id",
    )
    .bind(account)
    .fetch_one(pool)
    .await
}

/// Hold the row of the account, so that a sign-in and a disconnect take turns.
/// Says whether the account may still sign in.
async fn lock_account(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<bool> {
    let disabled: Option<bool> =
        sqlx::query_scalar("SELECT disabled FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
            .bind(account)
            .fetch_optional(conn)
            .await?;
    Ok(disabled == Some(false))
}

/// Forget the token and a waiting sign-in. Lists stay, their links go.
pub(crate) async fn disconnect(pool: &PgPool, account: Uuid) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    lock_account(&mut tx, account).await?;
    forget_sign_ins(account);
    sqlx::query("DELETE FROM service_connections WHERE account_id=$1 AND service='plex'")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) struct Opened {
    pub(crate) id: Uuid,
    pub(crate) server_id: Uuid,
    pub(crate) server: plex::Server,
}

/// Keep how the last read of the server went.
pub(crate) async fn note(pool: &PgPool, connection: Uuid, error: Option<&str>) -> sqlx::Result<()> {
    sqlx::query("UPDATE service_connections SET checked_at=clock_timestamp(),error=$2 WHERE id=$1")
        .bind(connection)
        .bind(error)
        .execute(pool)
        .await?;
    Ok(())
}

/// The server of the account, checked to be the machine that was added.
pub(crate) async fn open(pool: &PgPool, account: Uuid) -> anyhow::Result<Opened> {
    let (id, server_id, url, machine_id, secret, scheme): (
        Uuid,
        Uuid,
        String,
        String,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT c.id,s.id,s.url,s.machine_id,c.secret,c.secret_scheme FROM service_connections c
         JOIN service_servers s ON s.id=c.server_id
         WHERE c.account_id=$1 AND c.service='plex' AND c.secret IS NOT NULL",
    )
    .bind(account)
    .fetch_optional(pool)
    .await?
    .ok_or(Stop("not_connected"))?;
    anyhow::ensure!(scheme == smb::SCHEME, "unknown token encryption scheme");
    let plain = smb::open(&scope(id), &secret, "service token")?;
    let token = std::str::from_utf8(&plain)
        .ok()
        .and_then(plex::Secret::new)
        .ok_or(Stop("token_refused"))?;
    let client_id = client_id(pool).await?;
    match plex::Server::open(&url, &machine_id, &client_id, token).await {
        Ok(server) => Ok(Opened {
            id,
            server_id,
            server,
        }),
        Err(stop) => {
            note(pool, id, Some(stop.0)).await?;
            Err(stop.into())
        }
    }
}

// The sign-in by PIN, and the choice of a server.

#[derive(Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ServiceSignInState")]
pub(crate) enum SignInState {
    Waiting,
    /// The person allowed Heya. `servers` are theirs to choose from.
    Choose,
    Connecting,
    Done,
    Expired,
    Failed,
}

#[derive(Serialize, JsonSchema, Clone)]
#[schemars(rename = "ServiceSignInServer")]
pub(crate) struct Offer {
    machine_id: String,
    name: String,
    /// Who shares it. Null for an own server.
    owner: Option<String>,
    owned: bool,
    home: bool,
    /// On the same network as Heya, as plex.tv sees it.
    local: bool,
    online: bool,
    /// An administrator has added it to Heya already.
    known: bool,
    /// Why it cannot be chosen: `ask_admin`.
    reason: Option<&'static str>,
}

#[derive(Serialize, JsonSchema, Clone)]
#[schemars(rename = "ServiceSignIn")]
pub(crate) struct SignIn {
    pub(crate) id: Uuid,
    code: String,
    /// The page where the person allows Heya.
    url: String,
    expires_at: DateTime<Utc>,
    pub(crate) state: SignInState,
    /// Why the sign-in failed, or why the chosen server was not connected.
    error: Option<&'static str>,
    servers: Vec<Offer>,
}

/// What is needed to choose. It holds the token of the Plex account, so it lives
/// in memory only and no longer than the code.
struct Held {
    client_id: String,
    user: plex::User,
    offered: Vec<plex::Offered>,
}

struct Waiting {
    account: Uuid,
    sign_in: SignIn,
    held: Option<Arc<Held>>,
}

/// The sign-ins of this run of the server, by ID.
static SIGN_INS: LazyLock<Mutex<HashMap<Uuid, Waiting>>> = LazyLock::new(Default::default);

/// When each account last asked for a code.
static ASKED: LazyLock<Mutex<HashMap<Uuid, Instant>>> = LazyLock::new(Default::default);
/// plex.tv is asked for one code in this time for each account.
const CODE_EVERY: Duration = Duration::from_secs(5);

fn may_ask(account: Uuid) -> bool {
    let mut asked = ASKED.lock().unwrap_or_else(|error| error.into_inner());
    asked.retain(|_, at| at.elapsed() < CODE_EVERY);
    let free = !asked.contains_key(&account);
    if free {
        asked.insert(account, Instant::now());
    }
    free
}

fn sign_ins() -> std::sync::MutexGuard<'static, HashMap<Uuid, Waiting>> {
    SIGN_INS.lock().unwrap_or_else(|error| error.into_inner())
}

/// A sign-in of this account. Another account's is not found.
pub(crate) fn sign_in(account: Uuid, id: Uuid) -> Option<SignIn> {
    sign_ins()
        .get(&id)
        .filter(|waiting| waiting.account == account)
        .map(|waiting| waiting.sign_in.clone())
}

/// Change a sign-in that still is there.
fn set(id: Uuid, change: impl FnOnce(&mut Waiting)) {
    if let Some(waiting) = sign_ins().get_mut(&id) {
        change(waiting);
    }
}

fn end(id: Uuid, state: SignInState, error: Option<&'static str>) {
    set(id, |waiting| {
        waiting.sign_in.state = state;
        waiting.sign_in.error = error;
        waiting.held = None;
    });
}

pub(crate) async fn start_sign_in(
    pool: &PgPool,
    account: Uuid,
    admin: bool,
) -> anyhow::Result<SignIn> {
    if !may_ask(account) {
        return Err(Stop("too_soon").into());
    }
    let client_id = client_id(pool).await?;
    let pin = plex::pin(&client_id).await?;
    let sign_in = SignIn {
        id: Uuid::new_v4(),
        code: pin.code,
        url: pin.url,
        expires_at: Utc::now() + TimeDelta::from_std(sign_in_time())?,
        state: SignInState::Waiting,
        error: None,
        servers: Vec::new(),
    };
    {
        let mut all = sign_ins();
        // One sign-in waits for each account, and old ones are forgotten.
        all.retain(|_, old| old.account != account && old.sign_in.expires_at > Utc::now());
        all.insert(
            sign_in.id,
            Waiting {
                account,
                sign_in: sign_in.clone(),
                held: None,
            },
        );
    }
    let (pool, id) = (pool.clone(), sign_in.id);
    tokio::spawn(async move {
        let until = Instant::now() + sign_in_time();
        let token = loop {
            tokio::time::sleep(ASK_EVERY).await;
            // A newer sign-in or a disconnect ends this one.
            if sign_in_gone(id) {
                return;
            }
            if Instant::now() >= until {
                return end(id, SignInState::Expired, None);
            }
            match plex::pin_token(&client_id, &pin.id).await {
                Ok(None) => {}
                // Keep asking while plex.tv cannot be read.
                Err(Stop("service_unavailable")) => {}
                Err(Stop("remote_missing")) => return end(id, SignInState::Expired, None),
                Err(stop) => return end(id, SignInState::Failed, Some(stop.0)),
                Ok(Some(token)) => break token,
            }
        };
        match offer(&pool, admin, client_id, &token).await {
            Ok((servers, held)) => set(id, |waiting| {
                waiting.sign_in.state = SignInState::Choose;
                waiting.sign_in.servers = servers;
                waiting.held = Some(Arc::new(held));
            }),
            Err(error) => return end(id, SignInState::Failed, Some(why(&error))),
        }
        drop(token);
        tokio::time::sleep_until(until.into()).await;
        // A choice that is being tried finishes; the rest is forgotten.
        set(id, |waiting| {
            waiting.held = None;
            if waiting.sign_in.state == SignInState::Choose {
                waiting.sign_in.state = SignInState::Expired;
            }
        });
    });
    Ok(sign_in)
}

fn why(error: &anyhow::Error) -> &'static str {
    error.downcast_ref::<Stop>().map_or_else(
        || {
            tracing::warn!("could not store a Plex connection");
            "failed"
        },
        |stop| stop.0,
    )
}

/// The servers to choose from: added ones first, then own, then shared.
async fn offer(
    pool: &PgPool,
    admin: bool,
    client_id: String,
    token: &plex::Secret,
) -> anyhow::Result<(Vec<Offer>, Held)> {
    let user = plex::user(&client_id, token).await?;
    let offered = plex::resources(&client_id, token).await?;
    let known: Vec<String> =
        sqlx::query_scalar("SELECT machine_id FROM service_servers WHERE service='plex'")
            .fetch_all(pool)
            .await?;
    let mut servers: Vec<Offer> = offered
        .iter()
        .map(|server| {
            let known = known.contains(&server.machine_id);
            Offer {
                machine_id: server.machine_id.clone(),
                name: server.name.clone(),
                owner: server.owner.clone(),
                owned: server.owned,
                home: server.home,
                local: server.local,
                online: server.online,
                known,
                reason: (!known && !admin).then_some("ask_admin"),
            }
        })
        .collect();
    servers.sort_by_cached_key(|s| (!s.known, !s.owned, s.name.to_lowercase()));
    Ok((
        servers,
        Held {
            client_id,
            user,
            offered,
        },
    ))
}

fn sign_in_gone(id: Uuid) -> bool {
    !sign_ins().contains_key(&id)
}

/// Connect to the chosen server. The answer comes at once; the sign-in says how
/// it went. `not_found` when the sign-in has no choice to make.
pub(crate) fn choose(
    pool: &PgPool,
    account: Uuid,
    admin: bool,
    id: Uuid,
    machine_id: &str,
) -> anyhow::Result<SignIn> {
    let (sign_in, held, index) = {
        let mut all = sign_ins();
        let waiting = all
            .get_mut(&id)
            .filter(|waiting| waiting.account == account)
            .filter(|waiting| waiting.sign_in.state == SignInState::Choose)
            .ok_or(Stop("not_found"))?;
        let held = waiting.held.clone().ok_or(Stop("not_found"))?;
        let index = held
            .offered
            .iter()
            .position(|server| server.machine_id == machine_id)
            .ok_or(Stop("not_found"))?;
        if waiting
            .sign_in
            .servers
            .iter()
            .any(|server| server.machine_id == machine_id && server.reason.is_some())
        {
            return Err(Stop("ask_admin").into());
        }
        waiting.sign_in.state = SignInState::Connecting;
        waiting.sign_in.error = None;
        (waiting.sign_in.clone(), held, index)
    };
    let pool = pool.clone();
    tokio::spawn(async move {
        match connect(&pool, account, admin, id, &held, &held.offered[index]).await {
            Ok(()) => end(id, SignInState::Done, None),
            Err(error) => {
                let error = why(&error);
                set(id, |waiting| {
                    waiting.sign_in.error = Some(error);
                    waiting.sign_in.state = if waiting.held.is_some() {
                        SignInState::Choose
                    } else {
                        SignInState::Expired
                    };
                });
            }
        }
    });
    Ok(sign_in)
}

/// Whether the server at `url` is the chosen machine and takes its token.
async fn answers(url: &str, held: &Held, chosen: &plex::Offered) -> Result<(), Stop> {
    let server = plex::Server::open(
        url,
        &chosen.machine_id,
        &held.client_id,
        chosen.token.copy(),
    );
    let server = server.await.map_err(|stop| match stop.0 {
        "not_this_server" => Stop("wrong_machine"),
        _ => stop,
    })?;
    server.playlists().await.map(|_| ())
}

/// Find the address, add the server when it is new, and keep its token. The
/// addresses come from plex.tv alone. Only an administrator adds a server or
/// moves one: an account can publish any address at plex.tv under any machine
/// ID, and others' tokens go to the stored address.
async fn connect(
    pool: &PgPool,
    account: Uuid,
    admin: bool,
    sign_in: Uuid,
    held: &Held,
    chosen: &plex::Offered,
) -> anyhow::Result<()> {
    let known: Option<(Uuid, String)> =
        sqlx::query_as("SELECT id,url FROM service_servers WHERE service='plex' AND machine_id=$1")
            .bind(&chosen.machine_id)
            .fetch_optional(pool)
            .await?;
    let stored = match &known {
        Some((_, url)) => Some(answers(url, held, chosen).await),
        None => None,
    };
    let found = match stored {
        Some(Ok(())) => None,
        Some(Err(stop)) if !admin || stop.0 == "token_refused" || stop.0 == "no_access" => {
            return Err(stop.into());
        }
        None if !admin => return Err(Stop("ask_admin").into()),
        _ => {
            let url = plex::find(chosen.addresses(), &chosen.machine_id).await?;
            answers(&url, held, chosen).await?;
            Some(url)
        }
    };
    let mut tx = pool.begin().await?;
    if !lock_account(&mut tx, account).await? {
        return Err(Stop("no_access").into());
    }
    // Under the lock, so that a disconnect cannot come between this and the write.
    if sign_in_gone(sign_in) {
        return Ok(());
    }
    let server_id =
        match (known, found) {
            (Some((id, _)), None) => id,
            (Some((id, _)), Some(url)) => {
                sqlx::query("UPDATE service_servers SET url=$2 WHERE id=$1")
                    .bind(id)
                    .bind(&url)
                    .execute(&mut *tx)
                    .await?;
                db::audit(
                    &mut tx,
                    Some(account),
                    "service_server.changed",
                    format!("{id} {url}"),
                )
                .await?;
                id
            }
            (None, Some(url)) => {
                let added: Option<Uuid> = sqlx::query_scalar(
                "INSERT INTO service_servers(service,url,machine_id,name) VALUES('plex',$1,$2,$3)
                 ON CONFLICT(service,machine_id) DO NOTHING RETURNING id",
            )
            .bind(&url)
            .bind(&chosen.machine_id)
            .bind(chosen.name.chars().filter(|c| !c.is_control()).take(160).collect::<String>())
            .fetch_optional(&mut *tx)
            .await?;
                match added {
                    Some(id) => {
                        db::audit(
                            &mut tx,
                            Some(account),
                            "service_server.added",
                            format!("{id} {url}"),
                        )
                        .await?;
                        id
                    }
                    None => {
                        sqlx::query_scalar(
                            "SELECT id FROM service_servers WHERE service='plex' AND machine_id=$1",
                        )
                        .bind(&chosen.machine_id)
                        .fetch_one(&mut *tx)
                        .await?
                    }
                }
            }
            (None, None) => return Err(Stop("server_unreachable").into()),
        };
    // Another person or another server: the links would point at other lists.
    sqlx::query(
        "DELETE FROM service_connections WHERE account_id=$1 AND service='plex'
           AND (remote_user IS DISTINCT FROM $2 OR server_id IS DISTINCT FROM $3)",
    )
    .bind(account)
    .bind(&held.user.id)
    .bind(server_id)
    .execute(&mut *tx)
    .await?;
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM service_connections WHERE account_id=$1 AND service='plex'",
    )
    .bind(account)
    .fetch_optional(&mut *tx)
    .await?;
    let id = existing.unwrap_or_else(Uuid::now_v7);
    let sealed = smb::seal(&scope(id), chosen.token.bytes(), "service token")?;
    sqlx::query(
        "INSERT INTO service_connections
            (id,account_id,service,server_id,remote_user,remote_name,secret,secret_scheme)
         VALUES($1,$2,'plex',$3,$4,$5,$6,$7)
         ON CONFLICT(account_id,service) DO UPDATE SET remote_name=excluded.remote_name,
            secret=excluded.secret,secret_scheme=excluded.secret_scheme,
            connected_at=now(),checked_at=NULL,error=NULL",
    )
    .bind(id)
    .bind(account)
    .bind(server_id)
    .bind(&held.user.id)
    .bind(&held.user.name)
    .bind(sealed)
    .bind(smb::SCHEME)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Forget a waiting sign-in, so that it cannot connect after a disconnect.
fn forget_sign_ins(account: Uuid) {
    sign_ins().retain(|_, waiting| waiting.account != account);
}
