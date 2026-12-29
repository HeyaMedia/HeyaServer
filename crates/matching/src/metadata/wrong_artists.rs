//! Move an artist that a wrong tag bound to another artist of the same name.
//! The credits of the matched albums decide. A wrong match is worse than none,
//! so mixed or thin evidence changes nothing, and an administrator's choice
//! stays. `split` handles an entry that holds the work of two such artists,
//! `foreign` one whose tagged ID is of an artist with another name, and
//! `unmatched` an artist that only its albums can identify.
//!
//! The pass runs beside the metadata consumer, so matching does not wait for
//! it. It keeps the credits of each record in `artist_credits`, which a
//! publish of the record writes again, and looks at an artist again only when
//! its albums or their matches changed.

mod foreign;
mod merged;
mod split;
mod unmatched;

pub(super) use split::{plain, profile};

/// See [`merged::follow`].
pub(super) async fn follow_merges(
    pool: &PgPool,
    client: &Client,
    apply: bool,
) -> Result<Vec<String>> {
    merged::follow(pool, client, apply).await
}

use super::{
    PROVIDER_ORDINAL,
    checks::{self, stamp},
    hierarchy,
    kept::{self, Kept},
    snapshots::{self, Proof},
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use futures_util::future::join_all;
use heya_metadata_client::{
    Client, Error, Uuid,
    api::{Change, LinkQuery},
};
use sqlx::{PgConnection, PgPool, postgres::PgAdvisoryLock};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

const PAUSE: Duration = Duration::from_secs(60);
/// The rest after a run that left nothing. Each run reads every match, so an idle
/// server does not do it each minute.
const IDLE: Duration = Duration::from_secs(300);
/// Each pass reads every artist and album, so leave some time between two.
const REST: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(60 * 60);
/// The name under which the rows of the whole-entry check are kept.
const WHOLE: &str = "kept_whole";
/// A settled artist is checked again after a restart that comes later.
const SETTLED: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// What one run may spend on reads, so that the service has room for matching.
const BUDGET: Duration = Duration::from_secs(5);
const PATIENCE: Duration = Duration::from_secs(15);
/// Credits read at once. The client gathers them into bulk reads.
const READS: usize = 32;

/// One artist that an album record credits.
struct Credit {
    name: String,
    mbid: Option<Uuid>,
    record: Option<Uuid>,
    featured: bool,
}

/// Keep the credits of a record that `entity` is matched to, in place of any
/// that are kept. True when they are not what was kept before, so that the
/// caller has to [`unsettle`] the record, last in its transaction.
async fn keep(
    conn: &mut PgConnection,
    entity: Uuid,
    record: Uuid,
    credits: &[Credit],
) -> sqlx::Result<bool> {
    // A record that was read with no credits can get some.
    let known: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM artist_credit_reads WHERE record=$1)")
            .bind(record)
            .fetch_one(&mut *conn)
            .await?;
    let before: Vec<(String, Option<Uuid>, Option<Uuid>, bool)> = sqlx::query_as(
        "SELECT name,mbid,artist_record,featured FROM artist_credits
         WHERE record=$1 ORDER BY position",
    )
    .bind(record)
    .fetch_all(&mut *conn)
    .await?;
    let now = credits
        .iter()
        .map(|c| (c.name.as_str(), c.mbid, c.record, c.featured));
    let changed = known
        && !before
            .iter()
            .map(|(name, mbid, record, featured)| (name.as_str(), *mbid, *record, *featured))
            .eq(now);
    forget(conn, record).await?;
    // The item can be gone since the record was read.
    let kept = sqlx::query(
        "INSERT INTO artist_credit_reads(record,entity_id)
         SELECT $1,id FROM entities WHERE id=$2
         ON CONFLICT(record) DO NOTHING",
    )
    .bind(record)
    .bind(entity)
    .execute(&mut *conn)
    .await?;
    if kept.rows_affected() == 0 {
        return Ok(changed);
    }
    sqlx::query(
        "INSERT INTO artist_credits(record,position,artist_record,name,mbid,featured)
         SELECT $1,n-1,c.artist_record,c.name,c.mbid,c.featured
         FROM unnest($2::uuid[],$3::text[],$4::uuid[],$5::boolean[])
             WITH ORDINALITY c(artist_record,name,mbid,featured,n)",
    )
    .bind(record)
    .bind(credits.iter().map(|c| c.record).collect::<Vec<_>>())
    .bind(credits.iter().map(|c| c.name.as_str()).collect::<Vec<_>>())
    .bind(credits.iter().map(|c| c.mbid).collect::<Vec<_>>())
    .bind(credits.iter().map(|c| c.featured).collect::<Vec<_>>())
    .execute(&mut *conn)
    .await?;
    Ok(changed)
}

/// True when credits of the record were kept.
async fn forget(conn: &mut PgConnection, record: Uuid) -> sqlx::Result<bool> {
    let gone = sqlx::query("DELETE FROM artist_credit_reads WHERE record=$1")
        .bind(record)
        .execute(conn)
        .await?;
    Ok(gone.rows_affected() > 0)
}

/// Where each artist of these redirects ends up, as a later one can move the
/// record that an earlier one led to.
fn ends(changes: &[Change]) -> BTreeMap<Uuid, Uuid> {
    let mut ends = BTreeMap::new();
    for event in changes.iter().filter(|event| event.action == "redirect") {
        let Some(new) = event.target else { continue };
        for end in ends.values_mut().filter(|end| **end == event.entity_id) {
            *end = new;
        }
        ends.insert(event.entity_id, new);
    }
    ends
}

/// Give the kept credits of merged artists the ID that is kept, and look again
/// at the artists concerned. Redirects of anything else name no credit.
pub(super) async fn artists_merged(pool: &PgPool, changes: &[Change]) -> sqlx::Result<()> {
    let (old, new): (Vec<Uuid>, Vec<Uuid>) = ends(changes).into_iter().unzip();
    if old.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let records: Vec<Uuid> = sqlx::query_scalar(
        "WITH moved AS (SELECT * FROM unnest($1::uuid[],$2::uuid[]) m(old,new)),
         changed AS (
             UPDATE artist_credits c SET artist_record=m.new,
                 mbid=coalesce(c.mbid,(SELECT x.mbid FROM artist_credits x
                     WHERE x.artist_record=m.new AND x.mbid IS NOT NULL LIMIT 1))
             FROM moved m WHERE c.artist_record=m.old
             RETURNING c.record)
         SELECT DISTINCT record FROM changed",
    )
    .bind(&old)
    .bind(&new)
    .fetch_all(&mut *tx)
    .await?;
    if records.is_empty() {
        return Ok(());
    }
    // One artist is credited once on a record.
    sqlx::query(
        "DELETE FROM artist_credits c WHERE c.record=ANY($1) AND c.artist_record=ANY($2)
             AND EXISTS (SELECT FROM artist_credits o WHERE o.record=c.record
                 AND o.artist_record=c.artist_record
                 AND (o.featured,o.position)<(c.featured,c.position))",
    )
    .bind(&records)
    .bind(&new)
    .execute(&mut *tx)
    .await?;
    unsettle(&mut tx, &records).await?;
    tx.commit().await?;
    tracing::info!(target: "heya::metadata::wrong_artists",
        records = records.len(),
        "followed merges of credited artists"
    );
    Ok(())
}

/// The credits of these records are not what they were: look again at the
/// artists of the items that are matched to them. Only an artist with a check to
/// take back or to move ahead is written, in the order of the IDs, as others
/// write the same artists. Its row stays locked until the commit, so this comes
/// last in a transaction.
pub(super) async fn unsettle(conn: &mut PgConnection, records: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query(
        "WITH artists AS (
             SELECT CASE WHEN e.kind='track' THEN album.parent_id ELSE e.parent_id END AS id
             FROM entity_metadata m
             JOIN entities e ON e.id=m.entity_id AND e.kind IN ('album','track')
             LEFT JOIN entities album ON album.id=e.parent_id AND e.kind='track'
             WHERE m.provider_entity_key=ANY($1)
         ), taken AS (
             DELETE FROM steps
             WHERE family='check' AND step=ANY($2) AND entity_id IN (SELECT id FROM artists)
             RETURNING entity_id
         ), queued AS (
             -- Something new is known: first in line again.
             UPDATE steps SET due_at='epoch'
             WHERE family='check' AND step='kept_split' AND due_at>'epoch' AND entity_id IN (SELECT id FROM artists)
             RETURNING entity_id
         ), held AS (
             SELECT id FROM entities
             WHERE id IN (SELECT entity_id FROM taken UNION SELECT entity_id FROM queued)
             ORDER BY id FOR NO KEY UPDATE
         )
         UPDATE entities SET changed_at=clock_timestamp() WHERE id IN (SELECT id FROM held)",
    )
    .bind(records)
    .bind(Check::ALL.map(Check::job).to_vec())
    .execute(conn)
    .await?;
    Ok(())
}

/// The credits of a record that is published now.
pub(super) struct Published {
    record: Uuid,
    /// None when they could not be read, so that they are read later.
    credits: Option<Vec<Credit>>,
}

/// Read the credits of a record before it is written, outside the transaction.
pub(super) async fn published(client: &Client, record: Uuid) -> Published {
    let read = tokio::time::timeout(PATIENCE, read(client, record)).await;
    Published {
        record,
        credits: read.ok().and_then(Result::ok),
    }
}

impl Published {
    /// True when the record has to be [`unsettle`]d, last in the transaction.
    pub(super) async fn write(&self, conn: &mut PgConnection, entity: Uuid) -> sqlx::Result<bool> {
        match &self.credits {
            Some(credits) => keep(conn, entity, self.record, credits).await,
            // Unread credits change nothing where none were kept.
            None => forget(conn, self.record).await,
        }
    }
}

#[derive(Default)]
pub(super) struct Fill {
    next: Option<Instant>,
    /// The credits of the records that this run looks at, from
    /// `artist_credits`.
    credits: HashMap<Uuid, Vec<Credit>>,
    /// A read failed in this run.
    down: bool,
    /// What an artist looked like when a check last found nothing to do, by
    /// check and artist.
    settled: HashMap<(Check, Uuid), u64>,
    /// Settled since the last save.
    unsaved: Vec<(Check, Uuid, u64)>,
    tried: HashMap<Uuid, Instant>,
    /// Credited artist records that were refused once, so that the credits
    /// that name them were read again.
    reread: HashSet<Uuid>,
    /// Artists with an album whose tags name another ID. They go first.
    seen: split::Seen,
    /// The rows of the checks, see [`kept`].
    whole: Kept<Album>,
    albums: split::Rows,
    unmatched: unmatched::Rows,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Check {
    Whole,
    Albums,
    Foreign,
    Unmatched,
}

impl Check {
    const ALL: [Self; 4] = [Self::Whole, Self::Albums, Self::Foreign, Self::Unmatched];

    /// The name in the check rows in `steps`.
    fn job(self) -> &'static str {
        match self {
            Self::Whole => "artist_entry:1",
            Self::Albums => "artist_albums:1",
            Self::Foreign => "artist_names:1",
            Self::Unmatched => "artist_unmatched:1",
        }
    }
}

impl Fill {
    /// Nothing to do for this artist until its facts change.
    fn settle(&mut self, check: Check, artist: Uuid, stamp: u64) {
        self.settled.insert((check, artist), stamp);
        self.unsaved.push((check, artist, stamp));
    }

    async fn load(&mut self, pool: &PgPool) -> sqlx::Result<()> {
        // A publish can unsettle an artist, so the table is the truth.
        self.settled.clear();
        for check in Check::ALL {
            for (artist, (seen, _)) in checks::load(pool, check.job()).await? {
                if let Ok(seen) = seen.parse() {
                    self.settled.insert((check, artist), seen);
                }
            }
        }
        Ok(())
    }

    async fn save(&mut self, pool: &PgPool) -> sqlx::Result<()> {
        for check in Check::ALL {
            let items: Vec<_> = self
                .unsaved
                .iter()
                .filter(|(of, ..)| *of == check)
                .map(|(_, artist, stamp)| (*artist, stamp.to_string()))
                .collect();
            checks::save(pool, check.job(), &items, SETTLED).await?;
        }
        self.unsaved.clear();
        Ok(())
    }

    fn is_settled(&self, check: Check, artist: Uuid, stamp: u64) -> bool {
        self.settled.get(&(check, artist)) == Some(&stamp)
    }

    /// Take the kept credits of these records.
    async fn load_credits(&mut self, pool: &PgPool, records: &[Uuid]) -> sqlx::Result<()> {
        type Named = (
            Uuid,
            Option<String>,
            Option<Uuid>,
            Option<Uuid>,
            Option<bool>,
        );
        let rows: Vec<Named> = sqlx::query_as(
            "SELECT r.record,c.name,c.mbid,c.artist_record,c.featured
                 FROM artist_credit_reads r LEFT JOIN artist_credits c ON c.record=r.record
                 WHERE r.record=ANY($1) ORDER BY r.record,c.position",
        )
        .bind(records)
        .fetch_all(pool)
        .await?;
        for (record, name, mbid, artist, featured) in rows {
            let credits = self.credits.entry(record).or_default();
            if let (Some(name), Some(featured)) = (name, featured) {
                credits.push(Credit {
                    name,
                    mbid,
                    record: artist,
                    featured,
                });
            }
        }
        Ok(())
    }

    /// Read the credits of these album records that are not known. False when
    /// some are still missing, at the deadline or after a failed read.
    async fn read_credits(
        &mut self,
        pool: &PgPool,
        client: &Client,
        records: &[Uuid],
        until: Instant,
    ) -> Result<bool> {
        let unknown: Vec<Uuid> = records
            .iter()
            .filter(|record| !self.credits.contains_key(record))
            .copied()
            .collect();
        if !unknown.is_empty() {
            self.load_credits(pool, &unknown).await?;
        }
        // In the order of the caller, which puts what it can settle first.
        let mut listed = HashSet::new();
        let missing: Vec<Uuid> = records
            .iter()
            .filter(|record| !self.credits.contains_key(record) && listed.insert(**record))
            .copied()
            .collect();
        // Several at a time: a whole library has many albums and songs.
        for chunk in missing.chunks(READS) {
            if self.down || Instant::now() > until {
                return Ok(false);
            }
            let found = join_all(chunk.iter().map(|&record| async move {
                let read = tokio::time::timeout(PATIENCE, read(client, record));
                (record, read.await)
            }))
            .await;
            for (record, credits) in found {
                match credits {
                    Ok(Ok(credits)) => {
                        let entity: Option<Uuid> = sqlx::query_scalar(
                            "SELECT m.entity_id FROM entity_metadata m
                             JOIN entities e ON e.id=m.entity_id AND e.kind IN ('album','track')
                             WHERE m.provider_entity_key=$1 LIMIT 1",
                        )
                        .bind(record)
                        .fetch_optional(pool)
                        .await?;
                        if let Some(entity) = entity {
                            let mut tx = pool.begin().await?;
                            if keep(&mut tx, entity, record, &credits).await? {
                                unsettle(&mut tx, &[record]).await?;
                            }
                            tx.commit().await?;
                        }
                        self.credits.insert(record, credits);
                    }
                    // The service can be restarting or busy.
                    Ok(Err(error)) => {
                        if !std::mem::replace(&mut self.down, true) {
                            tracing::warn!(target: "heya::metadata::wrong_artists", %error, "could not check album artist credits");
                        }
                    }
                    Err(_) => {
                        if !std::mem::replace(&mut self.down, true) {
                            tracing::warn!(target: "heya::metadata::wrong_artists", "timed out checking album artist credits");
                        }
                    }
                }
            }
        }
        Ok(!self.down)
    }
}

#[derive(Clone, sqlx::FromRow)]
struct Album {
    artist: Uuid,
    title: String,
    bound: String,
    /// None while the album is still being matched.
    record: Option<Uuid>,
    /// Its own tagged ID holds the match, whatever the artist tags say.
    tagged: bool,
}

struct Move {
    mbid: Uuid,
    record: Uuid,
}

fn fold(name: &str) -> String {
    name.trim().to_lowercase()
}

/// The artist that the albums name instead of the bound one. No album may
/// credit the bound artist, and all that credit this name must agree. One album
/// is enough only when its own ID matched it: a match by name can hit the
/// wrong artist once.
fn instead<'a>(
    name: &str,
    bound: Uuid,
    albums: impl Iterator<Item = (&'a [Credit], bool)>,
) -> Option<Move> {
    let mut others: BTreeMap<Uuid, Uuid> = BTreeMap::new();
    let (mut count, mut tagged) = (0, false);
    for (credits, own) in albums {
        if credits.iter().any(|credit| credit.mbid == Some(bound)) {
            return None;
        }
        let mut named = false;
        for credit in credits.iter().filter(|credit| credit.name == name) {
            if let Some(mbid) = credit.mbid {
                others.insert(mbid, credit.record?);
                named = true;
            }
        }
        if named {
            count += 1;
            tagged |= own;
        }
    }
    let mut others = others.into_iter();
    let (mbid, record) = others.next()?;
    (others.next().is_none() && (count > 1 || tagged)).then_some(Move { mbid, record })
}

/// Those of these artists that a file tag already speaks against.
async fn doubted(pool: &PgPool, artists: &[Uuid]) -> sqlx::Result<HashSet<Uuid>> {
    let found: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT a.parent_id FROM file_details d
         JOIN entity_files x ON x.file_id=d.file_id
         JOIN entities t ON t.id=x.entity_id AND t.kind='track'
         JOIN entities a ON a.id=t.parent_id
         JOIN entity_fields b ON b.field_type='detail' AND b.entity_id=a.parent_id AND b.key='musicbrainz'
           AND b.ordinal>=$1
         WHERE d.key='probe_music_tag_musicbrainz_albumartistid' AND lower(d.value)<>lower(b.value)
           AND a.parent_id=ANY($2) AND b.entity_id=ANY($2)",
    )
    .bind(PROVIDER_ORDINAL)
    .bind(artists)
    .fetch_all(pool)
    .await?;
    Ok(found.into_iter().collect())
}

async fn read(client: &Client, record: Uuid) -> Result<Vec<Credit>, Error> {
    let query = LinkQuery {
        relation: Some("artist_credit".into()),
        ..Default::default()
    };
    let page = match client.links(record, &query).await {
        Ok(page) => page,
        Err(Error::Service {
            status: 404 | 410, ..
        }) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(page
        .links
        .into_iter()
        .map(|link| Credit {
            name: fold(&link.title),
            mbid: link
                .target
                .filter(|t| t.scheme == "musicbrainz")
                .and_then(|t| super::tag_mbid(&t.value)),
            record: link.entity_id.filter(|id| !id.is_nil()),
            featured: link
                .role
                .is_some_and(|role| role.eq_ignore_ascii_case("featured")),
        })
        .collect())
}

/// Run the checks for as long as the metadata consumer runs.
pub(super) async fn run(pool: &PgPool, client: &Client) {
    let mut state = Fill::default();
    let mut cache = hierarchy::EditionCache::default();
    loop {
        if let Err(error) = pass(pool, client, &mut state, &mut cache).await {
            tracing::warn!(target: "heya::metadata::wrong_artists", %error, "could not check artists against their albums");
        }
        let next = state.next.unwrap_or_else(|| Instant::now() + PAUSE);
        tokio::time::sleep_until(next.max(Instant::now() + REST).into()).await;
    }
}

/// Check the matched artists against the credits of their matched albums.
pub(super) async fn pass(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    let now = Instant::now();
    if state.next.is_some_and(|next| next > now) {
        return Ok(());
    }
    // Only one server process checks a database at a time.
    let lock = PgAdvisoryLock::new("heya:metadata:wrong-artists");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        state.next = Some(now + PAUSE);
        return Ok(());
    };
    state.next = Some(now + PAUSE);
    state.down = false;
    state.credits.clear();
    state.load(pool).await?;
    // Each check has its own time, so a long one cannot starve the others.
    let until = || Instant::now() + BUDGET;
    let checked = async {
        whole(pool, client, state, cache, until()).await?;
        if state.down {
            return Ok(());
        }
        foreign::pass(pool, client, state, until()).await?;
        unmatched::pass(pool, client, state, cache, until()).await?;
        split::pass(pool, client, state, cache, until()).await
    }
    .await;
    // What is settled stays so, also when a later check failed.
    state.save(pool).await?;
    checked?;
    // A service that fails reads gets the full pause.
    if state.down {
        state.next = Some(Instant::now() + PAUSE);
    }
    let spent = now.elapsed();
    // Below the time of one check, none was cut off.
    if !state.down && spent < BUDGET {
        state.next = Some(Instant::now() + IDLE);
    }
    if spent > Duration::from_millis(500) {
        tracing::info!(target: "heya::metadata::wrong_artists",
            ms = spent.as_millis(),
            "checked artists against their albums"
        );
    }
    Ok(())
}

/// The matched artists with their albums, of all or of the `only` artists.
async fn credited_albums(pool: &PgPool, only: Option<&[Uuid]>) -> sqlx::Result<Vec<Album>> {
    let narrow = only.map_or("", |_| " AND e.id=ANY($2)");
    let sql = format!(
        "SELECT e.id AS artist,e.title,b.value AS bound,
                CASE WHEN am.match_state='ready' THEN am.provider_entity_key END AS record,
                EXISTS (SELECT FROM (SELECT * FROM entity_fields WHERE field_type='detail') t JOIN entity_fields p
                        ON p.field_type='detail' AND p.entity_id=t.entity_id AND p.key='musicbrainz' AND p.ordinal>=$1
                          AND lower(p.value)=lower(t.value)
                    WHERE t.entity_id=a.id AND t.ordinal=0
                      AND t.key IN ('musicbrainz','musicbrainz_release')) AS tagged
         FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='artist' AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=e.id
             AND key='musicbrainz' AND ordinal>=$1 ORDER BY ordinal LIMIT 1) b ON true
         JOIN entities a ON a.parent_id=e.id AND a.kind='album' AND a.available
         JOIN entity_metadata am ON am.entity_id=a.id
           AND (am.match_state IN ('queued','pending')
             OR am.match_state='ready' AND am.provider_entity_key IS NOT NULL)
         WHERE l.kind='music'{narrow}
         ORDER BY e.id,a.id"
    );
    let query = sqlx::query_as(sqlx::AssertSqlSafe(sql)).bind(PROVIDER_ORDINAL);
    if let Some(only) = only {
        return query.bind(only).fetch_all(pool).await;
    }
    let mut tx = hashed(pool).await?;
    let albums = query.fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(albums)
}

/// A read of every music artist is far quicker with its joins hashed than
/// with one index probe for each row.
async fn hashed(pool: &PgPool) -> sqlx::Result<sqlx::Transaction<'_, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL enable_nestloop = off")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// What the check of a whole entry reads of an artist.
fn entry_stamp(albums: &[Album]) -> u64 {
    stamp((
        albums.first().map(|album| (&album.title, &album.bound)),
        albums
            .iter()
            .map(|album| (album.record, album.tagged))
            .collect::<Vec<_>>(),
    ))
}

/// Move an entry whose albums all name another artist.
async fn whole(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    cache: &mut hierarchy::EditionCache,
    until: Instant,
) -> Result<()> {
    let now = Instant::now();
    let scope = state.whole.scope(pool, WHOLE, kept::ARTISTS).await?;
    let rows = credited_albums(pool, scope.only.as_deref()).await?;
    let albums = state.whole.update(scope, rows, |album| album.artist);
    let open: Vec<Uuid> = albums
        .chunk_by(|a, b| a.artist == b.artist)
        // An entry with an album that is still being matched comes back when
        // that changes.
        .filter(|entry| {
            entry.iter().all(|album| album.record.is_some())
                && !state.is_settled(Check::Whole, entry[0].artist, entry_stamp(entry))
        })
        .map(|entry| entry[0].artist)
        .collect();
    state.whole.keep(pool, WHOLE, &open).await?;
    // The artists that still wait for their check.
    let mut artists: Vec<_> = albums
        .chunk_by(|a, b| a.artist == b.artist)
        .filter(|albums| {
            let artist = albums[0].artist;
            albums.iter().all(|album| album.record.is_some())
                && !state.is_settled(Check::Whole, artist, entry_stamp(albums))
                && state.tried.get(&artist).is_none_or(|at| *at <= now)
        })
        .collect();
    if !artists.is_empty() {
        let open: Vec<Uuid> = artists.iter().map(|albums| albums[0].artist).collect();
        let doubted = doubted(pool, &open).await?;
        artists.sort_by_key(|albums| !doubted.contains(&albums[0].artist));
    }
    // Fetch what is missing several at a time, before the checks ask one by one.
    let records: Vec<Uuid> = albums.iter().filter_map(|album| album.record).collect();
    state.read_credits(pool, client, &records, until).await?;
    'artists: for albums in artists {
        let artist = &albums[0];
        let Some(bound) = super::tag_mbid(&artist.bound) else {
            continue;
        };
        let seen = entry_stamp(albums);
        for record in albums.iter().filter_map(|album| album.record) {
            if !state.read_credits(pool, client, &[record], until).await? {
                return Ok(());
            }
            // Most artists are settled by their first album.
            if state.credits[&record].iter().any(|c| c.mbid == Some(bound)) {
                state.settle(Check::Whole, artist.artist, seen);
                continue 'artists;
            }
        }
        let credits = albums.iter().filter_map(|album| {
            let credits = state.credits.get(&album.record?)?;
            Some((credits.as_slice(), album.tagged))
        });
        let Some(Move { mbid, record }) = instead(&fold(&artist.title), bound, credits) else {
            state.settle(Check::Whole, artist.artist, seen);
            continue;
        };
        if split::holds_albums(pool, artist.artist).await? {
            tracing::info!(target: "heya::metadata::wrong_artists", artist=%artist.title, entry=%artist.artist,
                "the entry stays: it has held albums");
            state.settle(Check::Whole, artist.artist, seen);
            continue;
        }
        let current = credited_albums(pool, Some(&[artist.artist])).await?;
        if entry_stamp(&current) != seen {
            state.whole.replace(artist.artist, current);
            continue;
        }
        // The item can change or lose its lookups while the credits are read.
        let job = match work::Job::find(pool, artist.artist).await {
            Ok(job) => job,
            Err(sqlx::Error::RowNotFound) => continue,
            Err(error) => return Err(error.into()),
        };
        if job.match_state != "ready" || job.review_choice_key.is_some() {
            continue;
        }
        match snapshots::rebind_artist(pool, client, &job, record, mbid, cache).await? {
            // One move in a pass keeps it short.
            Proof::Bound => {
                tracing::info!(target: "heya::metadata::wrong_artists", artist=%artist.title, from=%bound, to=%mbid,
                    "its albums credit another artist of this name");
                break;
            }
            // The service is still fetching the record. Ask again next pass.
            Proof::Waiting => {}
            Proof::No => {
                state.tried.insert(artist.artist, now + RETRY);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_redirect_takes_the_earlier_ones_along() {
        let change = |old: u128, new: u128| {
            serde_json::from_value::<Change>(serde_json::json!({
                "seq": 1, "entity_id": Uuid::from_u128(old), "action": "redirect",
                "target": Uuid::from_u128(new), "revision": 0, "language": "en",
            }))
            .unwrap()
        };
        let ends = ends(&[change(1, 2), change(3, 4), change(2, 5)]);
        let at = |id: u128| ends[&Uuid::from_u128(id)].as_u128();
        assert_eq!((at(1), at(2), at(3)), (5, 5, 4));
    }
}
