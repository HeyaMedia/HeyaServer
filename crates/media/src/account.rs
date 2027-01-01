use std::{
    collections::BTreeMap,
    io::{self, BufRead},
    sync::{Mutex, PoisonError},
};

use anyhow::{Context, Result, ensure};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use clap::Subcommand;
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::db::By;

pub mod jellyfin;
pub mod subsonic;
pub mod two_step;

/// Decode form values once for both sign-in and age checks.
pub fn form(text: &str) -> impl Iterator<Item = (String, String)> + '_ {
    let decode = |text: &str| {
        percent_encoding::percent_decode_str(&text.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned()
    };
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(move |pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(name), decode(value))
        })
}

#[derive(Subcommand)]
pub enum Command {
    /// Create an account with no library access. Read the password without echo.
    Add {
        name: String,
        /// Allow this account to manage the server. Media access is separate.
        #[arg(long)]
        admin: bool,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Make an existing user an administrator and revoke old sessions and API tokens.
    Promote {
        name: String,
        /// Also lift the account's limits, which an administrator cannot have.
        #[arg(long)]
        clear_limits: bool,
    },
    /// Change the password and revoke every session and API token for this account.
    Password {
        name: String,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Allow read and playback access to one library.
    Grant { name: String, library: String },
    /// Remove access immediately, including outstanding file tickets. The
    /// account stops getting new libraries by itself.
    Revoke { name: String, library: String },
    /// Disable sign-in and revoke all sessions and API tokens.
    Disable { name: String },
    /// Allow sign-in again.
    Enable { name: String },
    /// Turn off two-step sign-in for an account that is locked out.
    DisableTwoStep { name: String },
    /// Show accounts and their library grants.
    List,
}

pub fn hash(password: &str) -> Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))
        .map(|s| s.to_string())
        .map_err(|_| anyhow::anyhow!("could not hash password"))
}

const MAX_PASSWORD_BYTES: usize = 1024;

/// What [`valid_username`] asks for, for those who type a name.
pub const USERNAME_RULE: &str =
    "A name has 1 to 100 characters, no spaces at the ends and no control characters.";

/// The rule for the name of a new account.
pub fn valid_username(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= 100
        && !name.chars().any(char::is_control)
}

pub fn validate_new_password(password: &str) -> Result<()> {
    ensure!(!password.is_empty(), "Enter a password.");
    ensure!(
        password.len() <= MAX_PASSWORD_BYTES,
        "Password is too long. Use at most {MAX_PASSWORD_BYTES} UTF-8 bytes."
    );
    Ok(())
}

fn read_hash(stdin: bool) -> Result<String> {
    let password = if stdin {
        io::stdin()
            .lock()
            .lines()
            .next()
            .context("missing password")??
    } else {
        rpassword::prompt_password("New password: ")?
    };
    validate_new_password(&password)?;
    hash(&password)
}

/// A single session may be scoped to its owner. Only administrators and the
/// local CLI may revoke another account's session.
pub enum Revoke {
    /// Every sign-in and API token of the account.
    All(Uuid),
    /// One sign-in or API token.
    One { id: Uuid, owner: Option<Uuid> },
    /// One sign-in of this account. An API token does not match.
    SignIn { id: Uuid, user: Uuid },
    /// One live API token of this account. A sign-in does not match.
    Token { id: Uuid, user: Uuid },
    /// Every sign-in of the account except the one in use, and the API tokens
    /// only when `tokens` is set.
    Others {
        user: Uuid,
        keep: Uuid,
        tokens: bool,
    },
}

pub async fn revoke<'e>(db: impl sqlx::PgExecutor<'e>, target: Revoke) -> sqlx::Result<i64> {
    // `token` limits the match to API tokens (true) or sign-ins (false).
    let (owner, session, keep, token) = match target {
        Revoke::All(user) => (Some(user), None, None, None),
        Revoke::One { id, owner } => (owner, Some(id), None, None),
        Revoke::SignIn { id, user } => (Some(user), Some(id), None, Some(false)),
        Revoke::Token { id, user } => (Some(user), Some(id), None, Some(true)),
        Revoke::Others { user, keep, tokens } => {
            (Some(user), None, Some(keep), (!tokens).then_some(false))
        }
    };
    sqlx::query_scalar(
        "WITH revoked AS (
             UPDATE account_sessions SET revoked_at=clock_timestamp()
             WHERE ($1::uuid IS NULL OR account_id=$1) AND ($2::uuid IS NULL OR id=$2)
               AND ($3::uuid IS NULL OR id<>$3) AND revoked_at IS NULL
               AND ($4::boolean IS NULL OR api_token=$4)
               AND ($4::boolean IS NOT TRUE OR expires_at>clock_timestamp()) RETURNING id
         ), discarded AS (
             DELETE FROM playbacks p USING revoked r WHERE p.account_session_id=r.id
         ) SELECT count(*) FROM revoked",
    )
    .bind(owner)
    .bind(session)
    .bind(keep)
    .bind(token)
    .fetch_one(db)
    .await
}

/// List what a command did to an account. The activity list shows the
/// account's name and that the command line did it.
async fn record(
    conn: &mut sqlx::PgConnection,
    name: &str,
    action: &'static str,
    account: Uuid,
) -> sqlx::Result<()> {
    crate::db::audit_by(conn, By::CommandLine(name), action, "user", account).await
}

pub async fn command(pool: &PgPool, action: Command) -> Result<()> {
    let mut tx = pool.begin().await?;
    match action {
        Command::List => {
            #[derive(sqlx::FromRow, serde::Serialize)]
            struct User {
                id: Uuid,
                username: String,
                enabled: bool,
                admin: bool,
                libraries: Vec<String>,
            }
            let rows = sqlx::query_as::<_, User>(
                "SELECT a.id, a.username, NOT a.disabled AS enabled, a.is_admin AS admin,
                        ARRAY(SELECT l.name FROM library_access g
                              JOIN libraries l ON l.id = g.library_id
                              WHERE g.account_id = a.id AND l.removed_at IS NULL
                              ORDER BY l.name) AS libraries
                 FROM accounts a ORDER BY username",
            )
            .fetch_all(&mut *tx)
            .await?;
            crate::json(&rows)?;
        }
        Command::Add {
            name,
            admin,
            password_stdin,
        } => {
            ensure!(valid_username(&name), USERNAME_RULE);
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(username,password_hash,is_admin) VALUES ($1,$2,$3) RETURNING id",
            )
            .bind(&name)
            .bind(read_hash(password_stdin)?)
            .bind(admin)
            .fetch_one(&mut *tx)
            .await?;
            record(&mut tx, &name, "user.created", id).await?;
        }
        Command::Promote { name, clear_limits } => {
            let user: Uuid = sqlx::query_scalar(
                "SELECT id FROM accounts WHERE username=$1 AND NOT disabled FOR UPDATE",
            )
            .bind(&name)
            .fetch_optional(&mut *tx)
            .await?
            .context("unknown or disabled account")?;
            if crate::rights::has_limits(&mut tx, user).await? {
                ensure!(
                    clear_limits,
                    "the account has limits, which an administrator cannot have; add --clear-limits to lift them"
                );
                crate::rights::clear_limits(&mut tx, user).await?;
                record(&mut tx, &name, "user.limits", user).await?;
            }
            sqlx::query("UPDATE accounts SET is_admin=true WHERE id=$1")
                .bind(user)
                .execute(&mut *tx)
                .await?;
            revoke(&mut *tx, Revoke::All(user)).await?;
            record(&mut tx, &name, "user.role", user).await?;
        }
        Command::Password {
            name,
            password_stdin,
        } => {
            let id: Uuid = sqlx::query_scalar(
                "UPDATE accounts SET password_hash=$2 WHERE username=$1 RETURNING id",
            )
            .bind(&name)
            .bind(read_hash(password_stdin)?)
            .fetch_optional(&mut *tx)
            .await?
            .context("unknown user")?;
            revoke(&mut *tx, Revoke::All(id)).await?;
            record(&mut tx, &name, "user.password", id).await?;
        }
        Command::DisableTwoStep { name } => {
            let id: Uuid =
                sqlx::query_scalar("SELECT id FROM accounts WHERE username=$1 FOR UPDATE")
                    .bind(&name)
                    .fetch_optional(&mut *tx)
                    .await?
                    .context("unknown user")?;
            if two_step::remove(&mut tx, id).await? {
                record(&mut tx, &name, "user.two_step_off", id).await?;
            }
        }
        Command::Enable { ref name } | Command::Disable { ref name } => {
            let enabled = matches!(action, Command::Enable { .. });
            if !enabled {
                let admins = crate::rights::lock_administrators(&mut tx).await?;
                let leaving: Option<Uuid> =
                    sqlx::query_scalar("SELECT id FROM accounts WHERE username=$1")
                        .bind(name)
                        .fetch_optional(&mut *tx)
                        .await?;
                ensure!(
                    leaving.is_none_or(|id| crate::rights::keeps_an_administrator(&admins, id)),
                    "cannot disable the last administrator"
                );
            }
            let id: Uuid = sqlx::query_scalar(
                "UPDATE accounts SET disabled=NOT $2 WHERE username=$1 RETURNING id",
            )
            .bind(name)
            .bind(enabled)
            .fetch_optional(&mut *tx)
            .await?
            .context("unknown user")?;
            if !enabled {
                revoke(&mut *tx, Revoke::All(id)).await?;
            }
            record(&mut tx, name, "user.status", id).await?;
        }
        Command::Grant {
            ref name,
            ref library,
        }
        | Command::Revoke {
            ref name,
            ref library,
        } => {
            crate::rights::lock_library_grants(&mut tx).await?;
            let (user, library): (Uuid, Uuid) = sqlx::query_as(
                "SELECT a.id,l.id FROM accounts a, libraries l
                 WHERE a.username=$1 AND l.name=$2 AND l.removed_at IS NULL
                 FOR UPDATE OF a FOR SHARE OF l",
            )
            .bind(name)
            .bind(library)
            .fetch_optional(&mut *tx)
            .await?
            .context("unknown user or library")?;
            if matches!(action, Command::Grant { .. }) {
                sqlx::query("INSERT INTO library_access(account_id,library_id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
                    .bind(user)
                    .bind(library)
                    .execute(&mut *tx)
                    .await?;
            } else {
                // Taking one library away ends "all libraries".
                crate::rights::set_all_libraries(&mut tx, user, false).await?;
                sqlx::query("DELETE FROM library_access WHERE account_id=$1 AND library_id=$2")
                    .bind(user)
                    .bind(library)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "DELETE FROM playbacks p USING library_files f, library_paths l
                     WHERE p.account_id=$1 AND f.id=p.file_id AND l.id=f.library_path_id
                       AND l.library_id=$2",
                )
                .bind(user)
                .bind(library)
                .execute(&mut *tx)
                .await?;
            }
            record(&mut tx, name, "user.grants", user).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Whether an administrator still has the password that everybody would try
/// first: `admin` or the username.
pub async fn guessable_admin(pool: &PgPool) -> Result<bool> {
    // One look at a password takes much work, so its answer is kept.
    static KNOWN: Mutex<BTreeMap<String, bool>> = Mutex::new(BTreeMap::new());
    let admins: Vec<(String, String)> = sqlx::query_as(
        "SELECT username,password_hash FROM accounts WHERE is_admin AND NOT disabled",
    )
    .fetch_all(pool)
    .await?;
    let guessed = tokio::task::spawn_blocking(move || {
        let known = std::mem::take(&mut *KNOWN.lock().unwrap_or_else(PoisonError::into_inner));
        let now: BTreeMap<String, bool> = admins
            .into_iter()
            .map(|(name, encoded)| {
                let guessed = known.get(&encoded).copied().unwrap_or_else(|| {
                    PasswordHash::new(&encoded).is_ok_and(|parsed| {
                        ["admin", name.as_str()].iter().any(|guess| {
                            Argon2::default()
                                .verify_password(guess.as_bytes(), &parsed)
                                .is_ok()
                        })
                    })
                });
                (encoded, guessed)
            })
            .collect();
        let guessed = now.values().any(|guessed| *guessed);
        *KNOWN.lock().unwrap_or_else(PoisonError::into_inner) = now;
        guessed
    });
    Ok(guessed.await?)
}

/// Change an account's own password and end its other sign-ins, and its API
/// tokens if asked. `false` when the current password is wrong or the account
/// changed during the request.
pub async fn change_password(
    pool: &PgPool,
    user: Uuid,
    session: Uuid,
    current: String,
    new: String,
    revoke_api_tokens: bool,
) -> Result<bool> {
    if current.len() > MAX_PASSWORD_BYTES {
        return Ok(false);
    }
    let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(user)
        .fetch_one(pool)
        .await?;
    let previous = stored.clone();
    let replacement = tokio::task::spawn_blocking(move || {
        let verified = PasswordHash::new(&previous).is_ok_and(|parsed| {
            Argon2::default()
                .verify_password(current.as_bytes(), &parsed)
                .is_ok()
        });
        verified.then(|| hash(&new)).transpose()
    })
    .await??;
    let Some(replacement) = replacement else {
        return Ok(false);
    };
    let mut tx = pool.begin().await?;
    let changed = sqlx::query(
        "UPDATE accounts SET password_hash=$3
         WHERE id=$1 AND password_hash=$2 AND NOT disabled",
    )
    .bind(user)
    .bind(stored)
    .bind(replacement)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() == 0 {
        return Ok(false);
    }
    revoke(
        &mut *tx,
        Revoke::Others {
            user,
            keep: session,
            tokens: revoke_api_tokens,
        },
    )
    .await?;
    crate::db::audit(&mut tx, Some(user), "account.password_changed", user).await?;
    tx.commit().await?;
    Ok(true)
}

pub fn token() -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn digest(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// A compatible API that a sign-in belongs to. Such a sign-in opens the routes
/// of that API only.
#[derive(Clone, Copy, Debug)]
pub enum App {
    Jellyfin,
    Subsonic,
}

impl App {
    /// The length of a token that a sign-in gives, in hexadecimal digits.
    pub const TOKEN_DIGITS: usize = 32;

    fn name(self) -> &'static str {
        match self {
            Self::Jellyfin => "jellyfin",
            Self::Subsonic => "subsonic",
        }
    }

    fn token(self) -> String {
        let mut bytes = [0; Self::TOKEN_DIGITS / 2];
        OsRng.fill_bytes(&mut bytes);
        hex::encode(bytes)
    }

    /// What is stored for a token. The prefix makes it differ from [`digest`],
    /// so no query for one kind of token can find the other.
    pub fn digest(self, token: &str) -> Vec<u8> {
        digest(&format!("heya.{}:{token}", self.name()))
    }
}

/// End the older sign-ins that an app left behind on one device, and cap total
/// active Jellyfin sign-ins per account so unauthenticated tag scans stay small.
const MAX_JELLYFIN_SESSIONS: i64 = 32;

async fn end_left_behind(
    conn: &mut sqlx::PgConnection,
    account: Uuid,
    app: App,
    device: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "WITH old AS (
             SELECT id FROM account_sessions
             WHERE account_id=$1 AND app=$2 AND device_name IS NOT DISTINCT FROM $3
               AND revoked_at IS NULL AND expires_at>now()
             ORDER BY last_seen_at DESC, id DESC OFFSET 10
         ), revoked AS (
             UPDATE account_sessions s SET revoked_at=clock_timestamp() FROM old
             WHERE s.id=old.id AND s.last_seen_at<now()-interval '7 days' RETURNING s.id
         ) DELETE FROM playbacks p USING revoked r WHERE p.account_session_id=r.id",
    )
    .bind(account)
    .bind(app.name())
    .bind(device)
    .execute(&mut *conn)
    .await?;
    if matches!(app, App::Jellyfin) {
        sqlx::query(
            "WITH excess AS (
                 SELECT id FROM account_sessions
                 WHERE account_id=$1 AND app='jellyfin'
                   AND revoked_at IS NULL AND expires_at>now()
                 ORDER BY last_seen_at DESC, id DESC OFFSET $2
             ), revoked AS (
                 UPDATE account_sessions s SET revoked_at=clock_timestamp() FROM excess
                 WHERE s.id=excess.id RETURNING s.id
             ) DELETE FROM playbacks p USING revoked r WHERE p.account_session_id=r.id",
        )
        .bind(account)
        .bind(MAX_JELLYFIN_SESSIONS)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub enum Login {
    SignedIn(String),
    WrongPassword { known_account: bool },
    CodeRequired,
    WrongCode,
    CodeLimited,
}

fn verifies(encoded: &str, password: &str) -> bool {
    password.len() <= MAX_PASSWORD_BYTES
        && PasswordHash::new(encoded).is_ok_and(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
}

/// Read and check the password before taking a lock. A caller that changes
/// credentials checks this hash again under the account lock.
pub async fn checked_password(
    pool: &PgPool,
    account: Uuid,
    password: String,
) -> Result<Option<String>> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Ok(None);
    }
    let encoded: Option<String> =
        sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1 AND NOT disabled")
            .bind(account)
            .fetch_optional(pool)
            .await?;
    Ok(
        tokio::task::spawn_blocking(move || encoded.filter(|hash| verifies(hash, &password)))
            .await?,
    )
}

pub async fn login(
    pool: &PgPool,
    name: &str,
    password: String,
    code: Option<String>,
    client_name: Option<String>,
    app: Option<App>,
) -> Result<Login> {
    let jellyfin = matches!(app, Some(App::Jellyfin));
    let extra = if jellyfin { 6 } else { 0 };
    if name.len() > 400 || password.len() > MAX_PASSWORD_BYTES + extra {
        return Ok(Login::WrongPassword {
            known_account: false,
        });
    }
    let stored: Option<(Uuid, String, bool)> = sqlx::query_as(
        "SELECT a.id,a.password_hash,t.enabled_at IS NOT NULL FROM accounts a
         LEFT JOIN account_two_step t ON t.account_id=a.id WHERE a.username=$1 AND NOT a.disabled",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    let known_account = stored.is_some();
    let credentials = tokio::task::spawn_blocking(move || {
        let appended = jellyfin
            .then(|| password.len().checked_sub(6))
            .flatten()
            .and_then(|split| password.split_at_checked(split))
            .filter(|(_, suffix)| suffix.bytes().all(|byte| byte.is_ascii_digit()));
        let Some((id, encoded, enabled)) = stored else {
            if let Some((prefix, _)) = appended {
                let _ = hash(prefix);
            }
            if password.len() <= MAX_PASSWORD_BYTES {
                let _ = hash(&password);
            }
            return None;
        };
        if let Some((prefix, suffix)) = appended
            && verifies(&encoded, prefix)
            && enabled
        {
            return Some((id, encoded, enabled, Some(suffix.to_owned())));
        }
        verifies(&encoded, &password).then_some((id, encoded, enabled, code))
    })
    .await?;
    let Some((id, encoded, enabled, code)) = credentials else {
        return Ok(Login::WrongPassword { known_account });
    };
    let mut tx = pool.begin().await?;
    let account: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM accounts WHERE id=$1 AND password_hash=$2 AND username=$3
         AND NOT disabled FOR SHARE",
    )
    .bind(id)
    .bind(&encoded)
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?;
    if account.is_none() {
        return Ok(Login::WrongPassword { known_account });
    }
    let factor = two_step::Factor::load(&mut tx, id, false).await?;
    if jellyfin && enabled != factor.is_some() {
        return Ok(Login::WrongPassword { known_account });
    }
    if let Some(factor) = factor {
        let Some(code) = code else {
            return Ok(Login::CodeRequired);
        };
        match factor.check(&mut tx, id, &code, !jellyfin).await? {
            two_step::Code::Accepted => {}
            two_step::Code::Wrong => {
                tx.commit().await?;
                return Ok(Login::WrongCode);
            }
            two_step::Code::Limited => return Ok(Login::CodeLimited),
        }
    }
    let (token, hash) = match app {
        Some(app) => {
            let token = app.token();
            let hash = app.digest(&token);
            (token, hash)
        }
        None => {
            let token = token();
            let hash = digest(&token);
            (token, hash)
        }
    };
    // A television is used rarely, and typing a password there is tedious.
    sqlx::query(
        "INSERT INTO account_sessions(token_hash,account_id,device_name,app,expires_at)
         VALUES ($1,$2,$3,$4,now()+CASE WHEN $4::text IS NULL THEN interval '30 days'
             ELSE interval '90 days' END)",
    )
    .bind(hash)
    .bind(id)
    .bind(&client_name)
    .bind(app.map(App::name))
    .execute(&mut *tx)
    .await?;
    if let Some(app) = app {
        end_left_behind(&mut tx, id, app, client_name.as_deref()).await?;
    }
    tell_of_sign_in(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Login::SignedIn(token))
}

/// Sign an app in without a password, because `by`, a sign-in of the same
/// account, allowed it. None when that sign-in has ended meanwhile.
pub async fn admit(
    pool: &PgPool,
    account: Uuid,
    by: Uuid,
    app: App,
    client_name: Option<String>,
) -> sqlx::Result<Option<String>> {
    let token = app.token();
    let mut tx = pool.begin().await?;
    let added = sqlx::query(
        "INSERT INTO account_sessions(token_hash,account_id,device_name,app,expires_at)
         SELECT $1,a.id,$4,$5,now()+interval '90 days'
         FROM accounts a JOIN account_sessions s ON s.account_id=a.id
         WHERE a.id=$2 AND NOT a.disabled AND s.id=$3 AND s.revoked_at IS NULL
           AND s.expires_at>now() FOR SHARE",
    )
    .bind(app.digest(&token))
    .bind(account)
    .bind(by)
    .bind(&client_name)
    .bind(app.name())
    .execute(&mut *tx)
    .await?;
    end_left_behind(&mut tx, account, app, client_name.as_deref()).await?;
    let added = added.rows_affected() == 1;
    if added {
        tell_of_sign_in(&mut tx, account).await?;
    }
    tx.commit().await?;
    Ok(added.then_some(token))
}

/// Let the open clients of the account and of administrators read the list of
/// sign-ins again.
async fn tell_of_sign_in(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<()> {
    crate::http::note_change(&mut *conn, Some(account), "/v1/sessions").await?;
    crate::http::note_change(conn, None, "/v1/admin/sessions").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_passwords_use_utf8_byte_limits() {
        assert!(validate_new_password("").is_err());
        assert!(validate_new_password("ø").is_ok());
        assert!(validate_new_password(&"ø".repeat(512)).is_ok());
        let long = validate_new_password(&"a".repeat(1025)).unwrap_err();
        assert!(long.to_string().contains("too long"));
    }
}
