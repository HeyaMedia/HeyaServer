//! Move unwanted files into the trash of their library folder and back. Each
//! removal is shown first. So is what an administrator deletes from the trash
//! for good.

use super::*;
use crate::library::{
    trash::{self, Blocked, Deleted, Lying, Outcome, Planned, Removal, Title},
    volume::paths,
};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/trash",
            get_with(list, |op| {
                admin(op, "adminTrash")
                    .summary("List the removals that can be put back")
                    .response_with::<200, Json<Vec<Removal>>, _>(total_header)
            })
            .post_with(remove, |op| {
                let op = admin(op, "adminTrashFiles")
                    .summary("Move files into the trash of their library folder")
                    .description(
                        "Needs the count and size that the preview gave. The files move to \
                         `.heya-trash` in their library folder, their titles leave the library, \
                         and plays, marks and playlists stay. Heya never deletes them there by itself.",
                    );
                errors::<409>(op, &["list_changed", "scan_active", "trash_unavailable"])
                    .response::<200, Json<Outcome>>()
            }),
        )
        .api_route(
            "/v1/admin/trash/preview",
            post_with(preview, |op| {
                admin(op, "adminPreviewTrash")
                    .summary("Show what a removal would move, and who uses it")
                    .description("Changes nothing.")
                    .response::<200, Json<Preview>>()
            }),
        )
        .api_route(
            "/v1/admin/trash/delete/preview",
            post_with(preview_delete, |op| {
                admin(op, "adminPreviewTrashDelete")
                    .summary("Show what would be deleted from the trash for good")
                    .description("Changes nothing.")
                    .response::<200, Json<DeletePreview>>()
            }),
        )
        .api_route(
            "/v1/admin/trash/delete",
            post_with(delete, |op| {
                let op = admin(op, "adminDeleteTrash")
                    .summary("Delete the files of removals from the trash for good")
                    .description(
                        "This cannot be undone. Needs the removals, the count and the size that \
                         the preview gave. A file that was changed in the trash stays there and \
                         is reported.",
                    );
                errors::<409>(op, &["list_changed", "scan_active", "trash_unavailable"])
                    .response::<200, Json<Deleted>>()
            }),
        )
        .api_route(
            "/v1/admin/trash/{id}/restore",
            post_with(restore, |op| {
                let op = errors::<404>(admin(op, "adminRestoreFiles"), &["not_found"])
                    .summary("Move the files of a removal back to where they were");
                errors::<409>(op, &["scan_active", "trash_unavailable"])
                    .description("A file whose place is taken stays in the trash and is reported.")
                    .response::<200, Json<Outcome>>()
            }),
        )
}

fn failed(error: anyhow::Error) -> ApiError {
    match error.downcast::<paths::Conflict>() {
        Ok(error) => conflict(error.code()),
        Err(error) => ApiError::unavailable(error),
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Chosen {
    /// Songs, albums, artists, films, episodes, seasons or series. All their
    /// files are meant.
    #[serde(default)]
    #[schemars(length(max = 1000))]
    items: Vec<Uuid>,
    /// Single media files.
    #[serde(default)]
    #[schemars(length(max = 5000))]
    files: Vec<Uuid>,
}

impl Chosen {
    async fn plan(&self, pool: &PgPool) -> Result<Vec<Planned>> {
        let some = !self.items.is_empty() || !self.files.is_empty();
        if !some || self.items.len() > 1000 || self.files.len() > trash::MOST {
            return Err(invalid());
        }
        let files = trash::plan(pool, &self.items, &self.files)
            .await
            .map_err(failed)?;
        if files.len() > trash::MOST {
            return Err(invalid());
        }
        Ok(files)
    }
}

#[derive(Serialize, JsonSchema)]
struct TrashFile {
    id: Uuid,
    library_path_id: Uuid,
    /// Within the library folder.
    path: String,
    /// `primary`, `extra`, `sidecar` or `artwork`.
    class: String,
    size_bytes: i64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "TrashPreview")]
struct Preview {
    count: i64,
    size_bytes: i64,
    /// Every file that would move, with the subtitles, pictures and details
    /// that go along.
    files: Vec<TrashFile>,
    titles: Vec<Title>,
    /// Library folders where nothing can be moved now. Then a removal of these
    /// files is refused.
    blocked: Vec<Blocked>,
    /// The folder in each library folder that would hold them.
    folder: &'static str,
    /// After so many days the list calls the removal old. Nothing is deleted by
    /// itself.
    days: i32,
}

fn sums(files: &[Planned]) -> (i64, i64) {
    let bytes = files.iter().map(|file| file.size_bytes).sum();
    (files.len() as i64, bytes)
}

async fn preview(
    _: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<Chosen>,
) -> Result<Json<Preview>> {
    let files = input.plan(&pool).await?;
    let (count, size_bytes) = sums(&files);
    let titles = trash::titles(&pool, &files).await.map_err(failed)?;
    let (_, blocked) = trash::folders(&pool, &files).await.map_err(failed)?;
    let files = files.into_iter().map(|file| TrashFile {
        id: file.id,
        library_path_id: file.library_path_id,
        path: file.path,
        class: file.class,
        size_bytes: file.size_bytes,
    });
    Ok(Json(Preview {
        count,
        size_bytes,
        files: files.collect(),
        titles,
        blocked,
        folder: trash::FOLDER,
        days: trash::DAYS,
    }))
}

#[derive(Deserialize, JsonSchema)]
struct Confirmed {
    #[serde(flatten)]
    chosen: Chosen,
    /// The numbers of the preview. Others mean that the files have changed.
    count: i64,
    size_bytes: i64,
}

async fn remove(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<Confirmed>,
) -> Result<Json<Outcome>> {
    let files = input.chosen.plan(&pool).await?;
    if files.is_empty() || sums(&files) != (input.count, input.size_bytes) {
        return Err(conflict("list_changed"));
    }
    if crate::runtime::development() {
        return Err(conflict("trash_unavailable"));
    }
    let (folders, blocked) = trash::folders(&pool, &files).await.map_err(failed)?;
    if !blocked.is_empty() {
        return Err(conflict("trash_unavailable"));
    }
    let outcome = trash::remove(&pool, actor.0.user, files, &folders)
        .await
        .map_err(failed)?;
    Ok(Json(outcome))
}

async fn restore(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Outcome>> {
    if crate::runtime::development() {
        return Err(conflict("trash_unavailable"));
    }
    let outcome = trash::restore(&pool, actor.0.user, id)
        .await
        .map_err(failed)?;
    outcome
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeleteChoice {
    /// Removals of the list. Leave it out when you give `older_than_days`.
    #[serde(default)]
    #[schemars(length(max = 1000))]
    removals: Vec<Uuid>,
    /// Every removal from before so many days.
    #[schemars(range(min = 1, max = 3650))]
    older_than_days: Option<i32>,
}

#[derive(Serialize, JsonSchema)]
struct TrashedFile {
    removal_id: Uuid,
    library_path_id: Uuid,
    /// The old path within the library folder.
    path: String,
    size_bytes: i64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "TrashDeletePreview")]
struct DeletePreview {
    /// The removals that are meant. The deletion needs them.
    removals: Vec<Uuid>,
    count: i64,
    size_bytes: i64,
    files: Vec<TrashedFile>,
}

fn lying_sums(files: &[Lying]) -> (i64, i64) {
    let bytes = files.iter().map(|file| file.size_bytes).sum();
    (files.len() as i64, bytes)
}

async fn preview_delete(
    _: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<DeleteChoice>,
) -> Result<Json<DeletePreview>> {
    let days_fit = input
        .older_than_days
        .is_none_or(|days| (1..=3650).contains(&days));
    let one = input.removals.is_empty() == input.older_than_days.is_some();
    if !one || !days_fit || input.removals.len() > 1000 {
        return Err(invalid());
    }
    let files = trash::lying(&pool, &input.removals, input.older_than_days)
        .await
        .map_err(failed)?;
    let (count, size_bytes) = lying_sums(&files);
    // The files come in the order of their removals.
    let mut removals: Vec<Uuid> = files.iter().map(|file| file.removal_id).collect();
    removals.dedup();
    let files = files.into_iter().map(|file| TrashedFile {
        removal_id: file.removal_id,
        library_path_id: file.library_path_id,
        path: file.path,
        size_bytes: file.size_bytes,
    });
    Ok(Json(DeletePreview {
        removals,
        count,
        size_bytes,
        files: files.collect(),
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeleteConfirmed {
    #[schemars(length(min = 1))]
    removals: Vec<Uuid>,
    /// The numbers of the preview. Others mean that the files have changed.
    count: i64,
    size_bytes: i64,
}

async fn delete(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<DeleteConfirmed>,
) -> Result<Json<Deleted>> {
    let files = trash::lying(&pool, &input.removals, None)
        .await
        .map_err(failed)?;
    if files.is_empty() || lying_sums(&files) != (input.count, input.size_bytes) {
        return Err(conflict("list_changed"));
    }
    if crate::runtime::development() {
        return Err(conflict("trash_unavailable"));
    }
    let deleted = trash::delete(&pool, actor.0.user, files)
        .await
        .map_err(failed)?;
    Ok(Json(deleted))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Page {
    offset: Option<i64>,
    /// Defaults to 50. Maximum 200.
    limit: Option<i64>,
}

async fn list(
    _: Admin,
    State(pool): State<PgPool>,
    Query(page_): Query<Page>,
) -> Result<List<Removal>> {
    let (limit, offset) = (page_.limit.unwrap_or(50), page_.offset.unwrap_or(0));
    if !(1..=200).contains(&limit) || offset < 0 {
        return Err(invalid());
    }
    let (rows, total) = trash::list(&pool, limit, offset).await?;
    Ok(page(rows, Some(total)))
}
