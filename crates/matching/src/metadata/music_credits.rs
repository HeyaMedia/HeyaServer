//! Save the MusicBrainz credits that file tags do not give, a few albums at a time.
//! Rows have the source `provider`. A tag or user credit for the same person
//! and role takes their place.
use super::{checks, work::ACTIVE_LIBRARIES};
use anyhow::Result;
use heya_metadata_client::{
    Client, Uuid,
    api::{ArtistRole, CreditPage, CreditRequest},
};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

/// Albums read from the service in one pass, and the pause between passes.
const BATCH: usize = 16;
const PAUSE: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(300);
/// Albums looked at in one pass.
const SCANNED: i64 = 64;
/// Credits are seldom added later. A new match or tag asks again at once.
const DAYS: u64 = 30;
const RETRY: Duration = Duration::from_secs(10 * 60);
/// Limits of one request and of one album or track.
const RECORDINGS: usize = 500;
const RELEASES: usize = 16;
const CREDITS: usize = 200;

const JOB: &str = "music_credits:2";

#[derive(Default)]
pub(super) struct Fill {
    next: Option<Instant>,
    after: Uuid,
    /// A stamp of the IDs sent for each album, and when to send them again.
    read: HashMap<Uuid, (String, Instant)>,
    /// The reads of earlier runs of the server are in `read`.
    loaded: bool,
}

#[derive(sqlx::FromRow)]
struct Album {
    id: Uuid,
    library_id: Uuid,
}

/// One contributor row, without its entity and position.
#[derive(Clone, PartialEq, sqlx::FromRow)]
struct Row {
    role: String,
    label: String,
    name: String,
    instrument: Option<String>,
    artist_id: Option<Uuid>,
    musicbrainz_key: Option<Uuid>,
}

/// When to ask again for an album. Two weeks keep a whole library from coming due together.
fn again(album: Uuid) -> Duration {
    let days = DAYS + u64::from(album.as_bytes()[15]) % 15;
    Duration::from_secs(days * 24 * 60 * 60)
}

/// The stored role for a MusicBrainz relationship type.
fn role(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "composer" | "writer" => "composer",
        "lyricist" | "librettist" => "lyricist",
        "conductor" | "chorus master" => "conductor",
        "orchestra" | "performing orchestra" => "orchestra",
        "performer" | "instrument" | "vocal" => "performer",
        "producer" => "producer",
        "engineer" | "sound" | "audio" | "recording" | "mastering" | "balance" | "editor" => {
            "engineer"
        }
        "mix" | "mix-DJ" => "mixer",
        "remixer" => "remixer",
        "arranger" | "instrument arranger" | "vocal arranger" | "orchestrator" => "arranger",
        _ => return None,
    })
}

/// Instruments and voices, without words that qualify the person.
fn instruments(credit: &ArtistRole) -> Vec<&str> {
    let mut found: Vec<&str> = credit
        .attributes
        .iter()
        .map(String::as_str)
        .filter(|name| {
            !matches!(
                *name,
                "additional" | "guest" | "solo" | "assistant" | "co" | "executive" | "associate"
            )
        })
        .collect();
    if found.is_empty() && credit.role == "vocal" {
        found.push("vocals");
    }
    found
}

/// One row for each person and role, leaving out what tags and users gave.
fn rows<'a>(
    credits: impl Iterator<Item = &'a ArtistRole>,
    taken: &[Row],
    artists: &HashMap<Uuid, Uuid>,
) -> Vec<Row> {
    let mut found: Vec<Row> = Vec::new();
    let mut seen: HashMap<(&str, Uuid), usize> = HashMap::new();
    for credit in credits {
        let Some(role) = role(&credit.role) else {
            continue;
        };
        let name = credit.name.trim();
        let folded = name.to_lowercase();
        if name.is_empty()
            || taken.iter().any(|row| {
                row.role == role
                    && (row.musicbrainz_key == Some(credit.artist)
                        || row.name.trim().to_lowercase() == folded)
            })
        {
            continue;
        }
        let played = if matches!(role, "performer" | "arranger") {
            instruments(credit)
        } else {
            Vec::new()
        };
        let at = *seen.entry((role, credit.artist)).or_insert_with(|| {
            found.push(Row {
                role: role.into(),
                label: credit.role.clone(),
                name: name.into(),
                instrument: None,
                artist_id: artists.get(&credit.artist).copied(),
                musicbrainz_key: Some(credit.artist),
            });
            found.len() - 1
        });
        for instrument in played {
            let list = found[at].instrument.get_or_insert_default();
            if !list.split(", ").any(|other| other == instrument) {
                if !list.is_empty() {
                    list.push_str(", ");
                }
                list.push_str(instrument);
            }
        }
    }
    found.truncate(CREDITS);
    found
}

/// The recording of each track of an album, and the album's release.
type Identities = (BTreeMap<Uuid, Uuid>, Option<Uuid>);

/// The identities of several albums, in one statement. A matched ID, which has
/// the higher ordinal, comes before a tagged one.
async fn identities(pool: &PgPool, albums: &[Uuid]) -> Result<HashMap<Uuid, Identities>> {
    let found: Vec<(Uuid, Uuid, String, String)> = sqlx::query_as(
        "SELECT i.album,e.id,e.kind,d.value FROM (
             SELECT a.id,a.id AS album FROM unnest($1::uuid[]) a(id)
             UNION ALL
             SELECT t.id,t.parent_id FROM entities t
             WHERE t.parent_id=ANY($1) AND t.kind='track' AND t.available
         ) i
         JOIN entities e ON e.id=i.id
         CROSS JOIN LATERAL (
             SELECT value FROM entity_fields
             WHERE field_type='detail' AND entity_id=e.id
               AND key=CASE e.kind WHEN 'album' THEN 'musicbrainz_release' ELSE 'musicbrainz' END
             ORDER BY ordinal DESC LIMIT 1
         ) d",
    )
    .bind(albums)
    .fetch_all(pool)
    .await?;
    let mut all: HashMap<Uuid, Identities> = HashMap::new();
    for (album, id, kind, value) in found {
        let (tracks, release) = all.entry(album).or_default();
        match super::tag_mbid(&value) {
            Some(mbid) if kind == "track" => {
                tracks.insert(id, mbid);
            }
            mbid if kind == "album" => *release = mbid,
            _ => {}
        }
    }
    Ok(all)
}

/// Replace the provider rows of one album where they differ.
async fn save(
    pool: &PgPool,
    album: &Album,
    tracks: &BTreeMap<Uuid, Uuid>,
    release: Option<Uuid>,
    page: &CreditPage,
) -> Result<()> {
    let entities: Vec<Uuid> = tracks.keys().copied().chain([album.id]).collect();
    let people: HashSet<Uuid> = page
        .releases
        .values()
        .flatten()
        .chain(page.recordings.values().flat_map(|recording| {
            recording
                .credits
                .iter()
                .chain(recording.works.iter().flat_map(|work| &work.credits))
        }))
        .map(|credit| credit.artist)
        .collect();
    let people: Vec<String> = people.iter().map(Uuid::to_string).collect();
    let artists: HashMap<Uuid, Uuid> = sqlx::query_as::<_, (String, Uuid)>(
        // Find the few IDs first, then each artist by its key: the planner
        // would otherwise read every artist of the library.
        "WITH found AS MATERIALIZED (
             SELECT entity_id,lower(value) AS mbid FROM entity_fields
             WHERE field_type='detail' AND key='musicbrainz' AND lower(value)=ANY($2)
         )
         SELECT f.mbid,a.id FROM found f CROSS JOIN LATERAL (
             SELECT a.id FROM entities e JOIN entity_specs a ON a.kind='artist' AND a.id=e.id
             WHERE e.id=f.entity_id AND e.library_id=$1 AND e.kind='artist' AND e.available
             OFFSET 0
         ) a",
    )
    .bind(album.library_id)
    .bind(&people)
    .fetch_all(pool)
    .await?
    .into_iter()
    .filter_map(|(mbid, id)| Some((super::tag_mbid(&mbid)?, id)))
    .collect();

    let mut tx = pool.begin().await?;
    // A scan or another pass may have removed an entity since it was read.
    let present: HashSet<Uuid> =
        sqlx::query_scalar("SELECT id FROM entities WHERE id=ANY($1) FOR SHARE")
            .bind(&entities)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    for &entity in entities.iter().filter(|id| present.contains(id)) {
        let saved: Vec<(String, Row)> = sqlx::query_as::<_, Saved>(
            "SELECT source,role,label,name,instrument,artist_id,musicbrainz_key
             FROM music_contributors WHERE entity_id=$1 ORDER BY source,ordinal",
        )
        .bind(entity)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|saved| (saved.source, saved.row))
        .collect();
        let (current, taken): (Vec<_>, Vec<_>) = saved
            .into_iter()
            .partition(|(source, _)| source == "provider");
        let current: Vec<Row> = current.into_iter().map(|(_, row)| row).collect();
        let taken: Vec<Row> = taken.into_iter().map(|(_, row)| row).collect();
        let recording = tracks.get(&entity).and_then(|id| page.recordings.get(id));
        let wanted = if entity == album.id {
            let credits = release.and_then(|id| page.releases.get(&id));
            rows(credits.into_iter().flatten(), &taken, &artists)
        } else {
            // A work gives its writers, not the people on the recording.
            let writers = recording
                .into_iter()
                .flat_map(|r| r.works.iter())
                .flat_map(|work| &work.credits)
                .filter(|c| matches!(role(&c.role), Some("composer" | "lyricist" | "arranger")));
            let credits = recording
                .into_iter()
                .flat_map(|r| &r.credits)
                .chain(writers);
            rows(credits, &taken, &artists)
        };
        if wanted != current {
            sqlx::query("DELETE FROM music_contributors WHERE entity_id=$1 AND source='provider'")
                .bind(entity)
                .execute(&mut *tx)
                .await?;
            for (ordinal, row) in wanted.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO music_contributors
                         (entity_id,source,ordinal,role,label,name,instrument,artist_id,musicbrainz_key)
                     VALUES ($1,'provider',$2,$3,$4,$5,$6,$7,$8)",
                )
                .bind(entity)
                .bind(ordinal as i32)
                .bind(&row.role)
                .bind(&row.label)
                .bind(&row.name)
                .bind(&row.instrument)
                .bind(row.artist_id)
                .bind(row.musicbrainz_key)
                .execute(&mut *tx)
                .await?;
            }
        }
        if entity != album.id {
            save_works(&mut tx, entity, recording).await?;
        }
    }
    super::music_facts::save(&mut tx, album.id, &present, tracks, release, page).await?;
    // A name from a tag may now stand beside its person. No names to split by
    // here: reading all known names for every album takes too long, and the
    // scan splits.
    crate::library::tidy_credits(&mut tx, &entities, false).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Saved {
    source: String,
    #[sqlx(flatten)]
    row: Row,
}

/// Works from tags or a user replace the provider's list.
async fn save_works(
    tx: &mut super::Tx<'_>,
    track: Uuid,
    recording: Option<&heya_metadata_client::api::RecordingCredits>,
) -> Result<()> {
    let (tagged, current): (bool, Vec<Uuid>) = sqlx::query_as(
        "SELECT coalesce(bool_or(source<>'provider'),false),
                coalesce(array_agg(musicbrainz_key ORDER BY ordinal)
                    FILTER (WHERE source='provider'),'{}')
         FROM music_works WHERE entity_id=$1",
    )
    .bind(track)
    .fetch_one(&mut **tx)
    .await?;
    let works: Vec<_> = recording
        .into_iter()
        .flat_map(|r| &r.works)
        .filter(|work| !tagged && !work.title.trim().is_empty())
        .take(CREDITS)
        .collect();
    if works.iter().map(|work| work.id).eq(current.iter().copied()) {
        return Ok(());
    }
    sqlx::query("DELETE FROM music_works WHERE entity_id=$1 AND source='provider'")
        .bind(track)
        .execute(&mut **tx)
        .await?;
    for (ordinal, work) in works.iter().enumerate() {
        sqlx::query(
            "INSERT INTO music_works(entity_id,source,ordinal,musicbrainz_key,title)
             SELECT id,'provider',$2,$3,$4 FROM entity_specs WHERE kind='track' AND id=$1",
        )
        .bind(track)
        .bind(ordinal as i32)
        .bind(work.id)
        .bind(&work.title)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Read and save the credits of at most a few albums.
pub(super) async fn pass(pool: &PgPool, client: &Client, state: &mut Fill) -> Result<()> {
    let now = Instant::now();
    if state.next.is_some_and(|next| next > now) {
        return Ok(());
    }
    state.next = Some(now + PAUSE);
    if !state.loaded {
        state.read = checks::load(pool, JOB)
            .await?
            .into_iter()
            .map(|(album, (sent, left))| (album, (sent, now + left)))
            .collect();
        state.after = checks::last(pool, JOB).await?.unwrap_or_default();
        state.loaded = true;
    }
    let sql = format!(
        "SELECT e.id,e.library_id FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='album' AND e.available
         WHERE e.id>$1 ORDER BY e.id LIMIT $2"
    );
    let albums: Vec<Album> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(state.after)
        .bind(SCANNED)
        .fetch_all(pool)
        .await?;
    let mut examined = 0;
    let mut all = CreditRequest::default();
    let mut asked = Vec::new();
    let mut after = state.after;
    let ids: Vec<Uuid> = albums.iter().map(|album| album.id).collect();
    let mut found = identities(pool, &ids).await?;
    for album in &albums {
        let (tracks, release) = found.remove(&album.id).unwrap_or_default();
        let mut recordings: Vec<Uuid> = tracks.values().copied().collect();
        recordings.sort_unstable();
        recordings.dedup();
        recordings.truncate(RECORDINGS);
        let request = CreditRequest {
            recordings,
            releases: release.into_iter().collect(),
        };
        let sent = checks::stamp((&request.recordings, &request.releases)).to_string();
        let fresh = state
            .read
            .get(&album.id)
            .is_some_and(|(before, until)| *before == sent && now < *until);
        if !fresh && request != CreditRequest::default() {
            if asked.len() == BATCH
                || all.recordings.len() + request.recordings.len() > RECORDINGS
                || all.releases.len() + request.releases.len() > RELEASES
            {
                break;
            }
            all.recordings.extend(&request.recordings);
            all.releases.extend(&request.releases);
            asked.push((album, tracks, release, sent));
        }
        after = album.id;
        examined += 1;
    }
    let reads = asked.len();
    if reads > 0 {
        for ids in [&mut all.recordings, &mut all.releases] {
            ids.sort_unstable();
            ids.dedup();
        }
        match tokio::time::timeout(Duration::from_secs(20), client.credits(&all)).await {
            Ok(Ok(page)) => {
                for (album, tracks, release, sent) in asked {
                    save(pool, album, &tracks, release, &page).await?;
                    let wait = again(album.id);
                    checks::save(pool, JOB, &[(album.id, sent.clone())], wait).await?;
                    state.read.insert(album.id, (sent, now + wait));
                }
            }
            // The service is busy, old or has no MusicBrainz copy yet.
            Ok(Err(error)) => {
                tracing::warn!(target: "heya::metadata::music_credits", albums = reads, %error, "could not read music credits");
                state.next = Some(now + RETRY);
                return Ok(());
            }
            Err(_) => {
                tracing::warn!(target: "heya::metadata::music_credits", albums = reads, "timed out reading music credits");
                state.next = Some(now + RETRY);
                return Ok(());
            }
        }
    }
    state.after = after;
    if examined == albums.len() && albums.len() < SCANNED as usize {
        state.after = Uuid::nil();
        if reads == 0 {
            state.next = Some(now + IDLE);
        }
    }
    Ok(())
}
