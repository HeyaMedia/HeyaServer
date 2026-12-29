//! Match recordings and works with the copies that the account can play.
use std::sync::LazyLock;

use heya_metadata_client::api::{FamilyRequest, SongFamily, SongLink, SongVersion};

use super::*;
use crate::http::client::music_lookup::Lazy;

static FAMILIES: LazyLock<Lazy<SongFamily>> = LazyLock::new(Lazy::new);

#[derive(sqlx::FromRow)]
struct LocalVersion {
    item: Uuid,
    title: String,
    year: Option<i32>,
    artist: Uuid,
    artist_name: String,
    artist_mbid: Option<String>,
    recording: Option<String>,
    work: Uuid,
    cover: bool,
}

async fn local_versions(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    extra_works: Vec<Uuid>,
) -> sqlx::Result<Vec<LocalVersion>> {
    sqlx::query_as(concat!(
        "WITH wanted AS (
            SELECT musicbrainz_key AS work FROM music_works WHERE entity_id=$2 AND musicbrainz_key IS NOT NULL
            UNION SELECT unnest($3::uuid[])
         ), own AS (
            SELECT ar.primary_artist_id AS id, lower(d.value) AS mbid
            FROM entities e JOIN entity_specs ar ON ar.kind='album' AND ar.id=e.parent_id
            LEFT JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=ar.primary_artist_id
                AND key='musicbrainz' ORDER BY ordinal DESC LIMIT 1) d ON true
            WHERE e.id=$2
         ) SELECT DISTINCT ON (w.work,a.id) e.id AS item,e.title,album.year,
            a.id AS artist,a.title AS artist_name,lower(aid.value) AS artist_mbid,
            lower(rid.value) AS recording,w.work,c.track_id IS NOT NULL AS cover
         FROM wanted w JOIN music_works x ON x.musicbrainz_key=w.work
         JOIN entities e ON e.id=x.entity_id AND e.kind='track' AND e.available
         JOIN entities album ON album.id=e.parent_id AND album.kind='album' AND album.available
         JOIN entities a ON a.id=album.parent_id AND a.kind='artist' AND a.available
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=l.id AND g.account_id=$1
         LEFT JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=a.id
            AND key='musicbrainz' ORDER BY ordinal DESC LIMIT 1) aid ON true
         LEFT JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=e.id
            AND key='musicbrainz' ORDER BY ordinal DESC LIMIT 1) rid ON true
         LEFT JOIN music_covers c ON c.track_id=e.id AND c.work=w.work
         CROSS JOIN own
         WHERE e.id<>$2 AND a.id<>own.id AND (own.mbid IS NULL OR lower(aid.value) IS DISTINCT FROM own.mbid)",
        crate::rights::age_open!("e", "$1"),
        crate::rights::age_open!("a", "$1"),
        " ORDER BY w.work,a.id,(c.track_id IS NOT NULL) DESC,album.year NULLS LAST,e.id"
    ))
    .bind(account)
    .bind(id)
    .bind(extra_works)
    .fetch_all(pool)
    .await
}

async fn exact_matches(
    pool: &PgPool,
    account: Uuid,
    recordings: &[String],
    artists: &[String],
    own: Uuid,
) -> sqlx::Result<(HashMap<String, Uuid>, HashMap<String, Uuid>)> {
    let rows: Vec<(String, String, Uuid)> = sqlx::query_as(concat!(
        "WITH wanted(kind,mbid) AS (
            SELECT 'track',unnest($2::text[]) UNION SELECT 'artist',unnest($3::text[])
         ) SELECT DISTINCT ON (w.kind,w.mbid) w.kind,w.mbid,e.id FROM wanted w
         JOIN entity_fields d ON d.field_type='detail' AND d.key='musicbrainz' AND lower(d.value)=w.mbid
         JOIN entities e ON e.id=d.entity_id AND e.available AND e.kind=w.kind
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=l.id AND g.account_id=$1
         WHERE NOT EXISTS (SELECT FROM entity_fields x WHERE x.field_type='detail' AND x.entity_id=d.entity_id
            AND x.key=d.key AND x.ordinal>d.ordinal)",
        crate::rights::age_open!("e", "$1"),
        " ORDER BY w.kind,w.mbid,(e.id=$4) DESC,e.id"
    ))
    .bind(account)
    .bind(recordings)
    .bind(artists)
    .bind(own)
    .fetch_all(pool)
    .await?;
    let (mut tracks, mut artists) = (HashMap::new(), HashMap::new());
    for (kind, mbid, id) in rows {
        if kind == "track" {
            tracks.insert(mbid, id);
        } else {
            artists.insert(mbid, id);
        }
    }
    Ok((tracks, artists))
}

fn held(
    row: &SongVersion,
    work: Option<Uuid>,
    exact: &HashMap<String, Uuid>,
    local: &[LocalVersion],
) -> Option<Uuid> {
    exact.get(&row.id.to_string()).copied().or_else(|| {
        let work = work?;
        let [artist] = row.artists.as_slice() else {
            return None;
        };
        let mbid = artist.id.to_string();
        local
            .iter()
            .find(|r| r.work == work && r.artist_mbid.as_deref() == Some(&mbid))
            .map(|r| r.item)
    })
}

pub(super) async fn fill(
    facts: &mut MusicFacts,
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
) -> Result<bool, ApiError> {
    let (recording, lookups): (Option<String>, bool) = sqlx::query_as(
        "SELECT (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=e.id AND key='musicbrainz'
            ORDER BY ordinal DESC LIMIT 1), EXISTS (SELECT FROM libraries_config c
            WHERE c.library_id=e.library_id AND c.library_path_id IS NULL
              AND c.key='metadata_lookups' AND c.value='true') FROM entities e WHERE e.id=$1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .unwrap_or_default();
    let recording = recording.as_deref().and_then(crate::metadata::tag_mbid);
    let answer = match recording {
        Some(recording) => FAMILIES
            .get(recording, lookups, move |client| async move {
                let mut rows = client
                    .song_families(&FamilyRequest {
                        recordings: vec![recording],
                    })
                    .await?;
                Ok(rows.remove(&recording).unwrap_or_default())
            })
            .await
            .unwrap_or_else(|_| Some(Default::default())),
        None => Some(Default::default()),
    };
    let pending = answer.is_none();
    let answer = answer.unwrap_or_default();
    let local = local_versions(
        pool,
        account,
        id,
        answer.works.iter().map(|w| w.id).collect(),
    )
    .await?;
    let remote: Vec<_> = answer
        .works
        .iter()
        .flat_map(|w| w.original.iter().chain(&w.items))
        .chain(answer.links.iter().flat_map(|group| &group.items))
        .collect();
    let recordings = remote.iter().map(|r| r.id.to_string()).collect::<Vec<_>>();
    let artists = remote
        .iter()
        .flat_map(|r| &r.artists)
        .map(|a| a.id.to_string())
        .collect::<Vec<_>>();
    let (exact, artists) = exact_matches(pool, account, &recordings, &artists, id).await?;
    let link = |row: &SongVersion, item: Option<Uuid>| FactLink {
        name: row.title.clone(),
        kind: "song",
        item,
        key: Some(row.id.to_string()),
        year: row.year.map(i32::from),
        people: row
            .artists
            .iter()
            .map(|a| FactLink {
                name: a.name.clone(),
                kind: "artist",
                item: artists.get(&a.id.to_string()).copied(),
                key: Some(a.id.to_string()),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let mut originals = Vec::new();
    let mut covers = Vec::new();
    let mut versions = Vec::new();
    let mut shown = HashSet::new();
    for work in &answer.works {
        if let Some(first) = &work.original
            && Some(first.id) != recording
            && shown.insert(first.id)
        {
            let item = held(first, Some(work.id), &exact, &local);
            originals.push(link(first, item));
        }
    }
    for work in &answer.works {
        for row in &work.items {
            if Some(row.id) == recording || !shown.insert(row.id) {
                continue;
            }
            let item = held(row, Some(work.id), &exact, &local);
            let group = if row.marks.iter().any(|m| m == "cover") {
                &mut covers
            } else {
                &mut versions
            };
            group.push(link(row, item));
        }
    }
    let mut local_seen = HashSet::new();
    for row in local {
        if !local_seen.insert(row.item)
            || originals
                .iter()
                .chain(&covers)
                .chain(&versions)
                .any(|link| {
                    link.item == Some(row.item) || link.key.is_some() && link.key == row.recording
                })
        {
            continue;
        }
        let item = FactLink {
            name: row.title,
            kind: "song",
            item: Some(row.item),
            key: row.recording,
            year: row.year,
            people: vec![FactLink {
                name: row.artist_name,
                kind: "artist",
                item: Some(row.artist),
                key: row.artist_mbid,
                ..Default::default()
            }],
            ..Default::default()
        };
        if row.cover {
            covers.push(item);
        } else {
            versions.push(item);
        }
    }
    facts.original = list(originals, 0, vec![musicbrainz()]);
    facts.covers = list(covers, 0, vec![musicbrainz()]);
    facts.versions = list(versions, 0, vec![musicbrainz()]);
    for group in &answer.links {
        let links = group
            .items
            .iter()
            .map(|r| link(r, held(r, None, &exact, &[])))
            .collect();
        let value = list(links, group.total as usize, vec![musicbrainz()]);
        *match group.kind {
            SongLink::Samples => &mut facts.samples,
            SongLink::SampledBy => &mut facts.sampled_by,
            SongLink::RemixOf => &mut facts.remix_of,
            SongLink::Remixes => &mut facts.remixes,
            SongLink::MashesUp => &mut facts.mashes_up,
            SongLink::MashedUpIn => &mut facts.mashed_up_in,
        } = value;
    }
    Ok(pending)
}
