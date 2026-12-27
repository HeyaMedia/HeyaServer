//! Playlists as M3U files. Export names each file by its place in the library.
//! Import matches text against the catalog and never opens a path from the file.
use super::*;
use crate::http::openapi::text_media_type;
use axum::{extract::DefaultBodyLimit, http::header, response::IntoResponse};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use std::collections::HashMap;
use unicode_normalization::UnicodeNormalization;

/// The most entries a playlist holds.
const MAX_ENTRIES: usize = 500;
const MAX_UPLOAD: usize = 1024 * 1024;
/// Two lengths of one recording differ by at most this.
const LENGTH_SLACK_MS: i64 = 3_000;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/music/playlists/{id}/m3u8",
            get_with(export, |op| {
                protected(op)
                    .id("exportPlaylist")
                    .tag("Library")
                    .summary("Download a playlist of this account as an M3U8 file")
                    .response_with::<200, String, _>(|r| text_media_type(r, "audio/x-mpegurl"))
            }),
        )
        .api_route(
            "/v1/music/playlists/import",
            post_with(import, |op| {
                protected(op)
                    .id("importPlaylist")
                    .tag("Library")
                    .summary("Make a playlist from the text of an M3U or M3U8 file")
                    .response::<200, Json<Imported>>()
                    .response::<400, Json<Problem>>()
                    .response::<409, Json<Problem>>()
            }),
        )
        .layer(DefaultBodyLimit::max(MAX_UPLOAD))
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "PlaylistFilePath")]
struct PlaylistPath {
    /// The playlist ID, `playlist-<uuid>` or the bare UUID.
    id: String,
}

async fn granted(pool: &PgPool, user: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT a.library_id FROM library_access a JOIN libraries l ON l.id=a.library_id
         WHERE a.account_id=$1 AND l.removed_at IS NULL",
    )
    .bind(user)
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow)]
struct Exported {
    title: String,
    artist: Option<String>,
    duration_ms: Option<i64>,
    library_id: Uuid,
    root: String,
    path: String,
}

/// The folder a file name starts with. A library whose folders all sit in one
/// parent keeps the folder's own name, so two folders cannot share an entry.
/// No other part of a server path leaves the server.
fn place(roots: &[(Uuid, String)], library: Uuid, root: &str, path: &str) -> String {
    let mut parents = roots
        .iter()
        .filter(|(id, _)| *id == library)
        .map(|(_, root)| root.trim_end_matches('/').rsplit_once('/').map(|p| p.0));
    let first = parents.next().flatten();
    let mut others = parents.peekable();
    let siblings = others.peek().is_some() && others.all(|parent| parent == first);
    let folder = root.trim_end_matches('/').rsplit('/').next();
    match folder.filter(|folder| siblings && !folder.is_empty()) {
        Some(folder) => format!("{folder}/{path}"),
        None => path.to_owned(),
    }
}

/// One line of text in the file.
fn line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

/// The songs that the rules of a smart playlist pick now.
pub(in crate::http::client) async fn smart_songs(
    session: &Session,
    pool: &PgPool,
    libs: &[Uuid],
    id: String,
) -> Result<Vec<Uuid>, ApiError> {
    let list = Browse {
        list: Some(id),
        ..Browse::default()
    };
    ruled_songs(session, pool, libs, list).await
}

/// The songs that the rules in `f.rules`, or those of the list `f.list`, pick now.
pub(super) async fn ruled_songs(
    session: &Session,
    pool: &PgPool,
    libs: &[Uuid],
    mut f: Browse,
) -> Result<Vec<Uuid>, ApiError> {
    f.view = View::Smart;
    f.age = session.rights.age;
    let rules = SmartRules::of(pool, session.user, &f).await?;
    if rules.titles_only() {
        return Err(invalid());
    }
    f.copies = copies::Copies::load(pool, libs, &f).await?;
    let songs = rules.songs(pool, session.user, libs, &f).await?;
    Ok(songs
        .into_iter()
        .map(|(id, _)| id)
        .take(MAX_ENTRIES)
        .collect())
}

async fn export(
    session: Session,
    State(pool): State<PgPool>,
    Path(PlaylistPath { id }): Path<PlaylistPath>,
) -> Result<axum::response::Response, ApiError> {
    let user = session.user;
    let list = crate::http::profile::named_id(&id, "playlist").ok_or_else(hidden)?;
    let (name, smart): (String, bool) = sqlx::query_as(concat!(
        "SELECT l.name,l.rules IS NOT NULL FROM lists l
             WHERE l.id=$1 AND l.type='playlist' AND ",
        crate::rights::list_open!("$2")
    ))
    .bind(list)
    .bind(user)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(hidden)?;
    let libs = granted(&pool, user).await?;
    let tracks: Vec<Uuid> = if smart {
        smart_songs(&session, &pool, &libs, id).await?
    } else {
        sqlx::query_scalar("SELECT entity_id FROM list_items WHERE list_id=$1 ORDER BY position,id")
            .bind(list)
            .fetch_all(&pool)
            .await?
    };
    let rows: Vec<Exported> = sqlx::query_as(
        "SELECT t.display_title AS title,
            coalesce((SELECT string_agg(p.display_title,', ' ORDER BY c.position)
                      FROM music_credits c JOIN entities p ON p.id=c.artist_id
                      WHERE c.entity_id=t.id AND c.role='performer' AND c.record IS NOT NULL),
                     (SELECT value FROM library_files_details
                      WHERE file_id=file.id AND key='probe_music_tag_artist'
                      ORDER BY ordinal LIMIT 1),artist.display_title) AS artist,
            coalesce(t.duration_ms,file.duration_ms)::bigint AS duration_ms,
            t.library_id,root.path AS root,file.path
         FROM unnest($1::uuid[]) WITH ORDINALITY AS r(id,n)
         JOIN entities t ON t.id=r.id AND t.available AND t.kind='track' AND t.library_id=ANY($2)
         LEFT JOIN entities album ON album.id=t.parent_id
         LEFT JOIN entities artist ON artist.id=album.parent_id
         JOIN LATERAL (
            SELECT f.id,f.path,f.library_path_id,f.duration_ms FROM entity_files s
            JOIN library_files f ON f.id=s.file_id
            LEFT JOIN entity_progress p ON p.entity_id=s.entity_id AND p.account_id=$3
            WHERE s.entity_id=t.id AND f.status='ok'
            ORDER BY (f.id=p.preferred_file_id) DESC NULLS LAST,f.size_bytes DESC,f.id LIMIT 1
         ) file ON true
         JOIN library_paths root ON root.id=file.library_path_id
         ORDER BY r.n",
    )
    .bind(&tracks)
    .bind(&libs)
    .bind(user)
    .fetch_all(&pool)
    .await?;
    let roots: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT library_id,path FROM library_paths WHERE library_id=ANY($1)")
            .bind(&libs)
            .fetch_all(&pool)
            .await?;
    let mut text = format!("#EXTM3U\n#PLAYLIST:{}\n", line(&name));
    for row in rows {
        let seconds = row.duration_ms.map_or(-1, |ms| (ms + 500) / 1000);
        let title = match &row.artist {
            Some(artist) => format!("{artist} - {}", row.title),
            None => row.title.clone(),
        };
        let mut file = place(&roots, row.library_id, &row.root, &row.path);
        // A leading # would read as a comment.
        if file.starts_with('#') {
            file.insert_str(0, "./");
        }
        text.push_str(&format!(
            "#EXTINF:{seconds},{}\n{}\n",
            line(&title),
            line(&file)
        ));
    }
    let download = format!(
        "attachment; filename=\"playlist.m3u8\"; filename*=UTF-8''{}.m3u8",
        utf8_percent_encode(&name, NON_ALPHANUMERIC)
    );
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "audio/x-mpegurl; charset=utf-8".to_owned(),
            ),
            (header::CONTENT_DISPOSITION, download),
        ],
        text,
    )
        .into_response())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Upload {
    /// One ID for each import. A retry with the same ID makes no second playlist.
    op_id: Uuid,
    /// The new playlist's name.
    name: String,
    /// The text of the file.
    content: String,
}

#[derive(Serialize, JsonSchema)]
struct Imported {
    /// The new playlist. Null when no entry matched.
    playlist_id: Option<String>,
    entries: usize,
    matched_by_path: usize,
    matched_by_tags: usize,
    unmatched: Vec<Unmatched>,
}

/// An entry in the uploader's own words.
#[derive(Serialize, JsonSchema)]
struct Unmatched {
    /// The line of the file that holds the path.
    line: usize,
    path: String,
    /// The text after the comma of `#EXTINF`.
    title: Option<String>,
    seconds: Option<i64>,
}

struct Wanted {
    entry: Unmatched,
    /// The path's folders and file name, folded for comparison.
    parts: Vec<String>,
}

fn fold(text: &str) -> String {
    text.nfc().collect::<String>().to_lowercase()
}

fn parts(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|part| !matches!(*part, "" | "." | ".."))
        .map(fold)
        .collect()
}

fn parse(content: &str) -> Result<Vec<Wanted>, ApiError> {
    let mut wanted = Vec::new();
    let mut info: Option<(Option<i64>, String)> = None;
    for (number, raw) in content.trim_start_matches('\u{feff}').lines().enumerate() {
        let text = raw.trim();
        if let Some(rest) = text.strip_prefix("#EXTINF:") {
            let (length, title) = rest.split_once(',').unwrap_or((rest, ""));
            let seconds = length
                .split_whitespace()
                .next()
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| (0.0..1_000_000.0).contains(value))
                .map(|value| value.round() as i64);
            info = Some((seconds, title.trim().to_owned()));
            continue;
        }
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        if wanted.len() == MAX_ENTRIES {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "too_many_entries"));
        }
        let local = match text.strip_prefix("file://") {
            Some(url) => percent_decode_str(url).decode_utf8_lossy().into_owned(),
            None => text.to_owned(),
        };
        let local = local.replace('\\', "/");
        let (seconds, title) = info.take().unzip();
        wanted.push(Wanted {
            parts: if local.contains("://") {
                Vec::new()
            } else {
                parts(&local)
            },
            entry: Unmatched {
                line: number + 1,
                path: text.to_owned(),
                title: title.filter(|title| !title.is_empty()),
                seconds: seconds.flatten(),
            },
        });
    }
    Ok(wanted)
}

/// The one track whose file path ends the way the entry does. A folder must
/// agree as well as the file name, unless the entry names only a file.
async fn by_path(
    pool: &PgPool,
    libs: &[Uuid],
    wanted: &[Wanted],
) -> Result<Vec<Option<Uuid>>, ApiError> {
    let names: Vec<&str> = wanted
        .iter()
        .filter_map(|w| w.parts.last().map(String::as_str))
        .collect();
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT t.id,root.path,f.path FROM entities t
         JOIN entity_files s ON s.entity_id=t.id
         JOIN library_files f ON f.id=s.file_id AND f.status='ok'
         JOIN library_paths root ON root.id=f.library_path_id
         WHERE t.kind='track' AND t.available AND t.library_id=ANY($1)
           AND lower(normalize(regexp_replace(f.path,'^.*/',''),NFC))=ANY($2)
         ORDER BY t.id",
    )
    .bind(libs)
    .bind(&names)
    .fetch_all(pool)
    .await?;
    let mut files: HashMap<String, Vec<(Uuid, Vec<String>)>> = HashMap::new();
    for (track, root, path) in rows {
        let full = parts(&format!("{root}/{path}"));
        if let Some(name) = full.last() {
            files.entry(name.clone()).or_default().push((track, full));
        }
    }
    Ok(wanted
        .iter()
        .map(|w| {
            let mut best = (0, None, false);
            for (track, full) in files.get(w.parts.last()?)? {
                let shared = w
                    .parts
                    .iter()
                    .rev()
                    .zip(full.iter().rev())
                    .take_while(|(a, b)| a == b)
                    .count();
                if shared < w.parts.len().min(2) {
                    continue;
                }
                if shared > best.0 {
                    best = (shared, Some(*track), false);
                } else if shared == best.0 && best.1 != Some(*track) {
                    best.2 = true;
                }
            }
            best.1.filter(|_| !best.2)
        })
        .collect())
}

#[derive(sqlx::FromRow)]
struct Candidate {
    id: Uuid,
    title: String,
    artists: Vec<String>,
    duration_ms: Option<i64>,
}

/// Every reading of `Artist - Title`, then the whole text as a title.
fn readings(text: &str) -> Vec<(Option<String>, String)> {
    let mut readings: Vec<_> = text
        .match_indices(" - ")
        .map(|(at, dash)| {
            (
                Some(fold(text[..at].trim())),
                fold(text[at + dash.len()..].trim()),
            )
        })
        .collect();
    readings.push((None, fold(text)));
    readings
}

/// The track with the entry's artist, title and length. Without an artist, the
/// length must agree and only one track may fit.
fn pick(candidates: &[Candidate], title: &str, seconds: Option<i64>) -> Option<Uuid> {
    let off = |c: &Candidate| Some((c.duration_ms? - seconds? * 1000).abs());
    for (artist, name) in readings(title) {
        let fits: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| c.title == name)
            .filter(|c| off(c).is_none_or(|ms| ms <= LENGTH_SLACK_MS))
            .filter(|c| match &artist {
                Some(artist) => c.artists.contains(artist),
                None => off(c).is_some(),
            })
            .collect();
        if artist.is_none() && fits.len() > 1 {
            return None;
        }
        // A known length beats an unknown one.
        if let Some(best) = fits
            .into_iter()
            .min_by_key(|c| (off(c).unwrap_or(i64::MAX), c.id))
        {
            return Some(best.id);
        }
    }
    None
}

async fn candidates(
    pool: &PgPool,
    libs: &[Uuid],
    titles: &[String],
) -> sqlx::Result<Vec<Candidate>> {
    sqlx::query_as(
        "SELECT t.id,t.display_title AS title,
            array_remove(array[artist.display_title],NULL) || ARRAY(
                SELECT d.value FROM entity_files s
                JOIN library_files_details d ON d.file_id=s.file_id
                    AND d.key IN ('probe_music_tag_artist','probe_music_tag_albumartist')
                WHERE s.entity_id=t.id) AS artists,
            t.duration_ms::bigint AS duration_ms
         FROM entities t
         LEFT JOIN entities album ON album.id=t.parent_id
         LEFT JOIN entities artist ON artist.id=album.parent_id
         WHERE t.kind='track' AND t.available AND t.library_id=ANY($1)
           AND lower(normalize(t.display_title,NFC))=ANY($2)
           AND EXISTS(SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
               WHERE s.entity_id=t.id AND f.status='ok')",
    )
    .bind(libs)
    .bind(titles)
    .fetch_all(pool)
    .await
}

async fn import(
    session: Session,
    State(pool): State<PgPool>,
    Json(upload): Json<Upload>,
) -> Result<axum::response::Response, ApiError> {
    let user = session.user;
    let wanted = parse(&upload.content)?;
    if wanted.is_empty() {
        return Err(invalid());
    }
    let libs = granted(&pool, user).await?;
    let paths = by_path(&pool, &libs, &wanted).await?;
    let titles: Vec<String> = wanted
        .iter()
        .zip(&paths)
        .filter(|(_, found)| found.is_none())
        .filter_map(|(w, _)| w.entry.title.as_deref())
        .flat_map(|title| readings(title).into_iter().map(|(_, name)| name))
        .collect();
    let mut found = candidates(&pool, &libs, &titles).await?;
    for candidate in &mut found {
        candidate.title = fold(&candidate.title);
        for artist in &mut candidate.artists {
            *artist = fold(artist);
        }
    }
    let entries = wanted.len();
    let (mut matched_by_path, mut matched_by_tags) = (0, 0);
    let mut tracks = Vec::new();
    let mut unmatched = Vec::new();
    for (w, path) in wanted.into_iter().zip(paths) {
        if let Some(id) = path {
            matched_by_path += 1;
            tracks.push(id);
        } else if let Some(id) = w
            .entry
            .title
            .as_deref()
            .and_then(|title| pick(&found, title, w.entry.seconds))
        {
            matched_by_tags += 1;
            tracks.push(id);
        } else {
            unmatched.push(w.entry);
        }
    }
    let mut playlist_id = None;
    if !tracks.is_empty() {
        let made =
            crate::http::profile::create_playlist(&pool, user, upload.op_id, upload.name, &tracks)
                .await?;
        if !made.status().is_success() {
            return Ok(made);
        }
        playlist_id = Some(format!("playlist-{}", upload.op_id));
    }
    Ok(Json(Imported {
        playlist_id,
        entries,
        matched_by_path,
        matched_by_tags,
        unmatched,
    })
    .into_response())
}
