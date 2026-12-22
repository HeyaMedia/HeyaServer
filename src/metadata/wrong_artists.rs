//! Move an artist that a wrong tag bound to another artist of the same name.
//! The credits of the matched albums decide. A wrong match is worse than none,
//! so mixed or thin evidence changes nothing, and an administrator's choice
//! stays.

use super::{
    PROVIDER_ORDINAL, hierarchy,
    snapshots::{self, Proof},
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use heya_metadata_client::{Client, Error, Uuid, api::LinkQuery};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

const PAUSE: Duration = Duration::from_secs(60);
/// A credit can be corrected at the source.
const AGE: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(60 * 60);
/// Matching waits for this pass, so it stops early and goes on a minute later.
const BUDGET: Duration = Duration::from_secs(5);
const PATIENCE: Duration = Duration::from_secs(15);

/// One MusicBrainz artist that an album record credits.
struct Credit {
    name: String,
    mbid: Uuid,
    record: Option<Uuid>,
}

#[derive(Default)]
pub(super) struct Fill {
    next: Option<Instant>,
    /// The credits of each album record, read once.
    credits: HashMap<Uuid, (Instant, Vec<Credit>)>,
    tried: HashMap<Uuid, Instant>,
    /// Artists with an album whose tags name another ID. They go first.
    doubted: Option<(Instant, HashSet<Uuid>)>,
}

#[derive(sqlx::FromRow)]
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
        if credits.iter().any(|credit| credit.mbid == bound) {
            return None;
        }
        let mut named = false;
        for credit in credits.iter().filter(|credit| credit.name == name) {
            others.insert(credit.mbid, credit.record?);
            named = true;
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

async fn doubted(pool: &PgPool) -> sqlx::Result<HashSet<Uuid>> {
    let found: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT a.parent_id FROM library_files_details d
         JOIN entity_files x ON x.file_id=d.file_id
         JOIN entities t ON t.id=x.entity_id AND t.kind='track'
         JOIN entities a ON a.id=t.parent_id
         JOIN entities_details b ON b.entity_id=a.parent_id AND b.key='musicbrainz'
           AND b.ordinal>=$1
         WHERE d.key='probe_music_tag_musicbrainz_albumartistid' AND lower(d.value)<>lower(b.value)",
    )
    .bind(PROVIDER_ORDINAL)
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
        .filter_map(|link| {
            let target = link.target.filter(|t| t.scheme == "musicbrainz")?;
            Some(Credit {
                name: fold(&link.title),
                mbid: super::tag_mbid(&target.value)?,
                record: link.entity_id.filter(|id| !id.is_nil()),
            })
        })
        .collect())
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
    state.next = Some(now + PAUSE);
    let sql = format!(
        "SELECT e.id AS artist,e.title,b.value AS bound,
                CASE WHEN am.match_state='ready' THEN am.provider_entity_key END AS record,
                EXISTS (SELECT FROM entities_details t JOIN entities_details p
                        ON p.entity_id=t.entity_id AND p.key='musicbrainz' AND p.ordinal>=$1
                          AND lower(p.value)=lower(t.value)
                    WHERE t.entity_id=a.id AND t.ordinal=0
                      AND t.key IN ('musicbrainz','musicbrainz_release')) AS tagged
         FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='artist' AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         JOIN LATERAL (SELECT value FROM entities_details WHERE entity_id=e.id
             AND key='musicbrainz' AND ordinal>=$1 ORDER BY ordinal LIMIT 1) b ON true
         JOIN entities a ON a.parent_id=e.id AND a.kind='album' AND a.available
         JOIN entity_metadata am ON am.entity_id=a.id
           AND (am.match_state IN ('queued','pending')
             OR am.match_state='ready' AND am.provider_entity_key IS NOT NULL)
         WHERE l.kind='music'
         ORDER BY e.id,a.id"
    );
    let albums: Vec<Album> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(PROVIDER_ORDINAL)
        .fetch_all(pool)
        .await?;
    if state
        .doubted
        .as_ref()
        .is_none_or(|(until, _)| *until <= now)
    {
        state.doubted = Some((now + AGE, doubted(pool).await?));
    }
    let mut artists: Vec<_> = albums.chunk_by(|a, b| a.artist == b.artist).collect();
    if let Some((_, doubted)) = &state.doubted {
        artists.sort_by_key(|albums| !doubted.contains(&albums[0].artist));
    }
    'artists: for albums in artists {
        let artist = &albums[0];
        let Some(bound) = super::tag_mbid(&artist.bound) else {
            continue;
        };
        if albums.iter().any(|album| album.record.is_none())
            || state.tried.get(&artist.artist).is_some_and(|at| *at > now)
        {
            continue;
        }
        for record in albums.iter().filter_map(|album| album.record) {
            if state
                .credits
                .get(&record)
                .is_none_or(|(until, _)| *until <= now)
            {
                if now.elapsed() > BUDGET {
                    return Ok(());
                }
                match tokio::time::timeout(PATIENCE, read(client, record)).await {
                    Ok(Ok(credits)) => {
                        state.credits.insert(record, (now + AGE, credits));
                    }
                    // The service can be restarting or busy.
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "could not check album artist credits");
                        return Ok(());
                    }
                    Err(_) => {
                        tracing::warn!("timed out checking album artist credits");
                        return Ok(());
                    }
                }
            }
            // Most artists are settled by their first album.
            if state.credits[&record].1.iter().any(|c| c.mbid == bound) {
                continue 'artists;
            }
        }
        let credits = albums.iter().filter_map(|album| {
            let (_, credits) = state.credits.get(&album.record?)?;
            Some((credits.as_slice(), album.tagged))
        });
        let Some(Move { mbid, record }) = instead(&fold(&artist.title), bound, credits) else {
            continue;
        };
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
                tracing::info!(artist=%artist.title, from=%bound, to=%mbid,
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
