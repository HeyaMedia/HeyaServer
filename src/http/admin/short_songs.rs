//! The songs whose file is much shorter than the matched record. The list only
//! reads. Hiding a song is remembered for its file version.

use super::*;
use crate::library::short_songs::{self, Candidate, Group};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/libraries/{id}/short-songs",
            get_with(list, |op| {
                errors::<404>(admin(op, "adminShortSongs"), &["not_found"])
                    .summary("List songs whose file is much shorter than the matched record")
                    .response::<200, Json<ShortSongs>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/short-songs/{file_id}/hidden",
            put_with(hide, |op| {
                errors::<404>(admin(op, "adminHideShortSong"), &["not_found"])
                    .summary("Hide a short song until its file is replaced")
                    .response::<204, ()>()
            })
            .delete_with(show, |op| {
                errors::<404>(admin(op, "adminShowShortSong"), &["not_found"])
                    .summary("Show a hidden short song again")
                    .response::<204, ()>()
            }),
        )
}

#[derive(Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ShortSongGroup {
    EndsEarly,
    Shorter,
    /// The end of the file has not been read yet.
    Unchecked,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Query_ {
    group: Option<ShortSongGroup>,
    /// Include hidden songs.
    hidden: Option<bool>,
    offset: Option<i64>,
    /// Defaults to 50. Maximum 200.
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct ShortSong {
    /// The song.
    id: Uuid,
    title: String,
    artist: String,
    album: String,
    album_id: Uuid,
    /// Null while the end of the file has not been read.
    #[schemars(extend("enum" = ["ends_early", "shorter", null]))]
    group: Option<&'static str>,
    /// Length of the file.
    duration_ms: i64,
    record_length_ms: i64,
    library_path_id: Uuid,
    path: String,
    file_id: Uuid,
    hidden: bool,
}

/// Songs that are not hidden, by group, and the hidden songs.
#[derive(Default, Serialize, JsonSchema)]
struct ShortSongCounts {
    ends_early: usize,
    shorter: usize,
    unchecked: usize,
    hidden: usize,
}

#[derive(Serialize, JsonSchema)]
struct ShortSongs {
    /// Songs that pass the filter, before paging.
    total: usize,
    counts: ShortSongCounts,
    songs: Vec<ShortSong>,
}

async fn music(pool: &PgPool, id: Uuid) -> Result<()> {
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM libraries WHERE id=$1 AND removed_at IS NULL)",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    if found { Ok(()) } else { Err(hidden()) }
}

async fn list(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<Query_>,
) -> Result<Json<ShortSongs>> {
    music(&pool, id).await?;
    let skip = offset(query.offset, None)? as usize;
    let mut counts = ShortSongCounts::default();
    let mut rows = Vec::new();
    for row in short_songs::candidates(&pool, Some(id), None).await? {
        let group = match row.group() {
            Some(Group::EndsEarly) => ShortSongGroup::EndsEarly,
            Some(Group::Shorter) => ShortSongGroup::Shorter,
            None => ShortSongGroup::Unchecked,
        };
        if row.hidden {
            counts.hidden += 1;
        } else {
            match group {
                ShortSongGroup::EndsEarly => counts.ends_early += 1,
                ShortSongGroup::Shorter => counts.shorter += 1,
                ShortSongGroup::Unchecked => counts.unchecked += 1,
            }
        }
        if (!row.hidden || query.hidden == Some(true))
            && query.group.is_none_or(|wanted| wanted == group)
        {
            rows.push(row);
        }
    }
    Ok(Json(ShortSongs {
        total: rows.len(),
        counts,
        songs: rows
            .into_iter()
            .skip(skip)
            .take(limit(query.limit) as usize)
            .map(song)
            .collect(),
    }))
}

fn song(row: Candidate) -> ShortSong {
    ShortSong {
        group: row.group().map(|group| match group {
            Group::EndsEarly => "ends_early",
            Group::Shorter => "shorter",
        }),
        id: row.id,
        title: row.title,
        artist: row.artist,
        album: row.album,
        album_id: row.album_id,
        duration_ms: row.duration_ms,
        record_length_ms: row.record_length_ms,
        library_path_id: row.library_path_id,
        path: row.path,
        file_id: row.file_id,
        hidden: row.hidden,
    }
}

#[derive(Deserialize, JsonSchema)]
struct SongFile {
    id: Uuid,
    file_id: Uuid,
}

async fn hide(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(target): Path<SongFile>,
) -> Result<StatusCode> {
    set_hidden(&pool, &actor, target, true).await
}

async fn show(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(target): Path<SongFile>,
) -> Result<StatusCode> {
    set_hidden(&pool, &actor, target, false).await
}

async fn set_hidden(
    pool: &PgPool,
    actor: &Admin,
    target: SongFile,
    hide: bool,
) -> Result<StatusCode> {
    music(pool, target.id).await?;
    let mut tx = pool.begin().await?;
    let stamp: String = sqlx::query_scalar(
        "SELECT f.content_stamp FROM library_files f JOIN libraries l ON l.id=f.library_id
         WHERE f.id=$1 AND f.library_id=$2 AND l.kind='music' AND f.class='primary' FOR UPDATE OF f",
    )
    .bind(target.file_id)
    .bind(target.id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(hidden)?;
    let sql = if hide {
        "INSERT INTO library_files_details(file_id,key,ordinal,value) VALUES($1,$2,0,$3)
         ON CONFLICT(file_id,key,ordinal) DO UPDATE SET value=excluded.value
         WHERE library_files_details.value<>excluded.value"
    } else {
        "DELETE FROM library_files_details WHERE file_id=$1 AND key=$2 AND $3::text IS NOT NULL"
    };
    let changed = sqlx::query(sql)
        .bind(target.file_id)
        .bind(short_songs::HIDDEN)
        .bind(stamp)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if changed != 0 {
        let action = if hide {
            "library.short_song_hidden"
        } else {
            "library.short_song_shown"
        };
        audit(&mut tx, actor, action, target.file_id).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
