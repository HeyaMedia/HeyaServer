//! Split a combined artist name that matches no artist, such as "A & B", into
//! its artists. A wrong split is worse than none, so a name stays whole unless
//! the file tags or the matched credit separate it with MusicBrainz IDs, or
//! every part is a known artist. A known combined name always stays whole.

use super::{checks, work::ACTIVE_LIBRARIES, wrong_artists};
use crate::library::{
    Credited, alike, arrange, artist_key, credited_songs, is_joint, pieces, split_credit_again,
};
use anyhow::Result;
use futures_util::{StreamExt, stream};
use heya_metadata_client::{
    Client, Error, Uuid,
    api::{LinkQuery, Search},
};
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

const PAUSE: Duration = Duration::from_secs(60);
/// The rest after a run that left nothing. Each run reads every match, so an idle
/// server does not do it each minute.
const IDLE: Duration = Duration::from_secs(300);
/// Between two runs while names are left.
const REST: Duration = Duration::from_secs(40);
/// Matching and tags can add evidence later.
const AGE: Duration = Duration::from_secs(60 * 60);
/// The songs of a name are still being matched.
const SOON: Duration = Duration::from_secs(10 * 60);
/// What one run may spend, so that the service has room for matching.
const BUDGET: Duration = Duration::from_secs(30);
/// A credit with many parts needs many searches.
const PATIENCE: Duration = Duration::from_secs(15);
/// Matched credits read for one name.
const CREDITS: i64 = 8;
const RESULTS: i64 = 20;
/// Names checked side by side.
const AT_ONCE: usize = 8;
/// Names of one run at most.
const RUN: i64 = 150;
/// Credits with unproven names that one run looks at again.
const AGAIN: i64 = 25;
/// Names searched ahead for one run, and searches at the same time.
const AHEAD: usize = 400;
const SEARCHES: usize = 64;
/// The longest wait before a name that found nothing is checked again.
const LONGEST: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long the answer to one name search is used again.
const KNOWN: Duration = Duration::from_secs(12 * 60 * 60);

type Named = HashMap<String, (Instant, Vec<Option<Uuid>>)>;
static NAMED: LazyLock<Mutex<Named>> = LazyLock::new(Default::default);

#[derive(Default)]
pub(super) struct Fill {
    next: Option<Instant>,
}

const JOB: &str = "joint_artists:2";
/// The evidence of a credit whose other names can still be unproven.
const LED: &str = "album artist";

#[derive(sqlx::FromRow)]
struct Candidate {
    id: Uuid,
    library_id: Uuid,
    title: String,
    /// Its songs and albums have had their lookup.
    settled: bool,
    /// The search found artists to choose from. Only the tags or a matched
    /// credit split such a name.
    review: bool,
    /// Seconds waited for this check, 0 for the first one.
    waited: i64,
}

fn fold(name: &str) -> String {
    name.trim().to_lowercase()
}

/// The artists that the service knows under exactly this name.
async fn named(client: &Client, name: &str) -> Result<Vec<Option<Uuid>>> {
    let key = fold(name);
    let known = || NAMED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, found)) = known().get(&key)
        && at.elapsed() < KNOWN
    {
        return Ok(found.clone());
    }
    let hits = client
        .search(&Search {
            q: name.to_owned(),
            kind: Some("artist".into()),
            limit: Some(RESULTS),
            exact: Some(true),
            ..Default::default()
        })
        .await?;
    let found: Vec<_> = hits
        .into_iter()
        .filter(|hit| fold(&hit.title) == key)
        .map(|hit| hit.musicbrainz)
        .collect();
    let mut known = known();
    known.retain(|_, (at, _)| at.elapsed() < KNOWN);
    known.insert(key, (Instant::now(), found.clone()));
    Ok(found)
}

/// Search the names that these credits can hold together, so that the checks
/// find the answers instead of asking for one after another.
async fn search_ahead(client: &Client, credits: impl Iterator<Item = &str>) {
    let mut names = BTreeSet::new();
    for credit in credits {
        if names.len() >= AHEAD {
            break;
        }
        names.insert(credit.trim().to_owned());
        let parts = pieces(credit.trim());
        // Neighbours can be one act, such as "Simon & Garfunkel".
        for from in 0..parts.len() {
            let mut name = String::new();
            for part in parts.iter().skip(from).take(3) {
                name.push_str(&part.name);
                names.insert(name.clone());
                name.push_str(&part.join);
            }
        }
    }
    stream::iter(names)
        .map(|name| async move { named(client, &name).await.is_ok() })
        .buffer_unordered(SEARCHES)
        .count()
        .await;
}

/// One artist of a matched library has this name. The ID is its MusicBrainz ID.
async fn in_library(pool: &PgPool, library: Uuid, name: &str) -> Result<Option<Option<Uuid>>> {
    let found: Vec<(Uuid, Option<String>, bool)> = sqlx::query_as(
        "SELECT DISTINCT m.provider_entity_key,
                (SELECT lower(d.value) FROM entity_fields d
                 WHERE d.field_type='detail' AND d.entity_id=e.id AND d.key='musicbrainz' ORDER BY d.ordinal DESC LIMIT 1),
                e.entity_key=$3
         FROM entities e JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
         WHERE e.library_id=$1 AND e.kind='artist' AND lower(btrim(e.title))=$2",
    )
    .bind(library)
    .bind(fold(name))
    .bind(artist_key(name))
    .fetch_all(pool)
    .await?;
    // Of artists that share a name, the one that keeps it is meant.
    let main = found.iter().find(|row| row.2);
    Ok(match found.as_slice() {
        [only] => Some(only),
        _ => main,
    }
    .map(|(_, mbid, _)| mbid.as_deref().and_then(super::tag_mbid)))
}

/// Separate MusicBrainz artist IDs in the tags of the files. None while the
/// record of an ID is still being read.
async fn tagged(
    pool: &PgPool,
    client: &Client,
    tracks: &[Uuid],
    credit: &str,
) -> Result<Option<Option<Vec<Credited>>>> {
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT d.file_id,substr(d.key,17),btrim(d.value) FROM entity_files x
         JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
         JOIN file_details d ON d.file_id=f.id
         WHERE x.entity_id=ANY($1) AND d.key=ANY($2) ORDER BY d.file_id,d.key,d.ordinal",
    )
    .bind(tracks)
    .bind(
        [
            "artist",
            "artists",
            "musicbrainz_artistid",
            "albumartist",
            "albumartists",
            "musicbrainz_albumartistid",
        ]
        .map(|tag| format!("probe_music_tag_{tag}")),
    )
    .fetch_all(pool)
    .await?;
    let mut files: BTreeMap<Uuid, HashMap<String, Vec<String>>> = BTreeMap::new();
    for (file, tag, value) in rows {
        files
            .entry(file)
            .or_default()
            .entry(tag)
            .or_default()
            .push(value);
    }
    let mut result: Option<Vec<Credited>> = None;
    let mut records = HashMap::new();
    for tags in files.values() {
        let list = |tag: &str| tags.get(tag).map_or(&[][..], Vec::as_slice);
        for (name, names, ids) in [
            ("artist", "artists", "musicbrainz_artistid"),
            ("albumartist", "albumartists", "musicbrainz_albumartistid"),
        ] {
            if !list(name).iter().any(|v| fold(v) == fold(credit)) {
                continue;
            }
            let ids: Vec<Uuid> = list(ids)
                .iter()
                .filter_map(|id| super::tag_mbid(id))
                .collect();
            let distinct: BTreeSet<_> = ids.iter().collect();
            let names = if list(names).len() == ids.len() {
                list(names)
            } else {
                list("artists")
            };
            if ids.len() < 2 || distinct.len() != ids.len() || names.len() != ids.len() {
                continue;
            }
            // The two tags can list the artists in different orders, so an ID
            // goes to the name that its record spells. An ID that spells none
            // of the names says nothing.
            for &id in &ids {
                if let Entry::Vacant(place) = records.entry(id) {
                    let Some(found) = wrong_artists::profile(client, id).await else {
                        return Ok(None);
                    };
                    place.insert(found);
                }
            }
            let mut pairs: Vec<(String, Option<Uuid>)> = names
                .iter()
                .map(|name| {
                    let mut own = ids.iter().filter(|id| records[*id].spells(name));
                    let id = own.next().copied().filter(|_| own.next().is_none());
                    (name.clone(), id)
                })
                .collect();
            let taken: Vec<_> = pairs.iter().filter_map(|pair| pair.1).collect();
            for pair in &mut pairs {
                pair.1 = pair
                    .1
                    .filter(|id| taken.iter().filter(|other| *other == id).count() == 1);
            }
            if pairs.iter().all(|pair| pair.1.is_none()) {
                continue;
            }
            let Some(found) = arrange(credit, &pairs) else {
                continue;
            };
            let Some(saved) = &mut result else {
                result = Some(found);
                continue;
            };
            // Files can complete each other, but not disagree.
            if saved.len() != found.len() {
                return Ok(Some(None));
            }
            for (part, other) in saved.iter_mut().zip(found) {
                if part.mbid.zip(other.mbid).is_some_and(|(a, b)| a != b) {
                    return Ok(Some(None));
                }
                part.mbid = part.mbid.or(other.mbid);
            }
        }
    }
    Ok(Some(result))
}

/// The artist credit of a matched recording or release.
async fn credited(
    pool: &PgPool,
    client: &Client,
    entities: &[Uuid],
    credit: &str,
) -> Result<Option<Vec<Credited>>> {
    let records: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT provider_entity_key FROM entity_metadata
         WHERE entity_id=ANY($1) AND match_state='ready' ORDER BY 1 LIMIT $2",
    )
    .bind(entities)
    .bind(CREDITS)
    .fetch_all(pool)
    .await?;
    let printed = alike(credit);
    for record in records {
        let page = client
            .links(
                record,
                &LinkQuery {
                    relation: Some("artist_credit".into()),
                    ..Default::default()
                },
            )
            .await?;
        // One entry for each artist, however many sources list it.
        let mut names: BTreeMap<String, (String, BTreeSet<Uuid>)> = BTreeMap::new();
        for link in &page.links {
            let entry = names
                .entry(fold(&link.title))
                .or_insert_with(|| (link.title.clone(), BTreeSet::new()));
            entry.1.extend(
                link.target
                    .as_ref()
                    .filter(|t| t.scheme == "musicbrainz")
                    .and_then(|t| super::tag_mbid(&t.value)),
            );
        }
        // Only the names that the printed credit spells out.
        let pairs: Vec<_> = names
            .into_iter()
            .filter(|(name, _)| printed.contains(&alike(name)))
            .map(|(_, (name, ids))| {
                let id = ids.first().copied().filter(|_| ids.len() == 1);
                (name, id)
            })
            .collect();
        if let Some(found) = arrange(credit, &pairs) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Every part is an artist of this library or one certain artist of the service.
async fn known(
    pool: &PgPool,
    client: &Client,
    library: Uuid,
    credit: &str,
) -> Result<Option<Vec<Credited>>> {
    let mut parts = pieces(credit);
    if parts.len() < 2 {
        return Ok(None);
    }
    // Neighbouring parts can be one act, as in "Camo & Krooked, Ayah Marar".
    // Keep the whole name then: the text alone does not say where to cut.
    for from in 0..parts.len() {
        for to in from + 2..=parts.len() {
            if to - from == parts.len() {
                continue;
            }
            let mut run = String::new();
            for (at, part) in parts[from..to].iter().enumerate() {
                run.push_str(&part.name);
                if at + 1 < to - from {
                    run.push_str(&part.join);
                }
            }
            if in_library(pool, library, &run).await?.is_some()
                || !named(client, &run).await?.is_empty()
            {
                return Ok(None);
            }
        }
    }
    let mut local = false;
    for part in &mut parts {
        if let Some(mbid) = in_library(pool, library, &part.name).await? {
            part.mbid = mbid;
            local = true;
            continue;
        }
        match named(client, &part.name).await?.as_slice() {
            [Some(mbid)] => part.mbid = Some(*mbid),
            _ => return Ok(None),
        }
    }
    // Two names that only the service knows can also be one unlisted act.
    Ok(local.then_some(parts))
}

/// The ID of a name that is one certain artist, here or at the service.
async fn artist(
    pool: &PgPool,
    client: &Client,
    library: Uuid,
    name: &str,
) -> Result<Option<Option<Uuid>>> {
    if let Some(mbid) = in_library(pool, library, name).await? {
        return Ok(Some(mbid));
    }
    Ok(match named(client, name).await?.as_slice() {
        [Some(mbid)] => Some(Some(*mbid)),
        _ => None,
    })
}

/// "feat." always names a guest, so the main artist needs no other evidence.
/// A guest is linked only when known. The others stay in the join phrase of
/// the artist before them, so the parts still spell the printed credit.
async fn featured(
    pool: &PgPool,
    client: &Client,
    library: Uuid,
    credit: &str,
) -> Result<Option<Vec<Credited>>> {
    let featuring = |join: &str| {
        matches!(
            fold(join).as_str(),
            "feat" | "feat." | "ft" | "ft." | "featuring"
        )
    };
    let text = |parts: &[Credited]| {
        let mut name = String::new();
        for (at, part) in parts.iter().enumerate() {
            name.push_str(&part.name);
            if at + 1 < parts.len() {
                name.push_str(&part.join);
            }
        }
        name
    };
    let parts = pieces(credit);
    let Some(cut) = parts.iter().position(|part| featuring(&part.join)) else {
        return Ok(None);
    };
    let (main, guests) = parts.split_at(cut + 1);
    // The main artists follow the usual rules and stay together when unsure.
    let split = match known(pool, client, library, &text(main)).await? {
        Some(split) => split,
        None => {
            let name = text(main);
            let mbid = artist(pool, client, library, &name).await?.flatten();
            vec![Credited {
                name,
                join: String::new(),
                mbid,
            }]
        }
    };
    let mut result = split;
    if let Some(last) = result.last_mut() {
        last.join.clone_from(&main[cut].join);
    }
    // A comma or another "feat." separates guests. A group that is one known
    // act stays whole. Otherwise it splits only when every part is known.
    let whole = artist(pool, client, library, &text(guests)).await?;
    let groups: Vec<&[Credited]> = if whole.is_some() {
        vec![guests]
    } else {
        guests
            .split_inclusive(|part| part.join == ", " || featuring(&part.join))
            .collect()
    };
    for group in groups {
        let join = group
            .last()
            .map_or("", |part| part.join.as_str())
            .to_owned();
        let name = text(group);
        let mut linked = Vec::new();
        if let Some(mbid) = artist(pool, client, library, &name).await? {
            linked.push(Credited {
                name: name.clone(),
                join: join.clone(),
                mbid,
            });
        } else if group.len() > 1 {
            for part in group {
                let Some(mbid) = artist(pool, client, library, &part.name).await? else {
                    linked.clear();
                    break;
                };
                linked.push(Credited {
                    mbid,
                    ..part.clone()
                });
            }
        }
        if linked.is_empty() {
            if let Some(last) = result.last_mut() {
                last.join.push_str(&name);
                last.join.push_str(&join);
            }
        } else {
            result.extend(linked);
        }
    }
    Ok(Some(result))
}

/// Whether `guest` is the one artist of this name that MusicBrainz credits
/// together with `artist`.
async fn shares_credit(client: &Client, artist: Uuid, name: &str, guest: Uuid) -> Result<bool> {
    match client.guests(artist, name).await {
        Ok(found) => Ok(found.guests == [guest]),
        // The service does not know the artist, or is older than the question.
        Err(Error::Service { status: 404, .. }) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The credit is a list that begins with the artist of every album it is on.
/// A comma can stand before writers too, and a name alone can mean a namesake.
/// So a guest is linked only as a matched artist of this library whose name one
/// single artist has, or who alone of that name shares a credit with the first
/// artist elsewhere. The others stay in the join phrase.
async fn led(
    pool: &PgPool,
    client: &Client,
    library: Uuid,
    tracks: &[Uuid],
    credit: &str,
) -> Result<Option<Vec<Credited>>> {
    let owners: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT p.title FROM entities t JOIN entity_specs a ON a.kind='album' AND a.id=t.parent_id
         JOIN entities p ON p.id=a.primary_artist_id WHERE t.id=ANY($1)",
    )
    .bind(tracks)
    .fetch_all(pool)
    .await?;
    let Some((name, rest)) = after_owner(credit, &owners) else {
        return Ok(None);
    };
    let first = in_library(pool, library, name).await?.flatten();
    let mut result = vec![Credited {
        name: name.to_owned(),
        join: ", ".to_owned(),
        mbid: first,
    }];
    for part in rest.split_inclusive(", ") {
        let name = part.strip_suffix(", ").unwrap_or(part);
        let join = &part[name.len()..];
        let repeated = result.iter().any(|saved| fold(&saved.name) == fold(name));
        let mut guest = None;
        if !repeated && let Some(Some(here)) = in_library(pool, library, name).await? {
            let proven = match (named(client, name).await?.as_slice(), first) {
                ([Some(only)], _) => *only == here,
                (_, Some(first)) => shares_credit(client, first, name, here).await?,
                _ => false,
            };
            guest = proven.then_some(here);
        }
        if let Some(here) = guest {
            result.push(Credited {
                name: name.to_owned(),
                join: join.to_owned(),
                mbid: Some(here),
            });
        } else if let Some(last) = result.last_mut() {
            last.join.push_str(part);
        }
    }
    Ok(Some(result))
}

/// The names of a list that got no link.
fn unproven(parts: &[Credited]) -> BTreeSet<String> {
    parts
        .iter()
        .flat_map(|part| part.join.split(", "))
        .map(fold)
        .filter(|name| !name.is_empty())
        .collect()
}

/// Keep the names of this credit that wait for proof, and only those.
async fn remember(pool: &PgPool, library: Uuid, credit: &str, parts: &[Credited]) -> Result<()> {
    let credit = fold(credit);
    let names: Vec<String> = unproven(parts)
        .into_iter()
        .filter(|name| name.len() + credit.len() <= 2_000)
        .collect();
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM credit_guests WHERE library_id=$1 AND credit=$2")
        .bind(library)
        .bind(&credit)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO credit_guests(library_id,credit,name,seen)
         SELECT $1,$2,name,EXISTS (SELECT FROM entities e
             JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
             WHERE e.library_id=$1 AND e.kind='artist' AND lower(btrim(e.title))=name)
         FROM unnest($3::text[]) AS name",
    )
    .bind(library)
    .bind(&credit)
    .bind(names)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Look again at credits with unproven names: an artist of such a name was
/// matched since, or the last look is long ago.
async fn look_again(pool: &PgPool, client: &Client) -> Result<()> {
    let due: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT library_id,credit FROM (
             SELECT g.library_id,g.credit FROM credit_guests g
             WHERE NOT g.seen AND EXISTS (SELECT FROM entities e
                 JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
                 WHERE e.library_id=g.library_id AND e.kind='artist'
                   AND lower(btrim(e.title))=g.name)
             UNION
             SELECT g.library_id,g.credit FROM credit_guests g
             WHERE g.checked_at<now()-interval '90 days') d
         LIMIT $1",
    )
    .bind(AGAIN)
    .fetch_all(pool)
    .await?;
    for (library, credit) in due {
        let songs = credited_songs(&mut *pool.acquire().await?, library, &credit).await?;
        // The spelling of the songs, not the folded one.
        let printed: Option<String> = sqlx::query_scalar(
            "SELECT string_agg(name||coalesce(join_phrase,''),'' ORDER BY ordinal)
             FROM music_contributors
             WHERE entity_id=$1 AND source='local' AND label='joint_artist'",
        )
        .bind(songs.first())
        .fetch_one(pool)
        .await?;
        let Some(printed) = printed else {
            // No song shows the credit any more.
            remember(pool, library, &credit, &[]).await?;
            continue;
        };
        let parts = match credited(pool, client, &songs, printed.trim()).await? {
            Some(parts) => Some(parts),
            None => led(pool, client, library, &songs, printed.trim()).await?,
        };
        // Without a decision the split stays and the names wait on.
        let Some(parts) = parts else {
            sqlx::query(
                "UPDATE credit_guests SET checked_at=now(),seen=true
                 WHERE library_id=$1 AND credit=$2",
            )
            .bind(library)
            .bind(&credit)
            .execute(pool)
            .await?;
            continue;
        };
        let linked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM music_contributors
             WHERE entity_id=$1 AND source='local' AND label='joint_artist'",
        )
        .bind(songs.first())
        .fetch_one(pool)
        .await?;
        if parts.len() as i64 > linked {
            tracing::info!(target: "heya::metadata::joint_artists", credit = %printed, "linking more artists of a credit");
            split_credit_again(pool, library, &songs, &parts).await?;
        }
        remember(pool, library, &credit, &parts).await?;
    }
    Ok(())
}

/// The one album artist that begins this list, and what follows it.
fn after_owner<'a>(credit: &'a str, owners: &[String]) -> Option<(&'a str, &'a str)> {
    let [owner] = owners else {
        return None;
    };
    credit
        .match_indices(", ")
        .map(|(at, comma)| (&credit[..at], &credit[at + comma.len()..]))
        .find(|(name, _)| alike(name) == alike(owner))
}

async fn decide(
    pool: &PgPool,
    client: &Client,
    artist: &Candidate,
    // Set when the record of a tagged ID is still being read.
    waiting: &mut bool,
) -> Result<Option<(Vec<Credited>, &'static str)>> {
    let credit = artist.title.trim();
    let matched: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.kind='artist' AND lower(btrim(e.title))=$1 AND m.match_state='ready')",
    )
    .bind(fold(credit))
    .fetch_one(pool)
    .await?;
    if !is_joint(credit) || matched {
        return Ok(None);
    }
    // A store can file two artists under their joint name, so an entry without
    // a MusicBrainz ID does not outweigh tags or a credit that separate them.
    let whole = named(client, credit).await?;
    if whole.iter().any(Option::is_some) {
        return Ok(None);
    }
    let tracks: Vec<Uuid> = sqlx::query_scalar(
        "SELECT t.id FROM entity_specs a JOIN entities t ON a.kind='album' AND t.parent_id=a.id
         WHERE a.primary_artist_id=$1
         UNION SELECT entity_id FROM item_credits WHERE credit_type='artist' AND artist_id=$1",
    )
    .bind(artist.id)
    .fetch_all(pool)
    .await?;
    let entities: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entity_specs WHERE kind='album' AND primary_artist_id=$1 UNION SELECT unnest($2::uuid[])",
    )
    .bind(artist.id)
    .bind(&tracks)
    .fetch_all(pool)
    .await?;
    let Some(by_tags) = tagged(pool, client, &tracks, credit).await? else {
        *waiting = true;
        return Ok(None);
    };
    let (parts, evidence) = if let Some(parts) = by_tags {
        (parts, "tags")
    } else if let Some(parts) = credited(pool, client, &entities, credit).await? {
        (parts, "credit")
    } else if artist.review || !whole.is_empty() {
        return Ok(None);
    } else if !artist.settled {
        // Only a guest needs no matched song.
        match featured(pool, client, artist.library_id, credit).await? {
            Some(parts) => (parts, "featured"),
            None => return Ok(None),
        }
    } else if let Some(parts) = featured(pool, client, artist.library_id, credit).await? {
        (parts, "featured")
    } else if let Some(parts) = known(pool, client, artist.library_id, credit).await? {
        (parts, "known artists")
    } else if let Some(parts) = led(pool, client, artist.library_id, &tracks, credit).await? {
        (parts, LED)
    } else {
        return Ok(None);
    };
    // A library artist of the same name with another ID is another artist.
    for part in &parts {
        if let (Some(Some(saved)), Some(found)) = (
            in_library(pool, artist.library_id, &part.name).await?,
            part.mbid,
        ) && saved != found
        {
            return Ok(None);
        }
    }
    Ok(Some((parts, evidence)))
}

/// Check beside the metadata consumer, so that matching does not wait for it.
pub(super) async fn run(pool: &PgPool, client: &Client) {
    let mut state = Fill::default();
    loop {
        if let Err(error) = pass(pool, client, &mut state).await {
            tracing::warn!(target: "heya::metadata::joint_artists", %error, "could not check combined artists");
        }
        let next = state.next.unwrap_or_else(|| Instant::now() + PAUSE);
        tokio::time::sleep_until(next.max(Instant::now() + REST).into()).await;
    }
}

/// Look at unmatched combined names, the newest first. The tags, a matched
/// credit or a guest can settle one at once. Any other name waits until its
/// songs and albums had their lookup.
pub(super) async fn pass(pool: &PgPool, client: &Client, state: &mut Fill) -> Result<()> {
    let now = Instant::now();
    if state.next.is_some_and(|next| next > now) {
        return Ok(());
    }
    // Only one server process checks a database at a time.
    let lock = PgAdvisoryLock::new("heya:metadata:joint-artists");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        state.next = Some(now + PAUSE);
        return Ok(());
    };
    let sql = format!(
        "SELECT e.id,e.library_id,e.title,NOT EXISTS (
               SELECT FROM (
                   SELECT a.id FROM entity_specs a WHERE a.kind='album' AND a.primary_artist_id=e.id
                   UNION ALL SELECT t.id FROM entity_specs a JOIN entities t ON a.kind='album' AND t.parent_id=a.id
                       WHERE a.primary_artist_id=e.id
                   UNION ALL SELECT c.entity_id FROM item_credits c WHERE c.credit_type='artist' AND c.artist_id=e.id
               ) own JOIN entity_metadata o ON o.entity_id=own.id
               WHERE o.match_state IN ('queued','pending')) AS settled,
               m.match_state='needs_review' AS review,
               coalesce(c.waited,0) AS waited
         FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='artist' AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id
           AND m.match_state IN ('no_match','needs_review') AND m.provider_entity_key IS NULL
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         LEFT JOIN steps c ON c.family='check' AND c.entity_id=e.id AND c.step='{JOB}'
         WHERE l.kind='music'
           AND (c.due_at IS NULL OR c.due_at<=now())
           AND e.title ~* '( & | / |, | feat\\.? | ft\\.? | featuring | x | vs\\.? | and | with | presents | pres\\.? )'
           -- A part of a recorded split is not split again.
           AND NOT EXISTS (SELECT FROM music_contributors k WHERE k.artist_id=e.id
               AND k.source='local' AND k.label IN ('joint_artist','joint_album_artist'))
         ORDER BY c.due_at IS NOT NULL,m.match_state<>'needs_review',e.id DESC LIMIT {RUN}"
    );
    let due: Vec<Candidate> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    let full = due.len() as i64 == RUN;
    let ahead = search_ahead(client, due.iter().map(|c| c.title.as_str()));
    // What is not found by then is asked for one by one.
    let _ = tokio::time::timeout(PATIENCE, ahead).await;
    let mut decisions = stream::iter(due)
        .take_while(|_| std::future::ready(now.elapsed() <= BUDGET))
        .map(|artist| async move {
            let mut waiting = false;
            let decided =
                tokio::time::timeout(PATIENCE, decide(pool, client, &artist, &mut waiting)).await;
            (artist, waiting, decided)
        })
        .buffer_unordered(AT_ONCE);
    while let Some((artist, waiting, decided)) = decisions.next().await {
        // Each time that a name finds nothing, wait twice as long.
        let longer =
            |first: Duration| Duration::from_secs(artist.waited as u64 * 2).clamp(first, LONGEST);
        let again = match decided {
            Ok(Ok(Some((parts, evidence)))) => {
                let names: Vec<_> = parts.iter().map(|p| p.name.as_str()).collect();
                tracing::info!(target: "heya::metadata::joint_artists", artist=%artist.title, ?names, evidence, "splitting a combined artist");
                if let Err(error) =
                    crate::library::split_joint_artist(pool, artist.library_id, artist.id, &parts)
                        .await
                {
                    tracing::warn!(target: "heya::metadata::joint_artists", artist=%artist.title, %error, "could not split the artist");
                } else if evidence == LED {
                    remember(pool, artist.library_id, &artist.title, &parts).await?;
                }
                AGE
            }
            Ok(Ok(None)) if artist.settled && !waiting => longer(AGE),
            // Its songs are still being matched, or the service was too slow.
            Ok(Ok(None)) | Err(_) => longer(SOON),
            // The service can be restarting or busy.
            Ok(Err(error)) => {
                tracing::warn!(target: "heya::metadata::joint_artists", artist=%artist.title, %error, "could not check the artist name");
                break;
            }
        };
        checks::save(pool, JOB, &[(artist.id, String::new())], again).await?;
    }
    drop(decisions);
    look_again(pool, client).await?;
    // Names are left when the time ran out, so the next run follows soon.
    let pause = if full || now.elapsed() > BUDGET {
        REST
    } else {
        IDLE
    };
    state.next = Some(Instant::now() + pause);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_cut_behind_the_album_artist() {
        let cut = |credit, owners: &[&str]| {
            let owners: Vec<_> = owners.iter().map(|name| (*name).to_owned()).collect();
            after_owner(credit, &owners)
        };
        assert_eq!(
            cut("North, A. Writer", &["North"]),
            Some(("North", "A. Writer"))
        );
        assert_eq!(cut("A & B, C, D", &["A and B"]), Some(("A & B", "C, D")));
        assert_eq!(
            cut("Earth, Wind, X", &["Earth, Wind"]),
            Some(("Earth, Wind", "X"))
        );
        assert_eq!(cut("North & South", &["North"]), None);
        assert_eq!(cut("North, South", &["North", "South"]), None);
        assert_eq!(cut("North, South", &["South"]), None);
    }
}
