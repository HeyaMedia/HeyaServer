//! Recover exact music store links that are present only on the audio files.
use heya_metadata_client::{
    Client, Read,
    api::{Claims, Detail, Discovery, Hit, Link, LinkQuery, Record, Search},
};
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

// Seed only missing rows. The scanner passes the IDs from a single batch.
// A backfill may instead specify a library and the remaining work budget.
pub(crate) async fn queue(
    conn: &mut PgConnection,
    tracks: Option<&[Uuid]>,
    library: Option<&str>,
    limit: i64,
) -> sqlx::Result<u64> {
    if limit <= 0 || tracks.is_some_and(<[Uuid]>::is_empty) {
        return Ok(0);
    }
    let rows = sqlx::query(
        "WITH missing AS MATERIALIZED (
            SELECT DISTINCT candidate.id FROM entities a
            JOIN libraries l ON l.id=a.library_id AND l.removed_at IS NULL AND l.kind='music'
            JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='metadata_lookups' AND c.value='true'
            JOIN entities t ON t.parent_id=a.id AND t.library_id=l.id AND t.available AND t.kind='track'
            JOIN entity_files ef ON ef.entity_id=t.id
            JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
                AND NOT f.rescan_needed AND NOT f.inspection_pending AND f.last_error IS NULL
            JOIN library_files_details d ON d.file_id=f.id
                AND d.key IN ('probe_music_tag_itunes_album_id','probe_music_tag_itunes_track_id',
                              'probe_music_tag_deezer_track_id') AND d.value ~ '^[1-9][0-9]{0,17}$'
            CROSS JOIN LATERAL (SELECT CASE WHEN d.key='probe_music_tag_itunes_album_id'
                THEN a.id ELSE t.id END AS id) candidate
            WHERE a.available AND a.kind='album' AND ($1::uuid[] IS NULL OR t.id=ANY($1))
              AND ($2::text IS NULL OR l.name=$2)
              AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id=candidate.id)
            ORDER BY candidate.id LIMIT $3
         ) INSERT INTO entity_metadata(entity_id,language,next_retry_at)
           SELECT id,'en-US',now() FROM missing ORDER BY id ON CONFLICT DO NOTHING",
    )
    .bind(tracks)
    .bind(library)
    .bind(limit)
    .execute(conn)
    .await?;
    Ok(rows.rows_affected())
}

/// Resolve the same evidence on submission and on receipt. Conflicting tags
/// from different encodes, or a compilation's guest credit, cannot win by order.
pub(super) async fn claims(conn: &mut PgConnection, id: Uuid, kind: &str) -> sqlx::Result<Claims> {
    // A number that a tool wrote into the MusicBrainz fields is no claim. It
    // goes with the lookup as a clue, and the record must prove itself.
    let (keys, owner) = match kind {
        "track" => (
            vec![
                "probe_music_tag_deezer_track_id",
                "probe_music_tag_itunes_track_id",
            ],
            0,
        ),
        "album" => (vec!["probe_music_tag_itunes_album_id"], 1),
        "artist" => (
            vec![
                "probe_music_tag_deezer_artist_id",
                "probe_music_tag_itunes_artist_id",
            ],
            2,
        ),
        _ => return Ok(Claims::new()),
    };
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT d.key,min(d.value),max(d.value) FROM entities t
         JOIN entities a ON a.id=t.parent_id AND a.kind='album' AND a.available
         JOIN entities artist ON artist.id=a.parent_id AND artist.available
         JOIN entity_files ef ON ef.entity_id=t.id
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
             AND NOT f.rescan_needed AND NOT f.inspection_pending AND f.last_error IS NULL
         JOIN library_files_details d ON d.file_id=f.id AND d.key=ANY($3)
         WHERE t.kind='track' AND t.available AND t.library_id=a.library_id AND artist.library_id=a.library_id
           AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id=$1 AND m.provider_entity_key IS NOT NULL)
           AND (($2=0 AND t.id=$1) OR ($2=1 AND a.id=$1) OR ($2=2 AND artist.id=$1))
           AND ($2<>2 OR EXISTS (SELECT FROM library_files_details credit
                WHERE credit.file_id=f.id AND credit.key='probe_music_tag_artist'
                  AND lower(btrim(credit.value))=lower(btrim(artist.title))))
         GROUP BY d.key ORDER BY d.key",
    )
    .bind(id)
    .bind(owner)
    .bind(keys)
    .fetch_all(conn)
    .await?;
    Ok(agreed(rows))
}

/// The same for many songs, with one statement.
pub(super) async fn song_claims(
    pool: &PgPool,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, Claims>> {
    let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT t.id,d.key,min(d.value),max(d.value) FROM entities t
         JOIN entities a ON a.id=t.parent_id AND a.kind='album' AND a.available
         JOIN entities artist ON artist.id=a.parent_id AND artist.available
         JOIN entity_files ef ON ef.entity_id=t.id
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
             AND NOT f.rescan_needed AND NOT f.inspection_pending AND f.last_error IS NULL
         JOIN library_files_details d ON d.file_id=f.id AND d.key IN
             ('probe_music_tag_deezer_track_id','probe_music_tag_itunes_track_id')
         WHERE t.id=ANY($1) AND t.kind='track' AND t.available
           AND t.library_id=a.library_id AND artist.library_id=a.library_id
           AND NOT EXISTS (SELECT FROM entity_metadata m
               WHERE m.entity_id=t.id AND m.provider_entity_key IS NOT NULL)
         GROUP BY t.id,d.key ORDER BY t.id,d.key",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut songs: HashMap<Uuid, Vec<(String, String, String)>> = HashMap::new();
    for (id, key, lo, hi) in rows {
        songs.entry(id).or_default().push((key, lo, hi));
    }
    Ok(songs
        .into_iter()
        .map(|(id, rows)| (id, agreed(rows)))
        .collect())
}

/// The one store ID that the files agree on.
fn agreed(rows: Vec<(String, String, String)>) -> Claims {
    if rows.iter().any(|(_, lo, hi)| lo != hi) {
        return Claims::new();
    }
    // Ask one source for its own ID. File tags do not establish a crosswalk.
    let mut ids = Claims::new();
    for (key, value, _) in rows {
        if value.len() <= 18
            && value
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n.to_string() == value)
        {
            let scheme = if key.contains("deezer") {
                "deezer"
            } else {
                "apple"
            };
            ids.insert(scheme.to_owned(), value);
            break;
        }
    }
    ids
}

/// Why the record behind a store ID is not the file's own, as a review reason.
/// None when it may be bound.
pub(super) async fn refusal(
    client: &Client,
    pool: &sqlx::PgPool,
    id: Uuid,
    wanted: &Discovery,
    record: &Record,
) -> anyhow::Result<Option<&'static str>> {
    if !matches!(wanted.kind.as_str(), "artist" | "recording" | "release")
        || wanted.ids.len() != 1
        || !wanted.ids.contains_key("apple") && !wanted.ids.contains_key("deezer")
    {
        return Ok(None);
    }
    if !wanted.ids.iter().all(|(k, v)| record.ids.get(k) == Some(v)) {
        return Ok(Some("binding_conflict"));
    }
    let title_matches = wanted.query.as_deref().is_some_and(|title| {
        let local = fold(title);
        !local.is_empty()
            && std::iter::once(&record.title)
                .chain(record.original_title.iter())
                .chain(&record.aliases)
                .any(|candidate| {
                    let other = fold(candidate);
                    local == other
                        || (wanted.kind == "release"
                            && wanted.ids.contains_key("apple")
                            && [" - single", " - ep"]
                                .iter()
                                .any(|suffix| other.strip_suffix(suffix) == Some(local.as_str())))
                })
    });
    let named = (!title_matches).then_some("store_title_differs");
    let Detail::Recording(track) = &record.detail else {
        // A Deezer album ID can come from a padded tag, so the artist must
        // agree as well.
        if wanted.kind != "release" || !wanted.ids.contains_key("deezer") || !title_matches {
            return Ok(named);
        }
        let Some(artist) = wanted.hints.as_ref().and_then(|h| h.artist.as_deref()) else {
            return Ok(Some("store_artist_differs"));
        };
        let artist = fold(artist);
        let page = client
            .links(
                record.id,
                &LinkQuery {
                    relation: Some("artist_credit".into()),
                    ..Default::default()
                },
            )
            .await?;
        let credited = page.links.iter().any(|link| {
            let name = fold(&link.title);
            !name.is_empty() && artist.contains(&name)
        });
        return Ok((!credited).then_some("store_artist_differs"));
    };
    // Some downloaders write the video address in place of a code.
    let codes: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT upper(translate(d.value,'- ','')) FROM entity_files ef
         JOIN library_files f ON f.id=ef.file_id AND f.status='ok' AND f.class='primary'
         JOIN library_files_details d ON d.file_id=f.id AND d.key='probe_music_tag_isrc'
         WHERE ef.entity_id=$1 AND NOT f.rescan_needed AND NOT f.inspection_pending
           AND upper(translate(d.value,'- ','')) ~ '^[A-Z]{2}[A-Z0-9]{3}[0-9]{7}$'",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let same_code = (!codes.is_empty() && !track.isrcs.is_empty()).then(|| {
        matches!(codes.as_slice(), [code] if code.len() == 12
            && track.isrcs.iter().any(|s| s.replace(['-', ' '], "").eq_ignore_ascii_case(code)))
    });
    // The store ID, the recording code and the title together leave room for
    // added silence at the end. Without all three the length must be close.
    let slack = if title_matches && same_code == Some(true) {
        10_000
    } else {
        2_500
    };
    if !wanted
        .hints
        .as_ref()
        .and_then(|h| h.duration_ms)
        .zip(track.duration_ms)
        .is_some_and(|(local, remote)| {
            // With the store ID and the title, the length may differ by a tenth.
            let slack = if title_matches {
                slack.max(local.unsigned_abs() / 10)
            } else {
                slack
            };
            remote > 0 && local.abs_diff(remote) <= slack
        })
    {
        return Ok(Some("store_length_differs"));
    }
    // A translated recording title is safe with a verified store ID, the
    // same duration and a shared recording code. Reject conflicting codes.
    Ok(match same_code {
        Some(true) => None,
        Some(false) => Some("store_code_differs"),
        None => named,
    })
}

/// Whether an album must show its tracks before it binds. Its name was only
/// found by dropping the source tag of a rip, or the store ID in its files led
/// nowhere and the name is all that is left.
pub(super) async fn needs_tracks(
    pool: &sqlx::PgPool,
    job: &super::work::Job,
    record: &Record,
) -> sqlx::Result<Option<Proof>> {
    if !matches!(record.detail, Detail::Release(_) | Detail::ReleaseGroup(_)) {
        return Ok(None);
    }
    let Some((title, tagged)) = sqlx::query_as::<_, (String, bool)>(
        "SELECT e.title,EXISTS(SELECT FROM entities_details d WHERE d.entity_id=e.id
             AND d.key='musicbrainz_release' AND lower(d.value)=lower($2))
         FROM entities e WHERE e.id=$1 AND e.kind='album'",
    )
    .bind(job.id)
    .bind(record.ids.get("musicbrainz"))
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    // The files name this very edition.
    if tagged {
        return Ok(None);
    }
    let named = std::iter::once(&record.title)
        .chain(record.original_title.iter())
        .chain(&record.aliases)
        .any(|name| plain(name) == plain(&title));
    Ok(if named {
        (job.last_error.as_deref() == Some(super::evidence::STORE_ID_GONE)).then_some(Proof::Half)
    } else {
        (job.last_error.as_deref() == Some(super::evidence::STORE_ID_GONE)
            || !super::evidence::untagged(&title).is_empty())
        .then_some(Proof::All)
    })
}

/// How many of our songs a record must hold.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Proof {
    /// It has our title, but the ID in the tags is gone.
    Half,
    /// Its title is another one.
    All,
}

/// Whether the editions of the record hold all our songs by title and length.
/// An edition with more than twice as many songs does not count. None while an
/// edition is still being fetched.
pub(super) async fn album_fits(
    client: &Client,
    pool: &sqlx::PgPool,
    id: Uuid,
    record: &Record,
    proof: Proof,
) -> anyhow::Result<Option<bool>> {
    let ours: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT title,duration_ms::bigint FROM entities
         WHERE parent_id=$1 AND kind='track' AND available",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    if ours.is_empty() {
        return Ok(Some(false));
    }
    if proof == Proof::Half {
        let held = editions_hold(client, record, &ours, Compare::Names).await?;
        // A record without any songs says nothing against the album.
        if held.together * 2 >= ours.len() || !held.waiting && !held.songs {
            return Ok(Some(true));
        }
        return Ok((!held.waiting).then_some(false));
    }
    let held = editions_hold(client, record, &ours, Compare::Exact).await?;
    if held.together == ours.len() {
        return Ok(Some(true));
    }
    Ok((!held.waiting).then_some(false))
}

/// How many of our songs the editions of a record hold.
struct Held {
    /// All editions together.
    together: usize,
    /// The one edition that holds the most.
    in_one: usize,
    /// An edition is still being fetched.
    waiting: bool,
    /// The record lists songs at all.
    songs: bool,
}

/// How a song of ours is found on an edition.
#[derive(Clone, Copy, PartialEq)]
enum Compare {
    /// By its title and its length with some leeway.
    Exact,
    /// By its title and its length within seconds.
    Length,
    /// The same, on an edition of any size. Only for an album of a store that
    /// has our name: a loose song of a long album finds its place there.
    Loose,
    /// The same, or by title where the edition gives no length.
    OrTitle,
    /// Both. Only for an album that has our name and a song that does not.
    LooseOrTitle,
    /// By its title without a note. Only for an album that has our name.
    Names,
}

/// A title without the notes in brackets.
fn base(name: &str) -> String {
    let bare = plain(name.split(['(', '[']).next().unwrap_or_default());
    if bare.is_empty() { plain(name) } else { bare }
}

/// A title to compare without "(feat. …)" and "(Original Mix)".
pub(super) fn unguested(title: &str) -> String {
    let bare = super::evidence::bare_song(title);
    plain(bare.as_ref().map_or(title, |(title, _)| title))
}

async fn editions_hold(
    client: &Client,
    record: &Record,
    ours: &[(String, Option<i64>)],
    how: Compare,
) -> anyhow::Result<Held> {
    let near = match how {
        Compare::Exact => super::hierarchy::near,
        _ => same_length,
    };
    let editions: Vec<Uuid> = match record.detail {
        Detail::Release(_) => vec![record.id],
        _ => listed(client, record.id, "release")
            .await?
            .unwrap_or_default()
            .into_iter()
            .filter(|link| link.target.as_ref().is_some_and(|t| t.kind == "release"))
            .filter_map(|link| link.entity_id)
            .take(12)
            .collect(),
    };
    let mut waiting = editions.is_empty();
    let mut found = vec![false; ours.len()];
    let mut in_one = 0;
    let mut songs = false;
    for edition in editions {
        let mut tracks = listed(client, edition, "track").await?;
        if tracks.is_none() {
            // Reading the record lets the metadata service publish it.
            client.record(edition, None, None).await?;
            tracks = listed(client, edition, "track").await?;
        }
        let Some(mut tracks) = tracks else {
            waiting = true;
            continue;
        };
        if tracks.is_empty() {
            tracks = listed(client, edition, "store_track")
                .await?
                .unwrap_or_default();
        }
        songs |= !tracks.is_empty();
        let any_size = matches!(how, Compare::Names | Compare::Loose | Compare::LooseOrTitle);
        if !any_size && tracks.len() > ours.len() * 2 {
            continue;
        }
        let mut used = vec![false; tracks.len()];
        for ((title, length), found) in ours.iter().zip(&mut found) {
            let at = tracks.iter().enumerate().position(|(at, track)| {
                if how == Compare::Names {
                    return !used[at] && base(&track.title) == base(title);
                }
                // Stores and tags put the guests in different places. That is
                // the same song only when the length agrees too.
                let same = plain(&track.title) == plain(title);
                !used[at]
                    && (same || unguested(&track.title) == unguested(title))
                    && match track.duration_ms.filter(|ms| *ms > 0) {
                        Some(theirs) => length.is_some_and(|ours| near(ours, theirs as i64)),
                        None if !same => false,
                        None => matches!(how, Compare::OrTitle | Compare::LooseOrTitle),
                    }
            });
            if let Some(at) = at {
                used[at] = true;
                *found = true;
            }
        }
        in_one = in_one.max(used.iter().filter(|used| **used).count());
        if in_one == ours.len() {
            break;
        }
    }
    Ok(Held {
        together: found.iter().filter(|found| **found).count(),
        in_one,
        waiting,
        songs,
    })
}

/// Songs from which most of them are enough to tell an album. On a long
/// compilation some titles are always spelled in another way.
const MANY: usize = 8;

/// Albums read for one title at most. With more, none can be told apart.
const ALIKE: usize = 10;

/// What the songs of an album say about the albums of its name.
pub(super) enum ByTracks {
    One(Uuid),
    /// A record is still being fetched.
    Waiting,
    None,
}

// Stricter than for an album that its name or ID settles.
fn same_length(ours: i64, theirs: i64) -> bool {
    ours > 0 && theirs > 0 && ours.abs_diff(theirs) <= 5_000
}

/// The one album of our artist, under a reading of our title, that holds our
/// songs by title and length: all of them, or two thirds of many while no
/// other album holds even half of those. The year does not count.
pub(super) async fn album_by_tracks(
    client: &Client,
    pool: &sqlx::PgPool,
    id: Uuid,
    wanted: &Discovery,
    candidates: &[Hit],
) -> anyhow::Result<ByTracks> {
    let artist = wanted.hints.as_ref().and_then(|h| h.artist.as_deref());
    let (Some(title), Some(artist), true) = (
        wanted.query.as_deref(),
        artist,
        matches!(wanted.kind.as_str(), "release_group" | "release") && wanted.ids.is_empty(),
    ) else {
        return Ok(ByTracks::None);
    };
    let ours: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT title,duration_ms::bigint FROM entities
         WHERE parent_id=$1 AND kind='track' AND available",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    if ours.is_empty() || ours.iter().any(|(_, length)| length.is_none()) {
        return Ok(ByTracks::None);
    }
    // A store has editions only.
    let store = |hit: &Hit| {
        wanted.kind == "release_group" && hit.kind == "release" && hit.musicbrainz.is_none()
    };
    // Whether it comes from a store and still has to name its artist.
    let mut alike = std::collections::BTreeMap::new();
    let readings = super::evidence::album_readings(title, artist);
    for &reading in &readings {
        let found = client
            .search(&Search {
                // "Vol.10" is one word to the search.
                q: reading.replace('.', " "),
                kind: Some(wanted.kind.clone()),
                limit: Some(50),
                ..Default::default()
            })
            .await?;
        alike.extend(
            found
                .iter()
                .chain(candidates)
                .filter(|hit| {
                    (hit.kind == wanted.kind || store(hit))
                        && (super::evidence::same_name(&wanted.kind, &hit.title, reading)
                            || super::evidence::same_volume(&hit.title, reading))
                        && hit
                            .artist
                            .as_deref()
                            .map_or(store(hit), |credit| super::evidence::leads(artist, credit))
                })
                .filter_map(|hit| Some((hit.id?, (store(hit), hit.artist.is_none())))),
        );
    }
    // The lookup also offers records that it knows by an alias. A hit carries
    // the main title only, so the aliases come from the record.
    for hit in candidates {
        let Some(album) = hit.id.filter(|album| !alike.contains_key(album)) else {
            continue;
        };
        if !(hit.kind == wanted.kind || store(hit))
            || !hit
                .artist
                .as_deref()
                .map_or(store(hit), |credit| super::evidence::leads(artist, credit))
        {
            continue;
        }
        let record = match client
            .record(album, wanted.language.as_deref(), None)
            .await?
        {
            Read::Found { value, .. } => value.record,
            Read::Pending(_) => return Ok(ByTracks::Waiting),
            _ => continue,
        };
        if record.aliases.iter().any(|alias| {
            readings
                .iter()
                .any(|reading| super::evidence::same_name(&wanted.kind, alias, reading))
        }) {
            alike.insert(album, (store(hit), hit.artist.is_none()));
        }
    }
    if alike.len() > ALIKE {
        return Ok(ByTracks::None);
    }
    // A single and an album can share a name. A song with another title than
    // the album tells that it is no single.
    let part = ours.iter().any(|(song, _)| base(song) != base(title));
    let mut fitting = Vec::new();
    for (album, (store, unnamed)) in alike {
        let record = match client
            .record(album, wanted.language.as_deref(), None)
            .await?
        {
            Read::Found { value, .. } => value.record,
            Read::Pending(_) => return Ok(ByTracks::Waiting),
            _ => return Ok(ByTracks::None),
        };
        if unnamed {
            let credits = listed(client, album, "artist_credit")
                .await?
                .unwrap_or_default();
            if !credits
                .iter()
                .any(|credit| super::evidence::leads(artist, &credit.title))
            {
                continue;
            }
        }
        let how = if ours.len() >= MANY {
            Compare::OrTitle
        } else if part {
            Compare::LooseOrTitle
        } else if store {
            Compare::Loose
        } else {
            Compare::Length
        };
        let held = editions_hold(client, &record, &ours, how).await?;
        if held.waiting && held.in_one < ours.len() {
            return Ok(ByTracks::Waiting);
        }
        fitting.push((held.in_one, album));
    }
    fitting.sort_by_key(|(songs, _)| std::cmp::Reverse(*songs));
    let next = fitting.get(1).map_or(0, |(songs, _)| *songs);
    Ok(match fitting.first() {
        Some((all, album)) if *all == ours.len() && next < ours.len() => ByTracks::One(*album),
        Some((most, album))
            if ours.len() >= MANY && *most * 3 >= ours.len() * 2 && next * 2 < *most =>
        {
            ByTracks::One(*album)
        }
        _ => ByTracks::None,
    })
}

/// The one song of our artist that has our title without its "(feat. …)" or
/// "(Original Mix)" note, and our length within three seconds.
pub(super) async fn song_without_notes(
    client: &Client,
    wanted: &Discovery,
    candidates: &[Hit],
) -> anyhow::Result<ByTracks> {
    let hints = wanted.hints.as_ref();
    let (Some((title, guests)), Some(artist), Some(length), true) = (
        wanted.query.as_deref().and_then(super::evidence::bare_song),
        hints.and_then(|h| h.artist.as_deref()),
        hints.and_then(|h| h.duration_ms),
        wanted.kind == "recording" && wanted.ids.is_empty(),
    ) else {
        return Ok(ByTracks::None);
    };
    // Our artist can be a joint name, "A & B".
    let first = artist
        .split([',', ';', '&'])
        .next()
        .unwrap_or(artist)
        .trim();
    let found = client
        .search(&Search {
            q: title.clone(),
            kind: Some(wanted.kind.clone()),
            limit: Some(50),
            ..Default::default()
        })
        .await?;
    // With a full page there may be more, and ours cannot be told alone.
    if found.len() >= 50 {
        return Ok(ByTracks::None);
    }
    let alike: std::collections::BTreeSet<Uuid> = found
        .iter()
        .chain(candidates)
        .filter(|hit| {
            let theirs = super::evidence::bare_song(&hit.title)
                .map_or_else(|| hit.title.clone(), |(bare, _)| bare);
            hit.kind == wanted.kind
                && super::evidence::same_name(&wanted.kind, &theirs, &title)
                && hit.artist.as_deref().is_some_and(|credit| {
                    let named = fold(&format!("{credit} {}", hit.title));
                    (super::evidence::leads(artist, credit)
                        || super::evidence::leads(first, credit))
                        && guests.iter().all(|guest| named.contains(&fold(guest)))
                })
        })
        .filter_map(|hit| hit.id)
        .collect();
    if alike.len() > ALIKE {
        return Ok(ByTracks::None);
    }
    let mut fitting = Vec::new();
    for song in alike {
        let record = match client
            .record(song, wanted.language.as_deref(), None)
            .await?
        {
            Read::Found { value, .. } => value.record,
            Read::Pending(_) => return Ok(ByTracks::Waiting),
            _ => return Ok(ByTracks::None),
        };
        if let Detail::Recording(track) = &record.detail
            && track
                .duration_ms
                .is_some_and(|theirs| theirs > 0 && length.abs_diff(theirs) <= 3_000)
        {
            fitting.push(song);
        }
    }
    Ok(match fitting.as_slice() {
        [only] => ByTracks::One(*only),
        _ => ByTracks::None,
    })
}

/// Whether a record lists tracks and not one of our songs is among them, by
/// title or by length. An unknown length proves nothing.
pub(super) async fn none_listed(
    pool: &sqlx::PgPool,
    id: Uuid,
    tracks: &[Link],
) -> sqlx::Result<bool> {
    if tracks.is_empty() {
        return Ok(false);
    }
    let ours: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT title,duration_ms::bigint FROM entities
         WHERE parent_id=$1 AND kind='track' AND available",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    // A short title inside a longer one is the same song with another note.
    let same =
        |a: &str, b: &str| a == b || a.len() >= 4 && b.contains(a) || b.len() >= 4 && a.contains(b);
    // Another mix of a song is still a song of this record, see `base`.
    // Titles in two scripts, as "veronica" and "ベロニカ", cannot be compared.
    let foreign = |name: &str| {
        name.chars().any(char::is_alphabetic)
            && !name.chars().any(|c| c.is_alphabetic() && c < '\u{250}')
    };
    Ok(!ours.is_empty()
        && ours.iter().all(|(name, length)| {
            let title = base(name);
            // A bonus track is often missing from the listed edition.
            !name.to_lowercase().contains("bonus")
                && tracks.iter().all(|track| {
                    !std::iter::once(&track.title)
                        .chain(track.titles.values())
                        .any(|other| foreign(other) != foreign(name) || same(&title, &base(other)))
                        && length.zip(track.duration_ms).is_some_and(|(a, b)| {
                            !super::hierarchy::near(a, b as i64) && a.abs_diff(b as i64) > 5_000
                        })
                })
        }))
}

/// The links of one relation, or None for a record that is not published yet.
async fn listed(client: &Client, id: Uuid, relation: &str) -> anyhow::Result<Option<Vec<Link>>> {
    let mut links = Vec::new();
    let mut offset = Some(0);
    while let Some(at) = offset.filter(|at| *at < 500) {
        let query = LinkQuery {
            relation: Some(relation.into()),
            offset: Some(at),
            limit: Some(100),
            ..Default::default()
        };
        match client.links(id, &query).await {
            Ok(page) => {
                offset = page.next.filter(|next| *next > at);
                links.extend(page.links);
            }
            Err(heya_metadata_client::Error::Service { status: 404, .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(links))
}

// "Original mix" names the song itself. Other mixes are other recordings.
pub(super) fn plain(value: &str) -> String {
    let mut text = fold(value);
    for same in ["(original mix)", "[original mix]", " - original mix"] {
        text = text.replace(same, "");
    }
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

// Guest names come and go between a file tag and a store title, and so do
// accents.
fn fold(value: &str) -> String {
    let mut text: String = value
        .nfkd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .collect();
    text = text.replace(['‐', '‑'], "-");
    for open in ["(feat", "[feat", "(ft.", "[ft."] {
        while let Some(at) = text.find(open) {
            let close = if open.starts_with('(') { ')' } else { ']' };
            let Some(end) = text[at..].find(close) else {
                break;
            };
            text.replace_range(at..=at + end, "");
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
