//! An import is a row in `account_imports`, run by the web process. The row
//! keeps the place and the counts, and they are saved in the same transaction
//! as the plays of a page: a server that stops and starts goes on where it
//! stood. A session lock on the run's ID allows one runner at a time.
use super::*;
use sqlx::{Connection as _, PgConnection};
use std::collections::HashSet;
use tokio_util::sync::CancellationToken;

/// Starts without any progress, after which an import is given up, so that one
/// that brings the server down does not do so for ever.
pub const STARTS: i32 = 5;
/// The pause after a failed try, by the number of tries without progress.
const PAUSES: [u64; 4] = [5, 60, 300, 900];

/// The pause after this many tries without progress.
pub fn pause(tries: i32) -> Duration {
    Duration::from_secs(PAUSES[(tries.max(1) as usize - 1).min(PAUSES.len() - 1)])
}
/// How long a stopping server waits for its runs to let go.
const LET_GO: Duration = Duration::from_millis(1500);
/// How often the running rows without a runner here are tried again.
const RETRY: Duration = Duration::from_secs(5);
/// The names of the rows.
const SOURCES: [(&str, &str); 2] = [("listenbrainz", LISTENBRAINZ), ("lastfm", LASTFM)];

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
struct Tally {
    total: Option<u64>,
    read: u64,
    added: u64,
    already_here: u64,
    unmatched: u64,
    repeated: u64,
    unreadable: u64,
}

/// The server is stopping.
static STOP: LazyLock<CancellationToken> = LazyLock::new(Default::default);
/// The runs this process has a task for.
static HERE: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(Default::default);

fn row_name(device: &str) -> &'static str {
    SOURCES
        .iter()
        .find(|(_, name)| *name == device)
        .map_or("listenbrainz", |(row, _)| row)
}

/// Start an import, or report the one that runs.
pub(super) async fn begin(pool: &PgPool, account: Uuid, device: &str) -> Result<Import> {
    let source = row_name(device);
    sqlx::query(
        "INSERT INTO account_imports AS a(account_id,source,id) VALUES($1,$2,uuidv7())
         ON CONFLICT(account_id,source) DO UPDATE SET id=excluded.id,state='running',
             error=NULL,place=NULL,counts='{}',starts=0,started_at=now(),updated_at=now()
         WHERE a.state<>'running'",
    )
    .bind(account)
    .bind(source)
    .execute(pool)
    .await?;
    let id: Uuid =
        sqlx::query_scalar("SELECT id FROM account_imports WHERE account_id=$1 AND source=$2")
            .bind(account)
            .bind(source)
            .fetch_one(pool)
            .await?;
    let started = read(pool, account, device).await?.unwrap_or_default();
    spawn(pool.clone(), account, source, id);
    Ok(started)
}

/// The last import from this service.
pub(super) async fn read(
    pool: &PgPool,
    account: Uuid,
    device: &str,
) -> sqlx::Result<Option<Import>> {
    let row: Option<(String, Option<String>, sqlx::types::Json<serde_json::Value>)> =
        sqlx::query_as(
            "SELECT state,error,counts FROM account_imports WHERE account_id=$1 AND source=$2",
        )
        .bind(account)
        .bind(row_name(device))
        .fetch_optional(pool)
        .await?;
    let row = row.map(|(state, error, counts)| {
        let tally: Tally = serde_json::from_value(counts.0).unwrap_or_default();
        (state, error, tally)
    });
    Ok(row.map(|(state, error, tally)| Import {
        state: match state.as_str() {
            "running" => State::Running,
            "done" => State::Done,
            _ => State::Failed,
        },
        total: tally.total,
        read: tally.read,
        added: tally.added,
        already_here: tally.already_here,
        unmatched: tally.unmatched,
        repeated: tally.repeated,
        unreadable: tally.unreadable,
        error: error.map(|error| {
            [
                "token_refused",
                "not_connected",
                "account_disabled",
                "interrupted",
            ]
            .into_iter()
            .find(|known| *known == error)
            .unwrap_or("service_unavailable")
        }),
    }))
}

/// Take up every running import that has no runner: after a start, and when the
/// process that ran it has let go. On `stop` the runs here let go too. It never
/// fails, for a server does not stop because its database was away.
pub(super) async fn resume(pool: &PgPool, stop: CancellationToken) {
    while !stop.is_cancelled() {
        if let Err(error) = take_up(pool).await {
            tracing::warn!(target: "heya::scrobble::history::runs", %error, "could not look for imports to go on with");
        }
        tokio::select! {
            () = stop.cancelled() => {}
            () = tokio::time::sleep(RETRY) => {}
        }
    }
    STOP.cancel();
    let gone = async {
        while !here().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let _ = tokio::time::timeout(LET_GO, gone).await;
}

async fn take_up(pool: &PgPool) -> anyhow::Result<()> {
    let rows: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT account_id,source,id FROM account_imports
         WHERE state='running' AND source=ANY($1)",
    )
    .bind(SOURCES.map(|(row, _)| row))
    .fetch_all(pool)
    .await?;
    for (account, source, id) in rows {
        if let Some((row, _)) = SOURCES.iter().find(|(row, _)| *row == source) {
            spawn(pool.clone(), account, row, id);
        }
    }
    crate::services::runs::take_up(pool).await?;
    Ok(())
}

fn here() -> std::sync::MutexGuard<'static, HashSet<Uuid>> {
    HERE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The server is stopping: runs let go.
pub fn stopping() -> &'static CancellationToken {
    &STOP
}

/// Take note of a run here, which a stopping server waits for. False if it has
/// a task already.
pub fn enter(id: Uuid) -> bool {
    here().insert(id)
}

/// Whether a task here has this run.
pub fn entered(id: Uuid) -> bool {
    here().contains(&id)
}

pub fn leave(id: Uuid) {
    here().remove(&id);
}

/// The connection that holds the lock of a run, unless another one runs it.
pub async fn lock(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<PgConnection>> {
    let mut lock = PgConnection::connect_with(&pool.connect_options()).await?;
    let held: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtextextended('heya.import.'||$1::text,0))",
    )
    .bind(id)
    .fetch_one(&mut lock)
    .await?;
    Ok(held.then_some(lock))
}

/// Count a try. `None` when the row is no longer this run's.
pub async fn count_try(lock: &mut PgConnection, id: Uuid) -> sqlx::Result<Option<i32>> {
    sqlx::query_scalar(
        "UPDATE account_imports SET starts=starts+1 WHERE id=$1 AND state='running'
         RETURNING starts",
    )
    .bind(id)
    .fetch_optional(lock)
    .await
}

/// An ordered stop says nothing about the import.
pub async fn uncount(pool: &PgPool, id: Uuid) {
    let uncount = sqlx::query(
        "UPDATE account_imports SET starts=greatest(starts-1,0) WHERE id=$1 AND state='running'",
    )
    .bind(id)
    .execute(pool);
    let _ = tokio::time::timeout(Duration::from_secs(1), uncount).await;
}

fn spawn(pool: PgPool, account: Uuid, source: &'static str, id: Uuid) {
    if !here().insert(id) {
        return;
    }
    tokio::spawn(async move {
        // A task of its own, so that a panic still ends the import.
        let own = pool.clone();
        let run = tokio::spawn(async move { run(&own, account, source, id).await });
        match run.await {
            Ok(Ok(())) => {}
            // The database is away: the row stays running and is tried again.
            Ok(Err(error)) => {
                tracing::warn!(target: "heya::scrobble::history::runs", %error, source, "history import interrupted")
            }
            Err(_) => {
                let _ = end(&pool, id, Some("service_unavailable")).await;
            }
        }
        here().remove(&id);
    });
}

pub async fn end(pool: &PgPool, id: Uuid, error: Option<&str>) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    let ended: Option<(Uuid, String)> = sqlx::query_as(
        "UPDATE account_imports SET state=CASE WHEN $2::text IS NULL THEN 'done' ELSE 'failed' END,
             error=$2,place=NULL,updated_at=now()
         WHERE id=$1 AND state='running' RETURNING account_id,source",
    )
    .bind(id)
    .bind(error)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((account, source)) = ended {
        tell(&mut tx, account, &source).await?;
    }
    tx.commit().await
}

/// Let the open clients of the account read the state of an import again. Last
/// in a transaction, since it holds the counter of the account until the end.
async fn tell(conn: &mut PgConnection, account: Uuid, source: &str) -> sqlx::Result<()> {
    // Imports from other services have messages of their own.
    if !SOURCES.iter().any(|(row, _)| *row == source) {
        return Ok(());
    }
    let of = format!("/v1/account/scrobbling/{source}/import");
    crate::http::note_change(conn, Some(account), &of).await
}

async fn run(pool: &PgPool, account: Uuid, source: &str, id: Uuid) -> Result<()> {
    let held = tokio::select! {
        () = STOP.cancelled() => return Ok(()),
        held = lock(pool, id) => held?,
    };
    let Some(mut lock) = held else {
        return Ok(());
    };
    loop {
        let Some(tries) = count_try(&mut lock, id).await? else {
            return Ok(());
        };
        if tries > STARTS {
            end(pool, id, Some("interrupted")).await?;
            return Ok(());
        }
        // Stopped, the page it waits for is dropped with its transaction.
        let read = tokio::select! {
            () = STOP.cancelled() => None,
            read = pages(pool, &mut lock, account, source, id) => Some(read),
        };
        let Some(read) = read else {
            drop(lock);
            uncount(pool, id).await;
            return Ok(());
        };
        let error = match read {
            Ok(()) => return Ok(end(pool, id, None).await?),
            Err(error) if error.is::<sqlx::Error>() => return Err(error),
            Err(error) => error,
        };
        let code = error
            .downcast_ref::<Stop>()
            .map_or("service_unavailable", |stop| stop.0);
        // Only a service that does not answer is worth another try.
        let tried: i32 = sqlx::query_scalar("SELECT starts FROM account_imports WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut lock)
            .await?
            .unwrap_or(STARTS);
        if code != "service_unavailable" || tried >= STARTS {
            tracing::warn!(target: "heya::scrobble::history::runs", %error, source, "history import stopped");
            end(pool, id, Some(code)).await?;
            return Ok(());
        }
        // Progress has set the count back, to 0: the shortest pause.
        let pause = pause(tried);
        tracing::warn!(target: "heya::scrobble::history::runs", %error, source, ?pause, "history import tries again");
        tokio::select! {
            () = STOP.cancelled() => return Ok(()),
            () = tokio::time::sleep(pause) => {}
        }
    }
}

/// Where the listens of one import come from.
enum From {
    ListenBrainz(Token, String),
    Lastfm(String),
}

/// The connection as it is now. A token is read again at each page.
async fn from(pool: &PgPool, account: Uuid, source: &str) -> Result<From> {
    let disabled: bool = sqlx::query_scalar("SELECT disabled FROM accounts WHERE id=$1")
        .bind(account)
        .fetch_one(pool)
        .await?;
    if disabled {
        return Err(Stop("account_disabled").into());
    }
    let from = if source == "lastfm" {
        lastfm::user(pool, account).await?.map(From::Lastfm)
    } else {
        connection(pool, account)
            .await?
            .map(|(token, user)| From::ListenBrainz(token, user))
    };
    Ok(from.ok_or(Stop("not_connected"))?)
}

/// Read pages until the history ends, or the row is no longer this run's.
async fn pages(
    pool: &PgPool,
    lock: &mut PgConnection,
    account: Uuid,
    source: &str,
    id: Uuid,
) -> Result<()> {
    let device = SOURCES
        .iter()
        .find(|(row, _)| *row == source)
        .map_or(LISTENBRAINZ, |(_, device)| device);
    // As text: a row that this version cannot read ends the run, and is not
    // taken for a database that is away.
    let (counts, place): (String, Option<String>) =
        sqlx::query_as("SELECT counts::text,place::text FROM account_imports WHERE id=$1")
            .bind(id)
            .fetch_one(&mut *lock)
            .await?;
    let unreadable = |_| Stop("interrupted");
    let mut tally: Tally = serde_json::from_str(&counts).map_err(unreadable)?;
    let mut pages = match place {
        Some(place) => serde_json::from_str(&place).map_err(unreadable)?,
        None => Pages::new(),
    };
    let mut catalog = None;
    loop {
        let (entries, total) = match from(pool, account, source).await? {
            From::ListenBrainz(token, user) => {
                listenbrainz_page(&token, &user, pages.before, tally.total).await?
            }
            From::Lastfm(user) => {
                let page = lastfm::recent(pool, &user, pages.before).await?;
                (page.listens, tally.total.or(page.total))
            }
        };
        tally.total = total;
        if catalog.is_none() {
            catalog = Some(Catalog::read(pool, account).await?);
        }
        let catalog = catalog.as_ref().context("no songs")?;
        let (taken, more) = pages.take(entries, |listen| catalog.told(listen));

        let mut page = lock.begin().await?;
        // Progress sets the count of starts back. No row: the run is over.
        let live = sqlx::query(
            "UPDATE account_imports SET starts=0,updated_at=now()
             WHERE id=$1 AND state='running'",
        )
        .bind(id)
        .execute(&mut *page)
        .await?;
        if live.rows_affected() == 0 {
            return Ok(());
        }
        // Two imports of one account take turns, so that each sees the other's
        // plays.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('heya.history.'||$1::text,0))")
            .bind(account)
            .execute(&mut *page)
            .await?;
        let counts = add(&mut page, account, device, catalog, taken.listens).await?;
        tally.read += taken.read as u64;
        tally.repeated += taken.repeated;
        tally.unreadable += taken.unreadable;
        tally.added += counts.added;
        tally.already_here += counts.matched.saturating_sub(counts.added);
        tally.unmatched += counts.unmatched;
        sqlx::query("UPDATE account_imports SET counts=$2,place=$3::json WHERE id=$1")
            .bind(id)
            .bind(sqlx::types::Json(tally))
            // As text: `Json` is sent as jsonb, which refuses a NUL.
            .bind(serde_json::to_string(&pages)?)
            .execute(&mut *page)
            .await?;
        tell(&mut page, account, source).await?;
        page.commit().await?;
        if !more {
            return Ok(());
        }
    }
}
