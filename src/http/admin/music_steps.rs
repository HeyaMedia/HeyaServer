//! The songs behind a number on the page of Music analysis. The list only reads.

use super::*;
use crate::sonic::steps::{
    self,
    counts::{self, Song, Which},
};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/music-analysis/steps/{step}/songs",
        get_with(list, |op| {
            errors::<404>(admin(op, "adminMusicStepSongs"), &["not_found"])
                .summary("List the songs behind a number of a step of music analysis")
                .description(
                    "`step` is a `name` from `steps` of `GET /v1/admin/music-analysis`. The songs stand in a fixed order, not by name.",
                )
                .response::<200, Json<Songs>>()
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "MusicStepName")]
struct Named {
    step: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "MusicStepSongsPage")]
struct Page {
    /// `done` lists the songs with a result. The songs without one, such as a
    /// steady beat, are in `nothing`.
    state: Which,
    /// Only the songs of this library.
    library_id: Option<Uuid>,
    offset: Option<i64>,
    /// Defaults to 50. Maximum 200.
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MusicStepSongs")]
struct Songs {
    songs: Vec<Song>,
    /// There are songs behind the last one.
    more: bool,
}

async fn list(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Named { step }): Path<Named>,
    Query(page): Query<Page>,
) -> Result<Json<Songs>> {
    let step = steps::find(&step).ok_or_else(hidden)?;
    let (offset, limit) = (offset(page.offset, None)?, limit(page.limit));
    let range = (offset, limit + 1);
    let mut songs = counts::songs(&pool, step, page.state, page.library_id, range)
        .await
        .map_err(ApiError::unavailable)?;
    let more = songs.len() as i64 > limit;
    songs.truncate(limit as usize);
    Ok(Json(Songs { songs, more }))
}
