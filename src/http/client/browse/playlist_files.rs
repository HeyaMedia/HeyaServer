//! Playlists as M3U files. Export names each file by its place in the library.
use super::*;
use crate::http::openapi::text_media_type;
use axum::{http::header, response::IntoResponse};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

/// The most entries a playlist holds.
const MAX_ENTRIES: usize = 500;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/music/playlists/{id}/m3u8",
        get_with(export, |op| {
            protected(op)
                .id("exportPlaylist")
                .tag("Library")
                .summary("Download a playlist of this account as an M3U8 file")
                .response_with::<200, String, _>(|r| text_media_type(r, "audio/x-mpegurl"))
        }),
    )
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
             WHERE l.origin='saved' AND l.id=$1 AND l.type='playlist' AND ",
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
        sqlx::query_scalar("SELECT entity_id FROM list_items WHERE origin='saved' AND list_id=$1 ORDER BY position,id")
            .bind(list)
            .fetch_all(&pool)
            .await?
    };
    let rows: Vec<Exported> = sqlx::query_as(
        "SELECT t.display_title AS title,
            coalesce((SELECT string_agg(p.display_title,', ' ORDER BY c.position)
                      FROM item_credits c JOIN entities p ON c.credit_type='artist' AND p.id=c.artist_id
                      WHERE c.entity_id=t.id AND c.role='performer' AND c.record IS NOT NULL),
                     (SELECT value FROM file_details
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
            LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.entity_id=s.entity_id AND p.account_id=$3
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
