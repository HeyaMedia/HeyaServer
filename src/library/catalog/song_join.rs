//! One row per recording on an album. Files of one song that are numbered or
//! named differently make two songs at a scan. They are joined when they are
//! one cut at one place of an edition, or when the edition lists the recording
//! once and length and version words agree.

use std::{
    collections::{BTreeSet, HashMap},
    time::{Duration, Instant},
};

use anyhow::Result;
use heya_metadata_client::{
    Client,
    api::{
        LinkQuery,
        versions::{Agreement, SAME_CUT_MS, SAME_ENTRY_MS, Word, agreement, words},
    },
};
use sqlx::{Acquire, PgConnection, PgPool, postgres::PgAdvisoryLock};
use uuid::Uuid;

use super::plan::Plan;
use crate::metadata::checks;

const PAUSE: Duration = Duration::from_secs(600);
/// What was decided on an album holds while its songs stay as they are.
const JOB: &str = "song_join_1";
const DECIDED: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// A track list is not asked for again within this.
const LIST_KEPT: Duration = Duration::from_secs(3600);
const LIST_PAGES: i64 = 30;

/// The places of an edition at which it lists each recording.
type List = HashMap<Uuid, Vec<(i32, i32)>>;
type Lists = HashMap<Uuid, (Instant, Option<List>)>;

#[derive(Clone, Debug, sqlx::FromRow)]
struct Song {
    id: Uuid,
    key: String,
    recording: Uuid,
    disc: i32,
    number: Option<i32>,
    ms: Option<i64>,
    title: String,
    path: String,
    release: Option<Uuid>,
    /// A match or title chosen by hand: such a song is never joined away.
    by_hand: bool,
    /// Plays and places in lists.
    uses: i64,
}

impl Song {
    fn words(&self) -> BTreeSet<Word> {
        let name = self.path.rsplit('/').next().unwrap_or_default();
        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        let mut found = words(stem);
        found.extend(words(&self.title));
        found
    }
}

fn near(a: &Song, b: &Song, within: u64) -> bool {
    matches!((a.ms, b.ms), (Some(a), Some(b)) if a.abs_diff(b) <= within)
}

/// The songs of one recording on one album that are one row each. `editions`
/// are the releases that the album's files name, and `listed` says how often
/// an edition lists the recording, where that is known.
fn rows(
    songs: &[Song],
    editions: &BTreeSet<Uuid>,
    listed: &HashMap<Uuid, usize>,
) -> Vec<Vec<Song>> {
    // A file that names no release belongs to the only one, or to none when
    // the album has several.
    let one = (editions.len() == 1)
        .then(|| editions.iter().next().copied())
        .flatten();
    let mut by_edition: HashMap<Option<Uuid>, Vec<&Song>> = HashMap::new();
    for song in songs {
        let edition = song.release.or(one);
        if edition.is_some() || editions.is_empty() {
            by_edition.entry(edition).or_default().push(song);
        }
    }
    let mut found = Vec::new();
    for (edition, mut members) in by_edition {
        members.sort_by_key(|s| (s.disc, s.number, s.ms, s.id));
        // At one place, one cut is one song.
        let mut places: Vec<Vec<&Song>> = Vec::new();
        for song in members {
            match places.iter_mut().find(|p| {
                (p[0].disc, p[0].number) == (song.disc, song.number)
                    && near(p[0], song, SAME_CUT_MS)
            }) {
                Some(place) => place.push(song),
                None => places.push(vec![song]),
            }
        }
        // Over places only where the edition lists the recording once, and
        // then by the stricter length and the words.
        if edition.and_then(|e| listed.get(&e)) == Some(&1) {
            let mut joined: Vec<Vec<&Song>> = Vec::new();
            for place in places {
                match joined.iter_mut().find(|set| {
                    set.iter().all(|a| {
                        place.iter().all(|b| {
                            near(a, b, SAME_ENTRY_MS)
                                && agreement(&a.words(), &b.words()) == Agreement::Same
                        })
                    })
                }) {
                    Some(set) => set.extend(place),
                    None => joined.push(place),
                }
            }
            places = joined;
        }
        found.extend(
            places
                .into_iter()
                .filter(|set| set.len() > 1)
                .map(|set| set.into_iter().cloned().collect()),
        );
    }
    found
}

/// Whether how often an edition lists the recording can change the outcome.
fn wants_list(songs: &[Song], editions: &BTreeSet<Uuid>) -> bool {
    let once = editions.iter().map(|e| (*e, 1)).collect();
    let sizes = |listed| {
        let mut sizes: Vec<_> = rows(songs, editions, listed).iter().map(Vec::len).collect();
        sizes.sort_unstable();
        sizes
    };
    sizes(&once) != sizes(&HashMap::new())
}

/// The song that stays, and those that join it: the one with a choice by hand,
/// else at the place the edition lists, else with the most uses. Uses move to
/// the one that stays, and the row must stand at its right place.
fn survivor(mut set: Vec<Song>, places: &[(i32, i32)]) -> Option<(Song, Vec<Song>)> {
    set.sort_by_key(|s| {
        let listed = places.contains(&(s.disc, s.number.unwrap_or_default()));
        (!s.by_hand, !listed, -s.uses, s.disc, s.number, s.id)
    });
    let kept = set.remove(0);
    set.retain(|s| !s.by_hand);
    (!set.is_empty()).then_some((kept, set))
}

/// A file that goes to a song without its key: the song, the file, its part and
/// edition.
pub(super) type Placed = (Uuid, Uuid, i32, Option<String>);

/// Take the files of joined songs out of a plan: they are links of the song
/// that stayed, whose own title and place are not theirs to set.
pub(super) async fn placed(
    conn: &mut PgConnection,
    library: Uuid,
    plan: &mut Plan,
) -> Result<Vec<Placed>> {
    let keys: Vec<String> = plan
        .0
        .iter()
        .filter(|(_, item)| !item.chosen && item.layout.kind() == "track")
        .map(|(key, _)| key.clone())
        .collect();
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let joined: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT gone_key,into_id FROM song_joins
         WHERE library_id=$1 AND gone_key=ANY($2) AND undone_at IS NULL",
    )
    .bind(library)
    .bind(keys)
    .fetch_all(conn)
    .await?;
    let mut found = Vec::new();
    for (key, into) in joined {
        if let Some(item) = plan.0.remove(&key) {
            found.extend(
                item.links
                    .into_iter()
                    .map(|link| (into, link.file_id, link.part, link.edition)),
            );
        }
    }
    Ok(found)
}

pub async fn run(pool: &PgPool, client: &Client) {
    let mut lists = Lists::new();
    // What changed since the last pass is looked at again.
    let mut since: Option<crate::Timestamp> = None;
    loop {
        match pass(pool, client, &mut lists, since).await {
            Ok(Some(at)) => since = Some(at),
            // Held back by another process or by the limit: look again.
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "could not join the songs of one recording"),
        }
        tokio::time::sleep(PAUSE).await;
    }
}

async fn pass(
    pool: &PgPool,
    client: &Client,
    lists: &mut Lists,
    since: Option<crate::Timestamp>,
) -> Result<Option<crate::Timestamp>> {
    let lock = PgAdvisoryLock::new("heya:metadata:song-join");
    let Some(mut held) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(None);
    };
    let result = join_all(pool, &mut held, client, lists, since).await;
    held.release_now().await?;
    result
}

/// While this file holds a number, no more albums than that are ever joined.
/// It lets a first batch be looked at before the rest.
fn allowed() -> Option<i64> {
    std::fs::read_to_string(crate::storage::dir("song-joins").join("limit"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
}

async fn join_all(
    pool: &PgPool,
    conn: &mut PgConnection,
    client: &Client,
    lists: &mut Lists,
    since: Option<crate::Timestamp>,
) -> Result<Option<crate::Timestamp>> {
    let started: crate::Timestamp = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut *conn)
        .await?;
    let albums: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT t.library_id,t.parent_id FROM entities t
         JOIN entity_metadata m ON m.entity_id=t.id AND m.match_state='ready'
         WHERE t.kind='track' AND t.available AND m.provider_entity_key IS NOT NULL
           AND ($1::timestamptz IS NULL OR t.parent_id IN
               (SELECT parent_id FROM entities WHERE kind='track' AND changed_at>=$1))
         GROUP BY t.library_id,t.parent_id,m.provider_entity_key HAVING count(*)>1
         ORDER BY t.parent_id",
    )
    .bind(since)
    .fetch_all(&mut *conn)
    .await?;
    let albums: BTreeSet<(Uuid, Uuid)> = albums.into_iter().collect();
    let decided = checks::load(pool, JOB).await?;
    for (library, album) in albums {
        if let Some(limit) = allowed() {
            let done: i64 = sqlx::query_scalar("SELECT count(DISTINCT album_id) FROM song_joins")
                .fetch_one(&mut *conn)
                .await?;
            if done >= limit {
                return Ok(None);
            }
        }
        let old = decided.get(&album).map(|(stamp, _)| stamp.as_str());
        match join_album(conn, client, lists, library, album, old).await {
            Ok(Some(stamp)) => checks::save(pool, JOB, &[(album, stamp)], DECIDED).await?,
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, %album, "could not join the songs of an album");
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(Some(started))
}

/// The track list of a release, or nothing where it cannot be told.
async fn track_list(client: &Client, lists: &mut Lists, release: Uuid) -> Option<List> {
    if let Some((read, found)) = lists.get(&release)
        && read.elapsed() < LIST_KEPT
    {
        return found.clone();
    }
    let mut list = List::new();
    let mut whole = false;
    for page in 0..LIST_PAGES {
        let query = LinkQuery {
            relation: Some("track".into()),
            limit: Some(100),
            offset: Some(page * 100),
            ..Default::default()
        };
        let Ok(found) = client.links(release, &query).await else {
            break;
        };
        for link in &found.links {
            if let Some(recording) = link.entity_id {
                list.entry(recording)
                    .or_default()
                    .push((link.medium.unwrap_or(1), link.position.unwrap_or_default()));
            }
        }
        if found.next.is_none() {
            whole = true;
            break;
        }
    }
    let found = (whole && !list.is_empty()).then_some(list);
    lists.insert(release, (Instant::now(), found.clone()));
    found
}

async fn songs(conn: &mut PgConnection, album: Uuid) -> Result<Vec<Song>> {
    Ok(sqlx::query_as(
        "SELECT t.id,t.entity_key AS key,m.provider_entity_key::uuid AS recording,
                coalesce(n.disc_number,1) AS disc,n.track_number AS number,
                t.duration_ms::bigint AS ms,t.title,f.path,
                (SELECT CASE WHEN count(DISTINCT lower(d.value))=1
                            THEN tag_mbid(min(d.value)) END
                 FROM entity_files x JOIN file_details d ON d.file_id=x.file_id
                     AND d.key='probe_music_tag_musicbrainz_albumid'
                 WHERE x.entity_id=t.id) AS release,
                (m.review_choice_key IS NOT NULL OR EXISTS (SELECT FROM entity_fields o
                    WHERE o.field_type='edit' AND o.entity_id=t.id) OR EXISTS (SELECT FROM song_joins j
                    WHERE j.undone_at IS NOT NULL AND t.id IN (j.gone_id,j.into_id))) AS by_hand,
                coalesce((SELECT sum(p.play_count) FROM account_items p WHERE p.position_unit IS NOT NULL AND p.entity_id=t.id),0)
                    +(SELECT count(*) FROM list_items i JOIN lists l ON i.origin='saved' AND l.origin='saved' AND l.id=i.list_id
                      WHERE i.entity_id=t.id AND l.type<>'queue') AS uses
         FROM entities t
         JOIN entity_specs n ON n.kind='track' AND n.id=t.id
         JOIN entity_metadata m ON m.entity_id=t.id AND m.match_state='ready'
             AND m.provider_entity_key IS NOT NULL
         JOIN LATERAL (SELECT f.path FROM entity_files x JOIN library_files f ON f.id=x.file_id
             WHERE x.entity_id=t.id AND f.status='ok' AND f.class='primary'
             ORDER BY f.id LIMIT 1) f ON true
         WHERE t.parent_id=$1 AND t.kind='track' AND t.available",
    )
    .bind(album)
    .fetch_all(conn)
    .await?)
}

/// Join what can be joined on an album. Gives the stamp to keep when the album
/// is decided, and nothing when it has to be looked at again.
async fn join_album(
    conn: &mut PgConnection,
    client: &Client,
    lists: &mut Lists,
    library: Uuid,
    album: Uuid,
    decided: Option<&str>,
) -> Result<Option<String>> {
    let mut found = songs(conn, album).await?;
    found.sort_by_key(|s| s.id);
    let facts: Vec<_> = found
        .iter()
        .map(|s| {
            (
                s.id,
                s.recording,
                s.disc,
                s.number,
                s.ms,
                s.release,
                s.by_hand,
            )
        })
        .collect();
    let stamp = checks::stamp(&facts).to_string();
    if decided == Some(stamp.as_str()) {
        return Ok(None);
    }
    let editions: BTreeSet<Uuid> = found.iter().filter_map(|s| s.release).collect();
    let mut by_recording: HashMap<Uuid, Vec<Song>> = HashMap::new();
    for song in found {
        by_recording.entry(song.recording).or_default().push(song);
    }
    let (mut joins, mut unknown) = (Vec::new(), false);
    for (recording, set) in by_recording {
        if set.len() < 2 {
            continue;
        }
        let mut listed = HashMap::new();
        let mut places = Vec::new();
        if wants_list(&set, &editions) {
            for edition in &editions {
                match track_list(client, lists, *edition).await {
                    Some(list) => {
                        let at = list.get(&recording).cloned().unwrap_or_default();
                        listed.insert(*edition, at.len());
                        places.extend(at);
                    }
                    None => unknown = true,
                }
            }
        }
        joins.extend(
            rows(&set, &editions, &listed)
                .into_iter()
                .filter_map(|set| survivor(set, &places)),
        );
    }
    if !joins.is_empty() {
        if !apply(conn, library, album, &joins).await? {
            return Ok(None);
        }
        crate::http::songs_joined();
    }
    Ok((!unknown).then_some(stamp))
}

/// What accounts and the scan put on a joined song goes to the one that stays.
/// Both have `$1` for the song that stays and `$2` for the one that goes.
const MOVES: &[&str] = &[
    "UPDATE entity_files f SET entity_id=$1 WHERE f.entity_id=$2 AND NOT EXISTS (
         SELECT FROM entity_files k WHERE k.entity_id=$1 AND k.file_id=f.file_id)",
    "UPDATE entity_fields d SET entity_id=$1 WHERE d.field_type='detail' AND d.entity_id=$2 AND NOT EXISTS (
         SELECT FROM entity_fields k WHERE k.field_type='detail' AND k.entity_id=$1 AND k.key=d.key)",
    "UPDATE account_items k SET play_count=k.play_count+g.play_count,
         last_played_at=greatest(k.last_played_at,g.last_played_at),
         finished=k.finished OR g.finished,updated_at=now()
     FROM account_items g WHERE k.position_unit IS NOT NULL AND g.position_unit IS NOT NULL
         AND k.entity_id=$1 AND g.entity_id=$2
         AND g.account_id=k.account_id",
    // When the kept row only has lyrics, carry that choice onto the
    // progress row before moving it. The choice on the kept song wins.
    "UPDATE account_items g SET chosen=k.chosen,hidden=k.hidden,shift_ms=k.shift_ms
     FROM account_items k WHERE k.entity_id=$1 AND g.entity_id=$2 AND k.account_id=g.account_id
     AND k.position_unit IS NULL AND k.shift_ms IS NOT NULL AND g.position_unit IS NOT NULL",
    "DELETE FROM account_items k USING account_items g
     WHERE k.entity_id=$1 AND g.entity_id=$2 AND k.account_id=g.account_id
     AND k.position_unit IS NULL AND k.shift_ms IS NOT NULL AND g.position_unit IS NOT NULL",
    "UPDATE account_items p SET entity_id=$1 WHERE p.position_unit IS NOT NULL AND p.entity_id=$2
     AND NOT EXISTS (SELECT FROM account_items k WHERE k.position_unit IS NOT NULL
         AND k.entity_id=$1 AND k.account_id=p.account_id)",
    "UPDATE lists l SET current_item_id=k.id FROM list_items i JOIN list_items k
         ON k.origin='saved' AND i.origin='saved' AND k.list_id=i.list_id AND k.entity_id=$1
     WHERE l.origin='saved' AND l.current_item_id=i.id AND i.entity_id=$2",
    "DELETE FROM list_items i USING lists l WHERE l.origin='saved' AND i.origin='saved' AND l.id=i.list_id AND l.type<>'queue'
         AND i.entity_id=$2 AND EXISTS (
         SELECT FROM list_items k WHERE k.origin='saved' AND k.list_id=i.list_id AND k.entity_id=$1)",
    "UPDATE list_items SET entity_id=$1 WHERE origin='saved' AND entity_id=$2",
    "UPDATE list_link_items SET entity_id=$1 WHERE entity_id=$2",
    "UPDATE play_events SET entity_id=$1 WHERE entity_id=$2",
    "UPDATE playbacks SET entity_id=$1 WHERE entity_id=$2",
    "UPDATE playbacks SET next_entity_id=$1 WHERE next_entity_id=$2",
    "UPDATE cast_playbacks SET entity_id=$1 WHERE entity_id=$2",
    "UPDATE lists SET queue_page_entity_id=$1 WHERE origin='saved' AND queue_page_entity_id=$2",
    "UPDATE lists SET queue_music_seed_id=$1 WHERE origin='saved' AND queue_music_seed_id=$2",
    // A mix that held both holds the song once.
    "DELETE FROM list_items m WHERE m.origin='mix' AND m.entity_id=$2 AND EXISTS (SELECT FROM list_items k
         WHERE k.origin='mix' AND k.account_id=m.account_id AND k.mix_key=m.mix_key AND k.entity_id=$1)",
    "UPDATE list_items m SET entity_id=$1 WHERE m.origin='mix' AND m.entity_id=$2",
    // The same for the rounds of a playlist that changes on chosen days.
    "DELETE FROM list_items s WHERE s.origin='round' AND s.entity_id=$2 AND EXISTS (SELECT FROM list_items k
         WHERE k.origin='round' AND k.round_list_id=s.round_list_id AND k.round=s.round AND k.entity_id=$1)",
    "UPDATE list_items s SET entity_id=$1 WHERE s.origin='round' AND s.entity_id=$2",
    // Who added a song to a shared playlist.
    "UPDATE list_additions a SET entity_id=$1 WHERE a.entity_id=$2 AND NOT EXISTS (
         SELECT FROM list_additions k WHERE k.list_id=a.list_id AND k.entity_id=$1)",
    "UPDATE room_items SET entity_id=$1 WHERE entity_id=$2",
    "UPDATE song_lyrics l SET entity_id=$1 WHERE l.entity_id=$2 AND NOT EXISTS (
         SELECT FROM song_lyrics k WHERE k.entity_id=$1)",
    "INSERT INTO account_items AS k(account_id,entity_id,chosen,hidden,shift_ms)
     SELECT account_id,$1,chosen,hidden,shift_ms FROM account_items
     WHERE entity_id=$2 AND shift_ms IS NOT NULL
     ON CONFLICT(account_id,entity_id) DO UPDATE SET
         chosen=excluded.chosen,hidden=excluded.hidden,shift_ms=excluded.shift_ms
     WHERE k.shift_ms IS NULL",
    // A child must not see the song because its other copy was the marked one.
    "UPDATE explicit_songs x SET entity_id=$1 WHERE x.entity_id=$2 AND NOT EXISTS (
         SELECT FROM explicit_songs k WHERE k.entity_id=$1 AND k.source=x.source)",
    "SELECT set_explicit(ARRAY[$1::uuid],ARRAY[$1::uuid],x.source) FROM explicit_songs x
     WHERE x.entity_id=$1 AND $1<>$2::uuid",
    // An ID that led to the song that goes now leads on.
    "UPDATE song_joins SET into_id=$1 WHERE into_id=$2 AND undone_at IS NULL",
    "UPDATE entities k SET added_at=least(k.added_at,g.added_at),changed_at=clock_timestamp() FROM entities g
     WHERE k.id=$1 AND g.id=$2",
];

async fn apply(
    conn: &mut PgConnection,
    library: Uuid,
    album: Uuid,
    joins: &[(Song, Vec<Song>)],
) -> Result<bool> {
    let mut tx = conn.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='10s'")
        .execute(&mut *tx)
        .await?;
    let songs: Vec<Uuid> = joins
        .iter()
        .flat_map(|(kept, gone)| std::iter::once(kept.id).chain(gone.iter().map(|s| s.id)))
        .collect();
    let mut affected: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM entities WHERE id=ANY($1) ORDER BY id FOR UPDATE")
            .bind(&songs)
            .fetch_all(&mut *tx)
            .await?;
    // A file under inspection can still change where its song belongs.
    let waits: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_files x JOIN library_files f ON f.id=x.file_id
             WHERE x.entity_id=ANY($1) AND (f.inspection_pending OR f.rescan_needed))",
    )
    .bind(&affected)
    .fetch_one(&mut *tx)
    .await?;
    if waits || affected.len() != songs.len() {
        return Ok(false);
    }
    // The entity locks stop new rows, but a listener can still edit an
    // existing lyric choice. Lock both halves before taking the snapshot
    // and moving progress so we cannot copy a choice and delete a newer one.
    sqlx::query(
        "SELECT FROM account_items WHERE entity_id=ANY($1)
             AND (position_unit IS NOT NULL OR shift_ms IS NOT NULL)
         ORDER BY account_id,entity_id FOR UPDATE",
    )
    .bind(&songs)
    .execute(&mut *tx)
    .await?;
    affected.push(album);
    // The credits of a song that goes, go with it.
    affected.extend(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT DISTINCT artist_id FROM item_credits WHERE credit_type='artist' AND entity_id=ANY($1)",
        )
        .bind(&songs)
        .fetch_all(&mut *tx)
        .await?,
    );
    let was = super::visible(&mut tx, library, &affected).await?;
    for (kept, gone) in joins {
        for old in gone {
            sqlx::query(
                "INSERT INTO song_joins(gone_id,gone_key,library_id,into_id,album_id,kept)
                 VALUES($1,$2,$3,$4,$5,jsonb_build_object(
                     'entity',(SELECT to_jsonb(e) FROM entities e WHERE id=$1),
                     'track',(SELECT to_jsonb(t) FROM entity_specs t WHERE t.kind='track' AND id=$1),
                     'metadata',(SELECT to_jsonb(m) FROM entity_metadata m WHERE entity_id=$1),
                     'details',(SELECT jsonb_agg(to_jsonb(d)) FROM entity_fields d WHERE d.field_type='detail' AND entity_id=$1),
                     'files',(SELECT jsonb_agg(to_jsonb(f)) FROM entity_files f WHERE entity_id=$1),
                     'progress',(SELECT jsonb_agg(to_jsonb(p)-'chosen'-'hidden'-'shift_ms') FROM account_items p
                         WHERE p.position_unit IS NOT NULL AND entity_id IN ($1,$4)),
                     'lists',(SELECT jsonb_agg(to_jsonb(i)) FROM list_items i WHERE i.origin='saved' AND entity_id=$1),
                     'plays',(SELECT jsonb_agg(p.id) FROM play_events p WHERE entity_id=$1)))",
            )
            .bind(old.id)
            .bind(&old.key)
            .bind(library)
            .bind(kept.id)
            .bind(album)
            .execute(&mut *tx)
            .await?;
            for &statement in MOVES {
                sqlx::query(statement)
                    .bind(kept.id)
                    .bind(old.id)
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query("DELETE FROM entities WHERE id=$1")
                .bind(old.id)
                .execute(&mut *tx)
                .await?;
        }
    }
    super::project::refresh(&mut tx, library, &affected).await?;
    let mut now = super::visible(&mut tx, library, &affected).await?;
    let mut events = Vec::new();
    for (id, (item, stamp)) in was {
        match now.remove(&id) {
            None => events.push((Some(item), None)),
            Some((current, updated)) if stamp != updated => {
                events.push((Some(item), Some(current)));
            }
            _ => {}
        }
    }
    events.extend(now.into_values().map(|(item, _)| (None, Some(item))));
    crate::http::notify_catalog_batch(&mut tx, library, events).await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests;
