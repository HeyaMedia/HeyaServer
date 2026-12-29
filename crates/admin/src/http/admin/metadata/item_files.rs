//! What is known of the files of one title. Read from the database only: no
//! file is opened.

use std::collections::HashMap;

use super::*;
use crate::library::assigned::reason_text;

#[derive(Serialize, JsonSchema, Default)]
struct TitleFiles {
    total: i64,
    /// When the title was added. The date of one file is not kept.
    added: Option<crate::Timestamp>,
    /// Of a series. Ask for a season to read its files.
    seasons: Vec<FilesOfSeason>,
    /// Of a season, also those without a file.
    episodes: Vec<FilesOfEpisode>,
    /// Of everything else.
    files: Vec<ItemFile>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct FilesOfSeason {
    id: Uuid,
    number: Option<i32>,
    title: String,
    episodes: i64,
    episodes_with_file: i64,
    files: i64,
    size_bytes: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct FilesOfEpisode {
    id: Uuid,
    number: Option<i32>,
    title: String,
    #[sqlx(skip)]
    files: Vec<ItemFile>,
    #[serde(skip)]
    total: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct ItemFile {
    file_id: Uuid,
    /// The episode, song or movie the file is of.
    item_id: Uuid,
    title: String,
    #[sqlx(skip)]
    name: String,
    /// Inside the library folder.
    #[sqlx(skip)]
    folder: String,
    /// The full path.
    path: String,
    #[serde(skip)]
    root: String,
    library_id: Uuid,
    library: String,
    size_bytes: i64,
    duration_ms: Option<i64>,
    container: Option<String>,
    #[sqlx(skip)]
    bit_rate: Option<i64>,
    modified_at: crate::Timestamp,
    /// `ok`, `missing` or `error`.
    state: String,
    #[serde(skip)]
    last_error: Option<String>,
    #[sqlx(skip)]
    problem: Option<String>,
    /// The code of `problem`, one of the reasons of a match review.
    #[sqlx(skip)]
    problem_code: Option<String>,
    #[sqlx(skip)]
    chapters: i64,
    edition: Option<String>,
    part_number: Option<i32>,
    #[sqlx(skip)]
    video: Option<FileVideo>,
    #[sqlx(skip)]
    audio: Vec<FileAudio>,
    #[sqlx(skip)]
    subtitles: Vec<FileSubtitle>,
    #[serde(skip)]
    total: i64,
}

#[derive(Serialize, JsonSchema)]
struct FileVideo {
    codec: Option<String>,
    profile: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    /// `dolby_vision`, `hdr10_plus`, `hdr10` or `hlg`.
    hdr: Option<&'static str>,
    dolby_vision_profile: Option<i32>,
    bit_depth: Option<i32>,
    frame_rate: Option<f64>,
    bit_rate: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct FileAudio {
    codec: Option<String>,
    profile: Option<String>,
    atmos: bool,
    channels: Option<i32>,
    channel_layout: Option<String>,
    language: Option<String>,
    title: Option<String>,
    default: bool,
    /// Its title says so.
    commentary: bool,
    sample_rate: Option<i64>,
    bit_rate: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct FileSubtitle {
    codec: Option<String>,
    language: Option<String>,
    title: Option<String>,
    default: bool,
    forced: bool,
    hearing_impaired: bool,
    /// `embedded`, `sidecar` beside the file or a `download`.
    source: String,
}

#[derive(sqlx::FromRow)]
struct Stream {
    file_id: Uuid,
    stream_index: Option<i32>,
    kind: String,
    source: String,
    codec: Option<String>,
    language: Option<String>,
    title: Option<String>,
    channels: Option<i32>,
    width: Option<i32>,
    height: Option<i32>,
    bitrate_bps: Option<i64>,
    color_transfer: Option<String>,
    is_default: bool,
    is_forced: bool,
    hearing_impaired: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ItemFilesPage {
    limit: Option<i64>,
    offset: Option<i64>,
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/metadata/{id}/files",
        get_with(read, |op| {
            admin(op, "adminItemFiles")
                .summary("Describe the files of one title")
                .description("A series answers with its seasons, a season with its episodes and their files, everything else with its files.")
                .response::<200, Json<TitleFiles>>()
                .response::<404, Json<Problem>>()
        }),
    )
}

async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(page): Query<ItemFilesPage>,
) -> Result<Json<TitleFiles>> {
    let (kind, added): (String, crate::Timestamp) =
        sqlx::query_as("SELECT kind,added_at FROM entities WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    let (size, skip) = (limit(page.limit), offset(page.offset, None)?);
    let mut answer = TitleFiles {
        added: Some(added),
        ..TitleFiles::default()
    };
    match kind.as_str() {
        "series" => {
            answer.seasons = seasons(&pool, id).await?;
            answer.total = answer.seasons.len() as i64;
        }
        "season" => {
            answer.episodes = sqlx::query_as(
                "SELECT e.id,t.episode_number AS number,e.display_title AS title,count(*) OVER() AS total
                 FROM entities e JOIN tv_episodes t ON t.id=e.id WHERE e.parent_id=$1
                 ORDER BY t.episode_number,e.id LIMIT $2 OFFSET $3",
            )
            .bind(id)
            .bind(size)
            .bind(skip)
            .fetch_all(&pool)
            .await?;
            answer.total = answer.episodes.first().map_or(0, |episode| episode.total);
            let ids: Vec<Uuid> = answer.episodes.iter().map(|episode| episode.id).collect();
            for file in files(&pool, &ids, i64::MAX, 0).await? {
                if let Some(episode) = answer.episodes.iter_mut().find(|e| e.id == file.item_id) {
                    episode.files.push(file);
                }
            }
        }
        _ => {
            let ids: Vec<Uuid> = sqlx::query_scalar(
                "WITH RECURSIVE tree(id) AS (
                     SELECT $1::uuid
                     UNION ALL SELECT e.id FROM tree t JOIN entities e ON e.parent_id=t.id
                 ) SELECT id FROM tree",
            )
            .bind(id)
            .fetch_all(&pool)
            .await?;
            answer.files = files(&pool, &ids, size, skip).await?;
            answer.total = answer.files.first().map_or(0, |file| file.total);
        }
    }
    Ok(Json(answer))
}

async fn seasons(pool: &PgPool, series: Uuid) -> sqlx::Result<Vec<FilesOfSeason>> {
    sqlx::query_as(
        "SELECT e.id,s.season_number AS number,e.display_title AS title,
             n.episodes,n.episodes_with_file,x.files,x.size_bytes
         FROM entities e JOIN tv_seasons s ON s.id=e.id
         CROSS JOIN LATERAL (
             SELECT count(*) AS episodes,count(*) FILTER (WHERE EXISTS (
                 SELECT FROM entity_files ef JOIN library_files f ON f.id=ef.file_id
                 WHERE ef.entity_id=c.id AND f.class='primary')) AS episodes_with_file
             FROM entities c WHERE c.parent_id=e.id
         ) n
         CROSS JOIN LATERAL (
             SELECT count(*) AS files,coalesce(sum(f.size_bytes),0)::bigint AS size_bytes
             FROM library_files f WHERE f.class='primary' AND f.id IN (
                 SELECT ef.file_id FROM entities c JOIN entity_files ef ON ef.entity_id=c.id
                 WHERE c.parent_id=e.id)
         ) x
         WHERE e.parent_id=$1 ORDER BY s.season_number,e.id",
    )
    .bind(series)
    .fetch_all(pool)
    .await
}

async fn files(pool: &PgPool, items: &[Uuid], size: i64, skip: i64) -> Result<Vec<ItemFile>> {
    let mut files: Vec<ItemFile> = sqlx::query_as(
        "SELECT f.id AS file_id,ef.entity_id AS item_id,e.display_title AS title,f.path,
             p.path AS root,l.id AS library_id,l.name AS library,f.size_bytes,
             f.duration_ms::bigint AS duration_ms,f.container,f.modified_at,f.status AS state,
             f.last_error,ef.edition_label AS edition,ef.part_number,count(*) OVER() AS total
         FROM entity_files ef JOIN entities e ON e.id=ef.entity_id
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary'
         JOIN library_paths p ON p.id=f.library_path_id
         JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL
         LEFT JOIN entities g ON g.id=e.parent_id
         LEFT JOIN music_tracks t ON t.id=e.id LEFT JOIN tv_episodes ep ON ep.id=e.id
         WHERE ef.entity_id=ANY($1)
         ORDER BY g.year,g.display_title,g.id,t.disc_number,t.track_number,ep.episode_number,
             ef.part_number,f.path,f.id LIMIT $2 OFFSET $3",
    )
    .bind(items)
    .bind(size)
    .bind(skip)
    .fetch_all(pool)
    .await?;
    let ids: Vec<Uuid> = files.iter().map(|file| file.file_id).collect();
    let streams: Vec<Stream> = sqlx::query_as(
        "SELECT file_id,stream_index,kind,source,codec,language,title,channels,width,height,
             bitrate_bps,color_transfer,is_default,is_forced,
             coalesce(hearing_impaired,false) AS hearing_impaired
         FROM file_streams WHERE file_id=ANY($1)
         ORDER BY file_id,source<>'embedded',stream_index,external_path",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let details: Vec<(Uuid, i32, String, String)> = sqlx::query_as(
        "SELECT file_id,ordinal::int,key,value FROM library_files_details
         WHERE file_id=ANY($1) AND key IN ('probe_stream_profile','probe_stream_avg_frame_rate',
             'probe_stream_pix_fmt','probe_stream_bits_per_raw_sample','probe_stream_attached_pic',
             'probe_stream_channel_layout','probe_stream_sample_rate','probe_stream_dv_profile',
             'probe_stream_hdr10plus','probe_stream_codec_tag_string','probe_format_bit_rate',
             'probe_chapter_id')",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let mut chapters = HashMap::<Uuid, i64>::new();
    let mut facts = HashMap::<(Uuid, i32, &str), &str>::new();
    for (file, ordinal, key, value) in &details {
        if key == "probe_chapter_id" {
            *chapters.entry(*file).or_default() += 1;
        } else {
            facts.insert((*file, *ordinal, key.as_str()), value.as_str());
        }
    }
    for file in &mut files {
        describe(file, &streams, &facts);
        file.chapters = chapters.get(&file.file_id).copied().unwrap_or_default();
    }
    Ok(files)
}

fn describe(file: &mut ItemFile, streams: &[Stream], facts: &HashMap<(Uuid, i32, &str), &str>) {
    let id = file.file_id;
    let relative = std::mem::take(&mut file.path);
    let (folder, name) = relative.rsplit_once('/').unwrap_or(("", &relative));
    file.folder = folder.to_owned();
    file.name = name.to_owned();
    file.path = format!("{}/{relative}", file.root.trim_end_matches('/'));
    file.problem = file
        .last_error
        .as_deref()
        .map(|code| reason_text(code).to_owned());
    file.problem_code.clone_from(&file.last_error);
    file.bit_rate = facts
        .get(&(id, 0, "probe_format_bit_rate"))
        .and_then(|rate| rate.parse().ok())
        .or_else(|| {
            let ms = file.duration_ms.filter(|ms| *ms > 0)?;
            Some(file.size_bytes.saturating_mul(8000) / ms)
        });
    for stream in streams.iter().filter(|stream| stream.file_id == id) {
        let fact = |key| {
            let index = stream
                .stream_index
                .filter(|_| stream.source == "embedded")?;
            facts.get(&(id, index, key)).copied()
        };
        let text = |key| fact(key).map(str::to_owned);
        match stream.kind.as_str() {
            "video" if fact("probe_stream_attached_pic") != Some("true") => {
                let dolby = fact("probe_stream_dv_profile").and_then(|p| p.parse().ok());
                let tagged = fact("probe_stream_codec_tag_string")
                    .is_some_and(crate::library::probe::dolby_vision_tag);
                file.video.get_or_insert_with(|| FileVideo {
                    codec: stream.codec.clone(),
                    profile: text("probe_stream_profile"),
                    width: stream.width,
                    height: stream.height,
                    hdr: if dolby.is_some() || tagged {
                        Some("dolby_vision")
                    } else if fact("probe_stream_hdr10plus") == Some("true") {
                        Some("hdr10_plus")
                    } else {
                        match stream.color_transfer.as_deref() {
                            Some("smpte2084") => Some("hdr10"),
                            Some("arib-std-b67") => Some("hlg"),
                            _ => None,
                        }
                    },
                    dolby_vision_profile: dolby,
                    bit_depth: fact("probe_stream_bits_per_raw_sample")
                        .and_then(|bits| bits.parse().ok())
                        .filter(|bits| *bits > 0)
                        .or_else(|| fact("probe_stream_pix_fmt").map(depth)),
                    frame_rate: fact("probe_stream_avg_frame_rate").and_then(rate),
                    bit_rate: stream.bitrate_bps,
                });
            }
            "audio" => {
                let profile = text("probe_stream_profile");
                let title = stream.title.as_deref().unwrap_or_default().to_lowercase();
                file.audio.push(FileAudio {
                    atmos: title.contains("atmos")
                        || profile
                            .as_deref()
                            .is_some_and(|p| p.to_lowercase().contains("atmos")),
                    commentary: title.contains("commentary") || title.contains("コメンタリー"),
                    codec: stream.codec.clone(),
                    profile,
                    channels: stream.channels,
                    channel_layout: text("probe_stream_channel_layout"),
                    language: stream.language.clone(),
                    title: stream.title.clone(),
                    default: stream.is_default,
                    sample_rate: fact("probe_stream_sample_rate").and_then(|r| r.parse().ok()),
                    bit_rate: stream.bitrate_bps,
                });
            }
            "subtitle" => file.subtitles.push(FileSubtitle {
                codec: stream.codec.clone(),
                language: stream.language.clone(),
                title: stream.title.clone(),
                default: stream.is_default,
                forced: stream.is_forced,
                hearing_impaired: stream.hearing_impaired,
                source: stream.source.clone(),
            }),
            _ => {}
        }
    }
}

/// Bits of one colour sample, from the name of the pixel format.
fn depth(format: &str) -> i32 {
    let format = format.trim_end_matches("le").trim_end_matches("be");
    if format.ends_with("p10") || format.ends_with("p010") {
        10
    } else if format.ends_with("p12") {
        12
    } else {
        8
    }
}

/// FFprobe writes a frame rate as a fraction.
fn rate(fraction: &str) -> Option<f64> {
    let (count, over) = fraction.split_once('/')?;
    let (count, over): (f64, f64) = (count.parse().ok()?, over.parse().ok()?);
    (over > 0.0 && count > 0.0).then(|| (count / over * 1000.0).round() / 1000.0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn frame_rate_and_depth_from_probe_text() {
        assert_eq!(super::rate("24000/1001"), Some(23.976));
        assert_eq!(super::rate("0/0"), None);
        assert_eq!(super::depth("yuv420p10le"), 10);
        assert_eq!(super::depth("yuv420p"), 8);
    }
}
