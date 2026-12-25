//! The servers that an administrator added, the sign-in of an account by PIN and
//! its connection.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, TimeDelta, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{Stop, plex};
use crate::smb;

pub(crate) const PLEX: &str = "plex";
/// The server-wide `config` key that names this server to plex.tv. It is random.
const CLIENT_ID: &str = "plex_client_identifier";
/// How long a person has to allow Heya.
const SIGN_IN: Duration = Duration::from_secs(10 * 60);
const ASK_EVERY: Duration = Duration::from_secs(2);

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
    remote_name: Option<String>,
    connected_at: DateTime<Utc>,
    checked_at: Option<DateTime<Utc>>,
    /// Why the server could not be read the last time.
    error: Option<String>,
}

pub(crate) async fn connection(pool: &PgPool, account: Uuid) -> sqlx::Result<Option<Connection>> {
    sqlx::query_as(
        "SELECT server_id,remote_name,connected_at,checked_at,error FROM service_connections
         WHERE account_id=$1 AND service='plex'",
    )
    .bind(account)
    .fetch_optional(pool)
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

// The sign-in by PIN.

#[derive(Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ServiceSignInState")]
pub(crate) enum SignInState {
    Waiting,
    Done,
    Expired,
    Failed,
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
    error: Option<&'static str>,
}

/// The sign-ins of this run of the server, by ID, with the account of each.
static SIGN_INS: LazyLock<Mutex<HashMap<Uuid, (Uuid, SignIn)>>> = LazyLock::new(Default::default);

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

fn sign_ins() -> std::sync::MutexGuard<'static, HashMap<Uuid, (Uuid, SignIn)>> {
    SIGN_INS.lock().unwrap_or_else(|error| error.into_inner())
}

/// A sign-in of this account. Another account's is not found.
pub(crate) fn sign_in(account: Uuid, id: Uuid) -> Option<SignIn> {
    sign_ins()
        .get(&id)
        .filter(|(owner, _)| *owner == account)
        .map(|(_, sign_in)| sign_in.clone())
}

pub(crate) async fn start_sign_in(
    pool: &PgPool,
    account: Uuid,
    server_id: Uuid,
) -> anyhow::Result<SignIn> {
    let server = server(pool, server_id).await?;
    if !may_ask(account) {
        return Err(Stop("too_soon").into());
    }
    let client_id = client_id(pool).await?;
    let pin = plex::pin(&client_id).await?;
    let sign_in = SignIn {
        id: Uuid::new_v4(),
        code: pin.code,
        url: pin.url,
        expires_at: Utc::now() + TimeDelta::from_std(SIGN_IN)?,
        state: SignInState::Waiting,
        error: None,
    };
    {
        let mut all = sign_ins();
        // One sign-in waits for each account, and old ones are forgotten.
        all.retain(|_, (owner, old)| *owner != account && old.expires_at > Utc::now());
        all.insert(sign_in.id, (account, sign_in.clone()));
    }
    let (pool, id) = (pool.clone(), sign_in.id);
    tokio::spawn(async move {
        let end = Instant::now() + SIGN_IN;
        let (state, error) = loop {
            tokio::time::sleep(ASK_EVERY).await;
            // A newer sign-in or a disconnect ends this one.
            if sign_in_gone(id) {
                return;
            }
            if Instant::now() >= end {
                break (SignInState::Expired, None);
            }
            match plex::pin_token(&client_id, &pin.id).await {
                Ok(None) => {}
                // Keep asking while plex.tv cannot be read.
                Err(Stop("service_unavailable")) => {}
                Err(Stop("remote_missing")) => break (SignInState::Expired, None),
                Err(stop) => break (SignInState::Failed, Some(stop.0)),
                Ok(Some(token)) => {
                    match finish(&pool, account, id, server.id, &client_id, &token).await {
                        Ok(()) => break (SignInState::Done, None),
                        Err(error) => {
                            let code = error.downcast_ref::<Stop>().map(|stop| stop.0);
                            if code.is_none() {
                                tracing::warn!("could not store a Plex connection");
                            }
                            break (SignInState::Failed, Some(code.unwrap_or("failed")));
                        }
                    }
                }
            }
        };
        if let Some((_, sign_in)) = sign_ins().get_mut(&id) {
            sign_in.state = state;
            sign_in.error = error;
        }
    });
    Ok(sign_in)
}

fn sign_in_gone(id: Uuid) -> bool {
    !sign_ins().contains_key(&id)
}

/// Take the token of the chosen server and forget the token of the account.
async fn finish(
    pool: &PgPool,
    account: Uuid,
    sign_in: Uuid,
    server_id: Uuid,
    client_id: &str,
    account_token: &plex::Secret,
) -> anyhow::Result<()> {
    // The address may have changed since the sign-in began.
    let server = server(pool, server_id).await?;
    let user = plex::user(client_id, account_token).await?;
    let token = plex::server_token(client_id, account_token, &server.machine_id).await?;
    // The server must answer to it, and must be the machine that was added.
    let opened = plex::Server::open(
        &server.url,
        &server.machine_id,
        client_id,
        plex::Secret::new(std::str::from_utf8(token.bytes())?).ok_or(Stop("token_refused"))?,
    )
    .await?;
    opened.playlists().await?;
    let mut tx = pool.begin().await?;
    if !lock_account(&mut tx, account).await? {
        return Err(Stop("no_access").into());
    }
    // Under the lock, so that a disconnect cannot come between this and the write.
    if sign_in_gone(sign_in) {
        return Ok(());
    }
    // Another person or another server: the links would point at other lists.
    sqlx::query(
        "DELETE FROM service_connections WHERE account_id=$1 AND service='plex'
           AND (remote_user IS DISTINCT FROM $2 OR server_id IS DISTINCT FROM $3)",
    )
    .bind(account)
    .bind(&user.id)
    .bind(server.id)
    .execute(&mut *tx)
    .await?;
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM service_connections WHERE account_id=$1 AND service='plex'",
    )
    .bind(account)
    .fetch_optional(&mut *tx)
    .await?;
    let id = existing.unwrap_or_else(Uuid::now_v7);
    let sealed = smb::seal(&scope(id), token.bytes(), "service token")?;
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
    .bind(server.id)
    .bind(&user.id)
    .bind(&user.name)
    .bind(sealed)
    .bind(smb::SCHEME)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Forget a waiting sign-in, so that it cannot connect after a disconnect.
fn forget_sign_ins(account: Uuid) {
    sign_ins().retain(|_, (owner, _)| *owner != account);
}
