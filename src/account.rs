use std::io::{self, BufRead};

use anyhow::{Context, Result, ensure};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use clap::Subcommand;
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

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
    /// Make an existing user an administrator and revoke old sessions.
    Promote { name: String },
    /// Change the password and revoke every session for this account.
    Password {
        name: String,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Allow read and playback access to one library.
    Grant { name: String, library: String },
    /// Remove access immediately, including outstanding file tickets.
    Revoke { name: String, library: String },
    /// Disable sign-in and revoke all sessions.
    Disable { name: String },
    /// Allow sign-in again.
    Enable { name: String },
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

pub fn validate_new_password(password: &str) -> Result<()> {
    ensure!(
        password.len() >= 12,
        "Password is too short. Use at least 12 UTF-8 bytes."
    );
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
        rpassword::prompt_password("New password (12–1024 UTF-8 bytes): ")?
    };
    validate_new_password(&password)?;
    hash(&password)
}

pub async fn command(pool: &PgPool, action: Command) -> Result<()> {
    let mut tx = pool.begin().await?;
    match action {
        Command::List => {
            let rows: Vec<serde_json::Value>=sqlx::query_scalar(
                "SELECT jsonb_build_object('id',a.id,'username',a.username,'enabled',a.enabled,'admin',a.is_admin,
                'libraries',coalesce(jsonb_agg(l.name ORDER BY l.name) FILTER(WHERE l.id IS NOT NULL),'[]'))
                FROM account a LEFT JOIN library_access g ON g.account_id=a.id LEFT JOIN library l ON g.library_id=l.id
                GROUP BY a.id ORDER BY username").fetch_all(&mut *tx).await?;
            crate::cli::json(&rows)?;
        }
        Command::Add {
            name,
            admin,
            password_stdin,
        } => {
            ensure!(
                !name.trim().is_empty() && name.trim() == name,
                "invalid user name"
            );
            sqlx::query("INSERT INTO account(username,password_hash,is_admin) VALUES ($1,$2,$3)")
                .bind(name)
                .bind(read_hash(password_stdin)?)
                .bind(admin)
                .execute(&mut *tx)
                .await?;
        }
        Command::Promote { name } => {
            let user: Uuid = sqlx::query_scalar(
                "UPDATE account SET is_admin=true WHERE username=$1 AND enabled RETURNING id",
            )
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?
            .context("unknown or disabled account")?;
            sqlx::query("DELETE FROM login_session WHERE account_id=$1")
                .bind(user)
                .execute(&mut *tx)
                .await?;
        }
        Command::Password {
            name,
            password_stdin,
        } => {
            let id: Uuid = sqlx::query_scalar(
                "UPDATE account SET password_hash=$2 WHERE username=$1 RETURNING id",
            )
            .bind(name)
            .bind(read_hash(password_stdin)?)
            .fetch_optional(&mut *tx)
            .await?
            .context("unknown user")?;
            sqlx::query("DELETE FROM login_session WHERE account_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        Command::Enable { ref name } | Command::Disable { ref name } => {
            let enabled = matches!(action, Command::Enable { .. });
            if !enabled {
                let admins:Vec<String>=sqlx::query_scalar("SELECT username FROM account WHERE is_admin AND enabled ORDER BY id FOR UPDATE")
                    .fetch_all(&mut *tx).await?;
                ensure!(
                    admins.len() != 1 || admins[0] != *name,
                    "cannot disable the last administrator"
                );
            }
            let id: Uuid =
                sqlx::query_scalar("UPDATE account SET enabled=$2 WHERE username=$1 RETURNING id")
                    .bind(name)
                    .bind(enabled)
                    .fetch_optional(&mut *tx)
                    .await?
                    .context("unknown user")?;
            if !enabled {
                sqlx::query("DELETE FROM login_session WHERE account_id=$1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        Command::Grant {
            ref name,
            ref library,
        }
        | Command::Revoke {
            ref name,
            ref library,
        } => {
            let (user, library): (Uuid, Uuid) = sqlx::query_as(
                "SELECT a.id,l.id FROM account a, library l WHERE a.username=$1 AND l.name=$2",
            )
            .bind(name)
            .bind(library)
            .fetch_optional(&mut *tx)
            .await?
            .context("unknown user or library")?;
            if matches!(action, Command::Grant { .. }) {
                sqlx::query("INSERT INTO library_access VALUES ($1,$2) ON CONFLICT DO NOTHING")
                    .bind(user)
                    .bind(library)
                    .execute(&mut *tx)
                    .await?;
            } else {
                sqlx::query("DELETE FROM library_access WHERE account_id=$1 AND library_id=$2")
                    .bind(user)
                    .bind(library)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM file_ticket t USING login_session s, library_file f
                    WHERE s.digest=t.session_digest AND s.account_id=$1 AND f.id=t.file_id AND f.library_id=$2")
                    .bind(user).bind(library).execute(&mut *tx).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

pub fn token() -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn digest(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub async fn login(
    pool: &PgPool,
    name: &str,
    password: String,
    client_name: Option<String>,
) -> Result<Option<String>> {
    if name.len() > 400 || password.len() > MAX_PASSWORD_BYTES {
        return Ok(None);
    }
    let stored: Option<(Uuid, String)> =
        sqlx::query_as("SELECT id,password_hash FROM account WHERE username=$1 AND enabled")
            .bind(name)
            .fetch_optional(pool)
            .await?;
    let credentials = tokio::task::spawn_blocking(move || {
        let Some((id, encoded)) = stored else {
            let _ = hash(&password);
            return None;
        };
        let parsed = PasswordHash::new(&encoded).ok()?;
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .ok()?;
        Some((id, encoded))
    })
    .await?;
    let Some((id, encoded)) = credentials else {
        return Ok(None);
    };
    let token = token();
    let result = sqlx::query(
        "INSERT INTO login_session(digest,account_id,client_name)
        SELECT $1,id,$4 FROM account WHERE id=$2 AND password_hash=$3 AND enabled FOR SHARE",
    )
    .bind(digest(&token))
    .bind(id)
    .bind(encoded)
    .bind(client_name)
    .execute(pool)
    .await?;
    Ok((result.rows_affected() == 1).then_some(token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_passwords_use_utf8_byte_limits() {
        let short = validate_new_password(&"a".repeat(11)).unwrap_err();
        assert!(short.to_string().contains("too short"));
        assert!(validate_new_password(&"ø".repeat(6)).is_ok());
        assert!(validate_new_password(&"ø".repeat(512)).is_ok());
        let long = validate_new_password(&"a".repeat(1025)).unwrap_err();
        assert!(long.to_string().contains("too long"));
    }
}
