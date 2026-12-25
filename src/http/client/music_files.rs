//! The files that can play one song, and the one an account picked. A song has
//! its own files and the files of every track with the same metadata match, in
//! any library that the account can see.
//!
//! The pick is the `config` key `track_file_<id>`. The ID is the matched
//! recording, so one pick covers every copy, or else the track.
use super::{ApiError, Identity, Session, display, hidden, invalid, protected, recording};
use crate::http::admin::errors;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, put_with},
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

/// Whether two tracks, given as SQL expressions, are matched to one recording.
macro_rules! same_recording {
    ($track:literal, $other:literal) => {
        concat!(
            "EXISTS (SELECT FROM entity_metadata one JOIN entity_metadata two
                ON two.provider_entity_key=one.provider_entity_key AND two.match_state='ready'
              WHERE one.entity_id=",
            $track,
            " AND one.match_state='ready' AND two.entity_id=",
            $other,
            ")"
        )
    };
}
pub(in crate::http) use same_recording;

/// The config key of the pick for track `$2`.
macro_rules! pick_key {
    () => {
        "'track_file_'||replace(coalesce((SELECT provider_entity_key FROM entity_metadata
             WHERE entity_id=$2 AND match_state='ready'),$2)::text,'-','')"
    };
}

/// The playable files of track `$2` for account `$1`, its own and its copies'.
macro_rules! song_files {
    ($select:literal, $tail:expr) => {
        concat!(
            "WITH own AS (
                SELECT t.id,m.provider_entity_key AS recording FROM entities t
                JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
                JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
                LEFT JOIN entity_metadata m ON m.entity_id=t.id AND m.match_state='ready'
                WHERE t.id=$2 AND t.kind='track' AND t.available
             ), copies AS (
                SELECT id FROM own
                UNION SELECT peer.entity_id FROM own JOIN entity_metadata peer
                  ON peer.provider_entity_key=own.recording AND peer.match_state='ready'
             ) ",
            $select,
            " FROM copies c
             JOIN entities t ON t.id=c.id AND t.kind='track' AND t.available
             JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
             JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
             JOIN entity_files x ON x.entity_id=t.id
             JOIN library_files f ON f.id=x.file_id AND f.class='primary' AND f.status='ok'
             JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=t.library_id ",
            $tail
        )
    };
}

#[derive(sqlx::FromRow)]
pub(in crate::http) struct Picked {
    pub file_id: Uuid,
    /// The track that holds the file: the song itself or one of its copies.
    pub track_id: Uuid,
    pub pending: bool,
}

/// The file that the account picked for this song, while it can still be played.
pub(in crate::http) async fn picked_file(
    pool: &PgPool,
    account: Uuid,
    track: Uuid,
) -> sqlx::Result<Option<Picked>> {
    sqlx::query_as(song_files!(
        "SELECT f.id AS file_id,t.id AS track_id,f.probed_at IS NULL AS pending",
        concat!(
            "WHERE f.id=(SELECT value::uuid FROM config WHERE account_id=$1 AND key=",
            pick_key!(),
            ") ORDER BY t.id<>$2,t.id LIMIT 1"
        )
    ))
    .bind(account)
    .bind(track)
    .fetch_optional(pool)
    .await
}

/// The songs among these for which the account stored a pick. Few have one,
/// and `picked_file` then says whether it can still be played.
pub(in crate::http) async fn with_pick(
    pool: &PgPool,
    account: Uuid,
    tracks: &[Uuid],
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT w.id FROM unnest($2::uuid[]) w(id) WHERE EXISTS (
             SELECT FROM config WHERE account_id=$1 AND key='track_file_'||replace(coalesce(
                 (SELECT provider_entity_key FROM entity_metadata
                  WHERE entity_id=w.id AND match_state='ready'),w.id)::text,'-',''))",
    )
    .bind(account)
    .bind(tracks)
    .fetch_all(pool)
    .await
}

/// A copy that differs more than this from the song's own files can be another
/// version under the same match. It plays only when picked.
const SAME_LENGTH_MS: i64 = 3000;

/// The files of a song's copies that can stand in for its own, largest bitrate first.
pub(in crate::http) async fn copy_files(
    pool: &PgPool,
    account: Uuid,
    track: Uuid,
) -> sqlx::Result<Vec<Picked>> {
    sqlx::query_as(song_files!(
        "SELECT f.id AS file_id,t.id AS track_id,f.probed_at IS NULL AS pending",
        "WHERE t.id<>$2 AND EXISTS (SELECT FROM entity_files mine JOIN library_files o ON o.id=mine.file_id
             WHERE mine.entity_id=$2 AND o.class='primary' AND o.id<>f.id
               AND abs(o.duration_ms-f.duration_ms)<=$3)
           AND NOT EXISTS (SELECT FROM entity_files mine WHERE mine.entity_id=$2 AND mine.file_id=f.id)
         ORDER BY f.size_bytes::float8/nullif(f.duration_ms,0) DESC NULLS LAST,f.id LIMIT 6"
    ))
    .bind(account)
    .bind(track)
    .bind(SAME_LENGTH_MS)
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow)]
struct Row {
    file_id: Uuid,
    track_id: Uuid,
    part_number: i32,
    album_id: Option<Uuid>,
    album_title: Option<String>,
    year: Option<i32>,
    disc_number: Option<i32>,
    track_number: Option<i32>,
    library_id: Uuid,
    library_name: String,
    extension: String,
    size_bytes: i64,
    duration_ms: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct TrackFile {
    file_id: Uuid,
    /// The track that holds the file. It differs from the requested track for a copy.
    track_id: Uuid,
    album_id: Option<Uuid>,
    album_title: Option<String>,
    year: Option<i32>,
    disc_number: Option<i32>,
    track_number: Option<i32>,
    /// The release tags of the file, which tell editions apart.
    release_id: Option<Uuid>,
    label: Option<String>,
    media: Option<String>,
    library_id: Uuid,
    library_name: String,
    /// A short description such as `FLAC 24/96` or `MP3 320`.
    format: Option<String>,
    codec: Option<String>,
    extension: String,
    lossless: bool,
    bit_depth: Option<u32>,
    sample_rate: Option<u32>,
    /// Bits per second, of the audio stream or else of the whole file.
    bit_rate: Option<u32>,
    channels: Option<u32>,
    size_bytes: i64,
    duration_ms: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum DefaultReason {
    /// The song has one file.
    OnlyFile,
    /// Lossless first, then bit depth, sample rate and bitrate. Only copies of
    /// about the same length are compared.
    BestQuality,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct TrackFiles {
    track_id: Uuid,
    /// The file that plays without a pick, on a player that needs no conversion.
    default_file_id: Option<Uuid>,
    default_reason: Option<DefaultReason>,
    /// The pick of this account. Null when there is none or its file is gone.
    chosen_file_id: Option<Uuid>,
    /// Best quality first.
    files: Vec<TrackFile>,
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/music/tracks/{id}/files",
            get_with(list, |op| {
                protected(op)
                    .id("trackFiles")
                    .tag("Playback")
                    .summary("List the files that can play a song, with the default and the pick")
                    .response::<200, Json<TrackFiles>>()
            }),
        )
        .api_route(
            "/v1/music/tracks/{id}/file",
            put_with(pick, |op| {
                errors::<400>(protected(op), &["invalid_input"])
                    .id("chooseTrackFile")
                    .tag("Playback")
                    .summary("Pick the file that plays a song for this account")
                    .response::<204, ()>()
            })
            .merge(delete_with(clear, |op| {
                protected(op)
                    .id("clearTrackFile")
                    .tag("Playback")
                    .summary("Play the default file of a song again")
                    .response::<204, ()>()
            })),
        )
}

/// The album of a track that the account can see.
async fn album_of(pool: &PgPool, account: Uuid, track: Uuid) -> Result<Option<Uuid>, ApiError> {
    sqlx::query_scalar(
        "SELECT t.parent_id FROM entities t
         JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
         WHERE t.id=$2 AND t.kind='track' AND t.available",
    )
    .bind(account)
    .bind(track)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)
}

async fn list(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<TrackFiles>, ApiError> {
    let album = album_of(&pool, session.user, id).await?;
    let mut rows: Vec<Row> = sqlx::query_as(song_files!(
        "SELECT DISTINCT ON (f.id) f.id AS file_id,t.id AS track_id,x.part_number,
            a.id AS album_id,a.display_title AS album_title,a.year,
            n.disc_number,n.track_number,l.id AS library_id,l.name AS library_name,
            coalesce(lower(substring(f.path from '[.]([^/.]+)$')),'') AS extension,
            f.size_bytes,f.duration_ms",
        "LEFT JOIN entities a ON a.id=t.parent_id AND a.kind='album'
         LEFT JOIN music_tracks n ON n.id=t.id
         ORDER BY f.id,t.id<>$2,t.id"
    ))
    .bind(session.user)
    .bind(id)
    .fetch_all(&pool)
    .await?;
    // The order in which playback compares the files of a track.
    rows.sort_by_key(|row| (row.part_number, row.file_id));
    let own = rows.iter().filter(|row| row.track_id == id).count();
    let preferred = if own > 1 {
        super::preferred_file(&pool, session.user, id, album).await?
    } else {
        None
    };
    let ids: Vec<_> = rows.iter().map(|row| row.file_id).collect();
    let mut facts = display::load_facts(&pool, &ids).await?;
    let mut best = None;
    let lengths: Vec<_> = rows
        .iter()
        .filter(|row| row.track_id == id)
        .filter_map(|row| row.duration_ms)
        .collect();
    let mut files = Vec::with_capacity(rows.len());
    for row in rows {
        let probe = facts
            .remove(&row.file_id)
            .map(|facts| facts.probe)
            .unwrap_or_default();
        let stream = probe["streams"]
            .as_array()
            .and_then(|streams| streams.iter().find(|s| s["codec_type"] == "audio"));
        let number = |key: &str| stream.and_then(|s| display::positive(&s[key]));
        let codec = stream.and_then(|s| s["codec_name"].as_str());
        let lossless = codec.is_some_and(|codec| {
            matches!(codec, "flac" | "alac" | "wavpack" | "ape") || codec.starts_with("pcm_")
        });
        let bit_depth = number("bits_per_raw_sample").or_else(|| number("bits_per_sample"));
        let sample_rate = number("sample_rate");
        let stream_rate = number("bit_rate");
        let bit_rate = stream_rate.or_else(|| display::positive(&probe["format"]["bit_rate"]));
        let same_length = row
            .duration_ms
            .is_some_and(|ms| lengths.iter().any(|own| (own - ms).abs() <= SAME_LENGTH_MS));
        if (row.track_id == id || same_length) && probe["encrypted"] != true {
            let rank = (
                lossless,
                bit_depth.unwrap_or_default(),
                sample_rate.unwrap_or_default(),
                stream_rate.unwrap_or_default(),
                preferred == Some(row.file_id),
                row.track_id == id,
            );
            if best.is_none_or(|(old, _)| rank > old) {
                best = Some((rank, row.file_id));
            }
        }
        let tag = |key: &str| {
            recording::values(&probe["music"]["tags"][key])
                .into_iter()
                .next()
        };
        files.push(TrackFile {
            format: codec.map(|codec| super::audio_label(codec, bit_depth, sample_rate, bit_rate)),
            codec: codec.map(str::to_owned),
            release_id: tag("musicbrainz_albumid").and_then(|id| crate::metadata::tag_mbid(&id)),
            label: tag("label"),
            media: tag("media"),
            file_id: row.file_id,
            track_id: row.track_id,
            album_id: row.album_id,
            album_title: row.album_title,
            year: row.year,
            disc_number: row.disc_number,
            track_number: row.track_number,
            library_id: row.library_id,
            library_name: row.library_name,
            extension: row.extension,
            lossless,
            bit_depth,
            sample_rate,
            bit_rate,
            channels: number("channels"),
            size_bytes: row.size_bytes,
            duration_ms: row.duration_ms,
        });
    }
    files.sort_by(|a, b| {
        (b.lossless, b.bit_depth, b.sample_rate, b.bit_rate)
            .cmp(&(a.lossless, a.bit_depth, a.sample_rate, a.bit_rate))
            .then_with(|| (a.track_id != id).cmp(&(b.track_id != id)))
            .then_with(|| a.library_name.cmp(&b.library_name))
            .then_with(|| a.file_id.cmp(&b.file_id))
    });
    let default_file_id = best.map(|(_, file)| file);
    let default_reason = default_file_id.map(|_| {
        if files.len() == 1 {
            DefaultReason::OnlyFile
        } else {
            DefaultReason::BestQuality
        }
    });
    let chosen_file_id = picked_file(&pool, session.user, id)
        .await?
        .map(|picked| picked.file_id);
    Ok(Json(TrackFiles {
        track_id: id,
        default_file_id,
        default_reason,
        chosen_file_id,
        files,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TrackFilePick {
    /// A `file_id` from the list of the song's files.
    file_id: Uuid,
}

async fn pick(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<TrackFilePick>,
) -> Result<StatusCode, ApiError> {
    album_of(&pool, session.user, id).await?;
    let written = sqlx::query(song_files!(
        "INSERT INTO config(account_id,key,value) SELECT $1,pick.key,f.id::text",
        concat!(
            "CROSS JOIN (SELECT ",
            pick_key!(),
            " AS key) pick WHERE f.id=$3 LIMIT 1
             ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()"
        )
    ))
    .bind(session.user)
    .bind(id)
    .bind(input.file_id)
    .execute(&pool)
    .await?;
    if written.rows_affected() == 0 {
        return Err(invalid());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn clear(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode, ApiError> {
    album_of(&pool, session.user, id).await?;
    sqlx::query(concat!(
        "DELETE FROM config WHERE account_id=$1 AND key=",
        pick_key!()
    ))
    .bind(session.user)
    .bind(id)
    .execute(&pool)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
