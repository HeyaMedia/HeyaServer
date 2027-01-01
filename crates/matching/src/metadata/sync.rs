//! Follow catalog changes and poll outstanding receipts once per database.
use super::{
    Tx, acoustic, ahead, album_editions, artist_names, barcode, episodes, explicit, genres,
    hierarchy, items, joint_artists, listed, music_credits, music_series, other_names, person_join,
    ratings, second_try, snapshots, song_version, viewing_orders, wrong_artists,
};
use anyhow::{Result, ensure};
use heya_metadata_client::{Client, Error, api::Cursor};
use serde::Serialize;
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use uuid::Uuid;

#[derive(Default, Serialize, schemars::JsonSchema)]
#[schemars(rename = "SyncReport")]
pub struct Report {
    busy: bool,
    submitted: usize,
    completed: usize,
    changes: usize,
    reads: usize,
    hierarchy: hierarchy::Report,
    display_links: usize,
}

#[derive(Default)]
pub(super) struct Consumer {
    editions: hierarchy::EditionCache,
    finished_editions: hierarchy::EditionCache,
    refresh_editions: hierarchy::EditionCache,
    /// Fingerprint work scans the unmatched tracks, so it runs less often.
    next_fingerprints: Option<std::time::Instant>,
    episode_lists: episodes::Fill,
    music_credits: music_credits::Fill,
    joint_artists: joint_artists::Fill,
    wrong_artists: wrong_artists::Fill,
    track_lists: items::TrackLists,
    /// When the feed of finished lookups is read again.
    next_completions: Option<std::time::Instant>,
    after_receipt: Uuid,
    /// When something last waited for its match.
    last_match: Option<std::time::Instant>,
}

impl Consumer {
    /// New items want their pictures and texts at once, and those arrive for a
    /// while after the match.
    fn busy(&self) -> bool {
        self.last_match
            .is_some_and(|at| at.elapsed() < Duration::from_secs(30 * 60))
    }

    fn invalidate(&mut self) {
        self.editions.invalidate();
        self.finished_editions.invalidate();
        self.refresh_editions.invalidate();
        self.track_lists.clear();
    }
}

fn reset(err: &Error) -> bool {
    matches!(err, Error::Service { status: 409, code, .. } if code == "reset_cursor")
}

struct Feed {
    key: &'static str,
    stream: Option<Uuid>,
    position: i64,
    due: bool,
}

impl Feed {
    /// It is due every hour, and every minute while the server is busy matching.
    async fn load(pool: &PgPool, key: &'static str, busy: bool) -> sqlx::Result<Self> {
        let saved: Option<(Option<Uuid>, i64, bool)> = sqlx::query_as(
            "SELECT stream_key,cursor,last_sync_at IS NULL OR last_sync_at<=now()-CASE WHEN $2
                 THEN interval '1 minute' ELSE interval '1 hour' END
             FROM passes WHERE pass_type='feed' AND feed_key=$1",
        )
        .bind(key)
        .bind(busy)
        .fetch_optional(pool)
        .await?;
        let (stream, position, due) = saved.unwrap_or((None, 0, true));
        Ok(Self {
            key,
            stream,
            position,
            due,
        })
    }

    fn cursor(&self) -> Cursor {
        Cursor {
            stream_id: self.stream,
            after: Some(self.position),
            limit: Some(500),
        }
    }

    fn validate(
        &self,
        stream: Uuid,
        next: i64,
        head: i64,
        events: impl Iterator<Item = i64>,
    ) -> Result<()> {
        ensure!(
            self.stream == Some(stream) && self.position <= next && next <= head,
            "invalid metadata cursor"
        );
        let mut previous = self.position;
        for seq in events {
            ensure!(
                seq > previous && seq <= next,
                "invalid metadata event order"
            );
            previous = seq;
        }
        ensure!(
            previous == next && (next > self.position || next == head),
            "incomplete metadata page"
        );
        Ok(())
    }

    async fn advance(&mut self, tx: &mut Tx<'_>, stream: Uuid, next: i64, head: i64) -> Result<()> {
        ensure!(
            !stream.is_nil() && next >= 0 && next <= head,
            "invalid metadata stream"
        );
        sqlx::query("INSERT INTO passes(pass_type,feed_key,stream_key,cursor,last_sync_at)
            VALUES('feed',$1,$2,$3,CASE WHEN $4 THEN now() END) ON CONFLICT(feed_key) WHERE pass_type='feed' DO UPDATE SET
            stream_key=excluded.stream_key,cursor=excluded.cursor,last_sync_at=excluded.last_sync_at")
            .bind(self.key).bind(stream).bind(next).bind(next == head).execute(&mut **tx).await?;
        self.stream = Some(stream);
        self.position = next;
        Ok(())
    }
}

fn head_query() -> Cursor {
    Cursor {
        limit: Some(1),
        ..Default::default()
    }
}

async fn catalog_reset(
    pool: &PgPool,
    client: &Client,
    state: &mut Consumer,
    feed: &mut Feed,
) -> Result<()> {
    let page = client.changes(&head_query()).await?;
    let mut tx = pool.begin().await?;
    // Reconcile all actual bindings from the new stream. The retry schedule
    // and captured head become durable together, including after a restore.
    sqlx::query("UPDATE entity_metadata SET next_retry_at=now(),refresh_request_key=NULL,
        last_error='catalog_stream_reset',attempts=0 WHERE match_state='ready' AND provider_entity_key IS NOT NULL")
        .execute(&mut *tx).await?;
    feed.advance(&mut tx, page.stream_id, page.head, page.head)
        .await?;
    tx.commit().await?;
    state.invalidate();
    Ok(())
}

async fn changes(
    pool: &PgPool,
    client: &Client,
    force: bool,
    state: &mut Consumer,
) -> Result<usize> {
    let mut feed = Feed::load(pool, "catalog", state.busy()).await?;
    if !force && !feed.due {
        return Ok(0);
    }
    if feed.stream.is_none() {
        catalog_reset(pool, client, state, &mut feed).await?;
        return Ok(0);
    }
    let mut count = 0;
    for _ in 0..10 {
        let page = match client.changes(&feed.cursor()).await {
            Err(err) if reset(&err) => {
                catalog_reset(pool, client, state, &mut feed).await?;
                break;
            }
            other => other?,
        };
        feed.validate(
            page.stream_id,
            page.next,
            page.head,
            page.changes.iter().map(|event| event.seq),
        )?;
        if !page.changes.is_empty() {
            state.invalidate();
            let records: Vec<_> = page.changes.iter().map(|c| c.entity_id).collect();
            viewing_orders::changed(pool, &records).await?;
        }
        // In short transactions of their own: a page that is read again after a
        // failure finds them done.
        person_join::redirected(pool, &page.changes).await?;
        wrong_artists::artists_merged(pool, &page.changes).await?;
        let mut tx = pool.begin().await?;
        count += snapshots::change(&mut tx, &page.changes).await?;
        feed.advance(&mut tx, page.stream_id, page.next, page.head)
            .await?;
        tx.commit().await?;
        if page.next == page.head {
            break;
        }
    }
    Ok(count)
}

async fn pending_receipts(
    pool: &PgPool,
    force: bool,
    due: &mut Option<std::time::Instant>,
    after: Uuid,
) -> Result<Option<Vec<Uuid>>> {
    let now = std::time::Instant::now();
    if !force && due.is_some_and(|next| next > now) {
        return Ok(None);
    }
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT FROM entity_metadata
        WHERE match_state='pending' AND lookup_request_key IS NOT NULL LIMIT 20) p",
    )
    .fetch_one(pool)
    .await?;
    if !force && pending == 0 {
        return Ok(None);
    }
    // An import would wait for its places in the queue, so it looks more often.
    // The service has many readers. They should not all come at once.
    let pause = if pending >= 20 { 5_000 } else { 30_000 };
    let spread = u64::from(uuid::Uuid::new_v4().as_bytes()[0]) * pause / 2_560;
    *due = Some(now + Duration::from_millis(pause + spread));
    // A restart starts at the beginning. The receipt and the evidence
    // remain in the database until the guarded update succeeds.
    let sql = format!(
        "SELECT DISTINCT m.lookup_request_key FROM entity_metadata m {}
         WHERE e.available AND m.match_state='pending' AND m.lookup_request_key>$1
           AND NOT EXISTS (SELECT FROM acoustid_answers a WHERE a.receipt=m.lookup_request_key)
         ORDER BY m.lookup_request_key LIMIT 640",
        super::work::ACTIVE
    );
    let waiting: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(after)
        .fetch_all(pool)
        .await?;
    Ok(Some(waiting))
}

async fn completions(
    pool: &PgPool,
    client: &Client,
    waiting: &[Uuid],
    after: &mut Uuid,
    cache: &mut hierarchy::EditionCache,
) -> Result<usize> {
    let mut count = 0;
    for batch in waiting.chunks(64) {
        let answers = client.lookup_results(batch).await?;
        let mut results = Vec::new();
        for (id, result) in batch.iter().zip(answers) {
            match result {
                None => items::forgotten(pool, *id).await?,
                Some(r) if !matches!(r.state, heya_metadata_client::api::LookupState::Pending) => {
                    results.push(r)
                }
                Some(_) => (),
            }
        }
        let ids: Vec<_> = results.iter().filter_map(|r| r.entity_id).collect();
        if !ids.is_empty()
            && let Err(error) = client.preload(&ids, None, true).await
        {
            tracing::debug!(target: "heya::metadata::sync", %error, "could not read finished records ahead");
        }
        count += items::completed(pool, client, &results, cache).await?;
        *after = *batch.last().unwrap();
    }
    if waiting.len() < 640 {
        *after = Uuid::nil();
    }
    Ok(count)
}

pub(super) async fn tick(
    pool: &PgPool,
    client: &Client,
    force: bool,
    state: &mut Consumer,
) -> Result<Report> {
    let lock = PgAdvisoryLock::new("heya:metadata:consumer");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(Report {
            busy: true,
            ..Default::default()
        });
    };
    let started = std::time::Instant::now();
    let catalog = changes(pool, client, force, state).await;
    let consumed = started.elapsed();
    // A submission briefly saves even a complete answer as pending. Take
    // the receipt list first so this pass cannot also poll and read it.
    let pending = pending_receipts(
        pool,
        force,
        &mut state.next_completions,
        state.after_receipt,
    )
    .await;
    if matches!(&pending, Ok(Some(waiting)) if !waiting.is_empty()) {
        state.last_match = Some(std::time::Instant::now());
    }
    // A pass that is cut off goes on in a later tick.
    const TURN: Duration = Duration::from_secs(20);
    // Finished and new lookups and bound records have disjoint states. Keep
    // all moving under the same consumer lock and retain the per-row xmin
    // guard. One slow document then holds up only what needs it.
    let matching = AtomicBool::new(true);
    let (completed, submission, refresh, extras) = tokio::join!(
        async {
            let Some(waiting) = pending? else {
                return Ok(0);
            };
            completions(
                pool,
                client,
                &waiting,
                &mut state.after_receipt,
                &mut state.finished_editions,
            )
            .await
        },
        async {
            let lists = &state.track_lists;
            let done = Box::pin(items::submit(pool, client, &mut state.editions, lists)).await;
            matching.store(false, Ordering::Relaxed);
            (done, started.elapsed())
        },
        async {
            // Matching can take many times longer than one batch of changed
            // records. Read on beside it instead of waiting.
            let mut reads = 0;
            let done = loop {
                let read = snapshots::refresh(pool, client, &mut state.refresh_editions);
                match Box::pin(read).await {
                    Ok(count) => {
                        reads += count;
                        if count < 16 || !matching.load(Ordering::Relaxed) {
                            break Ok(reads);
                        }
                    }
                    Err(error) => break Err(error),
                }
            };
            (done, started.elapsed())
        },
        async {
            let lists = episodes::pass(pool, client, &mut state.episode_lists);
            tokio::time::timeout(TURN, lists).await.unwrap_or(Ok(()))?;
            let credits = music_credits::pass(pool, client, &mut state.music_credits);
            tokio::time::timeout(TURN, credits).await.unwrap_or(Ok(()))
        },
    );
    let ((submission, submit_end), (refresh, refresh_end)) = (submission, refresh);
    let (submitted, finished) = submission?;
    let completed = completed?;
    if submitted + finished + completed > 0 {
        state.last_match = Some(std::time::Instant::now());
    }
    let reads = refresh?;
    let matched = started.elapsed();
    // Fingerprints are extra evidence. They run after the ordinary lookups.
    let now = std::time::Instant::now();
    if force || state.next_fingerprints.is_none_or(|next| next <= now) {
        let worked = acoustic::pass(pool, client, &mut state.editions).await?;
        let pause = if worked { 10 } else { 60 };
        state.next_fingerprints = Some(now + Duration::from_secs(pause));
    }
    // Before the passes that stop the tick when the service fails them.
    // The consumer runs these beside its loop; a forced sync runs them here.
    if force {
        joint_artists::pass(pool, client, &mut state.joint_artists).await?;
        wrong_artists::pass(pool, client, &mut state.wrong_artists, &mut state.editions).await?;
    }
    extras?;
    // Where a slow pass spent its time.
    if started.elapsed() >= Duration::from_secs(10) {
        tracing::info!(target: "heya::metadata::sync",
            submitted,
            finished,
            reads,
            consume_ms = consumed.as_millis() as u64,
            submit_ms = (submit_end - consumed).as_millis() as u64,
            refresh_ms = (refresh_end - consumed).as_millis() as u64,
            rest_ms = (started.elapsed() - matched).as_millis() as u64,
            "slow matching pass"
        );
    }
    Ok(Report {
        busy: false,
        submitted,
        completed: finished + completed,
        changes: catalog?,
        reads,
        hierarchy: hierarchy::Report::default(),
        display_links: reads,
    })
}

/// Ask the service about the artist records that kept credits name, and print
/// which were merged. With `apply` the credits follow.
pub async fn merged_artists(pool: &PgPool, apply: bool) -> Result<()> {
    let client = super::service::required()?;
    for line in wrong_artists::follow_merges(pool, &client, apply).await? {
        println!("{line}");
    }
    Ok(())
}

/// Only the series of albums, for the development server, which has no worker.
pub async fn read_album_series(pool: &PgPool) -> Result<()> {
    let Some(client) = super::service::client()? else {
        return std::future::pending().await;
    };
    let client = client.background();
    music_series::run(pool, &client).await;
    Ok(())
}

/// Name the performers that no tag names, for as long as the server runs.
pub async fn read_performers(pool: &PgPool) -> Result<()> {
    let Some(client) = super::service::client()? else {
        return std::future::pending().await;
    };
    let client = client.background();
    super::performers::run(pool, &client).await;
    Ok(())
}

pub async fn consume(pool: &PgPool) -> Result<()> {
    use crate::runtime::{after_start, guarded};
    let Some(client) = super::service::client()? else {
        return std::future::pending().await;
    };
    // Unattended work leaves room for what a person asks for.
    let client = client.background();
    // Looks through all of its files, so not on a thread of the server.
    tokio::task::spawn_blocking(|| {
        heya_metadata_client::keep_documents_in(crate::storage::dir("metadata-shared"));
    })
    .await?;
    let consumer = || async {
        let mut state = Consumer::default();
        let mut delay = 2;
        loop {
            let ticked = Box::pin(tick(pool, &client, false, &mut state)).await;
            if let Some((code, hold)) = client.take_refusal() {
                let seconds = hold.as_secs();
                tracing::warn!(target: "heya::metadata::sync", %code, seconds, "metadata lookups held after a refusal");
            }
            match ticked {
                Ok(report) => {
                    delay = 2;
                    // More work is usually due right away.
                    if report.submitted > 0 || report.completed > 0 || report.reads >= 16 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                }
                Err(err) => {
                    tracing::warn!(target: "heya::metadata::sync", error=%err,"metadata sync deferred");
                    delay = (delay * 2).min(300);
                }
            }
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    };
    tokio::join!(
        guarded("metadata sync", consumer),
        guarded("combined artists", || async {
            after_start(70).await;
            joint_artists::run(pool, &client).await
        }),
        guarded("artist checks", || async {
            after_start(80).await;
            wrong_artists::run(pool, &client).await
        }),
        guarded("songs on album lists", || async {
            after_start(90).await;
            listed::run(pool, &client).await
        }),
        guarded("documents ahead", || ahead::run(pool, &client)),
        guarded("viewing orders", || viewing_orders::run(pool, &client)),
        guarded("unlisted songs", || items::seed_unlisted_songs(pool)),
        guarded("second search", || second_try::run(pool)),
        guarded("artist entries", || async {
            after_start(100).await;
            crate::library::join_artist_entries(pool, &client).await
        }),
        guarded("songs of one recording", || async {
            after_start(110).await;
            crate::library::join_songs(pool, &client).await
        }),
        guarded("artist names", || artist_names::run(pool, &client)),
        guarded("age ratings", || ratings::run(pool)),
        guarded("genres again", || async {
            after_start(120).await;
            genres::run(pool, &client).await
        }),
        guarded("explicit songs", || async {
            after_start(140).await;
            explicit::run(pool, &client).await
        }),
        guarded("series of albums", || async {
            after_start(60).await;
            music_series::run(pool, &client).await
        }),
        guarded("names in other scripts", || async {
            after_start(130).await;
            other_names::run(pool, &client).await
        }),
        guarded("album editions", || album_editions::run(pool, &client)),
        guarded("album barcodes", || barcode::run(pool, &client)),
        guarded("song versions", || song_version::run(pool, &client)),
    )
    .0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn changes_are_read_hourly_and_more_often_while_matching() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("feed_test").await;
        crate::db::migrate(&pool).await?;
        let mut state = Consumer::default();
        assert!(Feed::load(&pool, "catalog", state.busy()).await?.due);
        let mut due = Vec::new();
        for (minutes, matching) in [(5, false), (5, true), (61, false)] {
            sqlx::query(
                "INSERT INTO passes(pass_type,feed_key,stream_key,cursor,last_sync_at)
                 VALUES('feed','catalog',$1,0,now()-make_interval(mins=>$2))
                 ON CONFLICT(feed_key) WHERE pass_type='feed'
                     DO UPDATE SET last_sync_at=excluded.last_sync_at",
            )
            .bind(Uuid::from_u128(1))
            .bind(minutes)
            .execute(&pool)
            .await?;
            state.last_match = matching.then(std::time::Instant::now);
            due.push(Feed::load(&pool, "catalog", state.busy()).await?.due);
        }
        assert_eq!(due, [false, true, true]);
        Ok(())
    }
}
