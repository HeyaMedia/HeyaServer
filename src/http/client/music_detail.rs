//! Ordered credits are only expanded for a track or album detail request.
use super::ApiError;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, JsonSchema, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub(super) enum MusicRole {
    Composer,
    Lyricist,
    Conductor,
    Orchestra,
    Ensemble,
    Performer,
    Producer,
    Engineer,
    Mixer,
    Remixer,
    Arranger,
    Featured,
    Other,
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
enum CreditSource {
    Local,
    Provider,
    User,
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
enum CreditScope {
    Album,
    Track,
}

#[derive(Clone, Debug, Serialize, JsonSchema, sqlx::FromRow)]
struct Contributor {
    #[serde(skip)]
    entity_id: Uuid,
    id: Uuid,
    role: MusicRole,
    label: String,
    name: String,
    ordinal: i32,
    scope: CreditScope,
    source: CreditSource,
    join_phrase: Option<String>,
    instrument: Option<String>,
    artist_id: Option<Uuid>,
    mbid: Option<Uuid>,
}

impl Contributor {
    // Never collapse conflicting identities just because the names are alike.
    fn same(&self, other: &Self) -> bool {
        self.role == other.role
            && self.instrument == other.instrument
            && self.artist_id == other.artist_id
            && self.mbid == other.mbid
            && self.name == other.name
            && self.join_phrase == other.join_phrase
    }
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
struct MusicWork {
    #[serde(skip)]
    entity_id: Uuid,
    id: Uuid,
    mbid: Option<Uuid>,
    title: Option<String>,
    movement: Option<String>,
    number: Option<i32>,
    total: Option<i32>,
    source: CreditSource,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
struct TrackCredits {
    credits: Vec<Contributor>,
    works: Vec<MusicWork>,
    disc_subtitle: Option<String>,
    recording_id: Option<Uuid>,
    isrcs: Vec<String>,
}

#[derive(Debug, serde::Deserialize, Serialize, JsonSchema)]
struct EditionTrack {
    track_id: Uuid,
    file_id: Uuid,
}

/// The lowest known sample rate and depth across the selected files.
/// Both are absent when the corresponding measurement is incomplete.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
struct EditionQuality {
    codec: Option<String>,
    lossless: bool,
    sample_rate: Option<i32>,
    bit_depth: Option<i32>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
struct AlbumEdition {
    album_id: Uuid,
    /// A MusicBrainz release identifies the pressing within the release group.
    release_id: Option<Uuid>,
    title: String,
    year: Option<i32>,
    label: Option<String>,
    media: Option<String>,
    track_count: i64,
    #[sqlx(flatten)]
    quality: EditionQuality,
    preferred: bool,
    /// Local tracks and files in disc order, limited to this pressing.
    #[sqlx(json)]
    tracks: Vec<EditionTrack>,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct MusicDetail {
    credits: Vec<Contributor>,
    /// Album pages only. The preferred playable edition comes first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    editions: Vec<AlbumEdition>,
    /// Keyed by local track ID, including the requested track on track pages.
    tracks: BTreeMap<Uuid, TrackCredits>,
}

impl MusicDetail {
    fn shared_credits(&mut self) {
        let Some(first) = self.tracks.values().next() else {
            return;
        };
        for credit in &first.credits {
            if self
                .tracks
                .values()
                .all(|track| track.credits.iter().any(|other| credit.same(other)))
                && !self.credits.iter().any(|other| credit.same(other))
            {
                self.credits.push(Contributor {
                    scope: CreditScope::Album,
                    ..credit.clone()
                });
            }
        }
        for track in self.tracks.values_mut() {
            track
                .credits
                .retain(|c| !self.credits.iter().any(|other| c.same(other)));
        }
    }
}

/// The file of `track` in the edition that its album page lists first for this
/// account. `album` is the copy that the listener opened, if any.
/// As `preferred_file`, for several tracks of one album.
pub(in crate::http) async fn preferred_files(
    pool: &PgPool,
    account: Uuid,
    album: Uuid,
    tracks: &[Uuid],
) -> sqlx::Result<Vec<(Uuid, Uuid)>> {
    sqlx::query_as(concat!(
        "SELECT (t.value->>'track_id')::uuid, (t.value->>'file_id')::uuid FROM (",
        include_str!("music_editions.sql"),
        "\n) e CROSS JOIN LATERAL jsonb_array_elements(e.tracks) t
         WHERE e.preferred AND (t.value->>'track_id')::uuid = ANY($3)
           AND t.value->>'file_id' IS NOT NULL"
    ))
    .bind(account)
    .bind(album)
    .bind(tracks)
    .fetch_all(pool)
    .await
}

pub(in crate::http) async fn preferred_file(
    pool: &PgPool,
    account: Uuid,
    track: Uuid,
    album: Option<Uuid>,
) -> sqlx::Result<Option<Uuid>> {
    let Some(album) = album else {
        return Ok(None);
    };
    sqlx::query_scalar(concat!(
        "SELECT (t.value->>'file_id')::uuid FROM (",
        include_str!("music_editions.sql"),
        "\n) e CROSS JOIN LATERAL jsonb_array_elements(e.tracks) t
         WHERE e.preferred AND (t.value->>'track_id')::uuid=$3"
    ))
    .bind(account)
    .bind(album)
    .bind(track)
    .fetch_optional(pool)
    .await
}

pub(super) async fn load(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    library: Uuid,
    kind: &str,
) -> Result<Option<MusicDetail>, ApiError> {
    if !matches!(kind, "track" | "album") {
        return Ok(None);
    }
    let mut result = MusicDetail::default();
    let track_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entities WHERE available AND library_id=$2 AND kind='track'
         AND (id=$1 OR parent_id=$1)",
    )
    .bind(id)
    .bind(library)
    .fetch_all(pool)
    .await?;
    for &track in &track_ids {
        result.tracks.insert(track, TrackCredits::default());
    }
    let credits: Vec<Contributor> = sqlx::query_as(
        "SELECT c.entity_id,c.id,c.role,c.label,c.name,c.ordinal,c.source,c.join_phrase,c.instrument,
                e.kind AS scope,a.id AS artist_id,c.musicbrainz_key AS mbid
         FROM music_contributors c JOIN entities e ON e.id=c.entity_id
         LEFT JOIN entities a ON a.id=c.artist_id AND a.library_id=$3 AND a.available
              AND NOT EXISTS (SELECT FROM entities_details d WHERE d.entity_id=a.id
                  AND d.key='musicbrainz' AND lower(d.value)<>c.musicbrainz_key::text)
         WHERE (c.entity_id=ANY($1) OR c.entity_id=$2) AND e.available AND e.library_id=$3
         ORDER BY c.entity_id,CASE c.source WHEN 'user' THEN 0 WHEN 'local' THEN 1 ELSE 2 END,c.ordinal",
    )
    .bind(&track_ids)
    .bind(id)
    .bind(library)
    .fetch_all(pool)
    .await?;
    for entry in credits {
        let list = match result.tracks.get_mut(&entry.entity_id) {
            Some(t) => &mut t.credits,
            None => &mut result.credits,
        };
        if !list.iter().any(|c| c.same(&entry)) {
            list.push(entry);
        }
    }
    let works: Vec<MusicWork> = sqlx::query_as(
        "SELECT entity_id,id,musicbrainz_key AS mbid,title,movement,movement_number AS number,
                movement_total AS total,source FROM music_works WHERE entity_id=ANY($1)
         ORDER BY entity_id,CASE source WHEN 'user' THEN 0 WHEN 'local' THEN 1 ELSE 2 END,ordinal",
    )
    .bind(&track_ids)
    .fetch_all(pool)
    .await?;
    let mut seen = HashSet::new();
    for work in works {
        if let Some(track) = result.tracks.get_mut(&work.entity_id)
            && seen.insert((work.entity_id, work.mbid.unwrap_or(work.id)))
        {
            track.works.push(work);
        }
    }
    let tags: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT DISTINCT x.entity_id,d.key,d.value FROM entity_files x
         JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
         JOIN library_files_details d ON d.file_id=x.file_id
         WHERE x.entity_id=ANY($1) AND d.key IN ('probe_music_tag_discsubtitle',
               'probe_music_tag_musicbrainz_trackid','probe_music_tag_isrc') ORDER BY 1,2,3",
    )
    .bind(&track_ids)
    .fetch_all(pool)
    .await?;
    let mut previous = None;
    for (track_id, key, value) in tags {
        let Some(track) = result.tracks.get_mut(&track_id) else {
            continue;
        };
        let unique = previous
            .as_ref()
            .is_none_or(|(id, tag)| *id != track_id || tag != &key);
        match key.as_str() {
            "probe_music_tag_discsubtitle" => track.disc_subtitle = unique.then_some(value),
            "probe_music_tag_musicbrainz_trackid" => {
                track.recording_id = crate::metadata::tag_mbid(&value).filter(|_| unique);
            }
            "probe_music_tag_isrc" => super::recording::add_isrc(&mut track.isrcs, &value),
            _ => {}
        }
        previous = Some((track_id, key));
    }
    if kind == "album" {
        result.shared_credits();
        result.editions = sqlx::query_as(include_str!("music_editions.sql"))
            .bind(account)
            .bind(id)
            .fetch_all(pool)
            .await?;
    }
    Ok(Some(result))
}
