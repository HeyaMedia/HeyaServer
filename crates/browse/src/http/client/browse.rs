//! Server-owned shelves. Only hydrate the selected IDs and their ancestors.
//! The client can navigate the entire library without downloading the index.

use super::*;
use crate::http::bulk;
use crate::rights::age_open;
use ::server::http::client::browse::{
    copies, dashboard, home, media, playlist_files, recommend, smart,
};
use ::server::http::client::browse::{facets::*, listing::*, page::*, request::*, titles::*};
use ::server::visible;
use sqlx::QueryBuilder;
use std::collections::{BTreeMap, HashSet};

mod dashboard_page;
mod home_page;
mod listing;
mod media_page;
mod plays;
pub mod queue;
pub mod search;
mod sections;
mod smart_view;
mod start;
mod stats;
mod walk;

/// The HTTP views fill the same page that the queue and search queries use.
#[derive(Default)]
struct Screen(Page);

impl std::ops::Deref for Screen {
    type Target = Page;

    fn deref(&self) -> &Page {
        &self.0
    }
}

impl std::ops::DerefMut for Screen {
    fn deref_mut(&mut self) -> &mut Page {
        &mut self.0
    }
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(playlist_files::routes())
        .merge(plays::routes())
        .api_route(
            "/v1/items/{id}/continue",
            put_with(set_continue, |op| {
                protected(op)
                    .id("setContinueVisibility")
                    .tag("Playback")
                    .summary("Hide or restore a saved position on this account’s Continue shelf")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/profile/stats",
            get_with(stats::read, |op| {
                protected(op)
                    .id("playStats")
                    .tag("Profile")
                    .summary("Summarize what the current account played")
                    .response::<200, Json<stats::Stats>>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/search/start",
            get_with(start::read, |op| {
                protected(op)
                    .id("searchStart")
                    .tag("Library")
                    .summary("Read what the empty search page shows")
                    .response::<200, Json<start::Start>>()
            }),
        )
        .api_route(
            "/v1/browse/revision",
            get_with(revision, |op| {
                protected(op)
                    .id("browseRevision")
                    .tag("Library")
                    .summary("Check this account’s visible library revision")
                    .response::<200, Json<Revision>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/watched",
            put_with(watched, |op| {
                protected(op)
                    .id("markWatched")
                    .tag("Library")
                    .summary("Set completion on a video, audiobook or audiobook chapter")
                    .response::<200, Json<progress::WatchedItem>>()
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/items/{id}/watched/undo",
            post_with(bulk::undo_catalog, |op| {
                protected(op)
                    .id("undoWatched")
                    .tag("Library")
                    .summary("Restore watched states that have not changed since the edit")
                    .response::<200, Json<bulk::Restored>>()
            }),
        )
        .api_route(
            "/v1/browse",
            get_with(browse, |op| {
                protected(op)
                    .id("browse")
                    .tag("Library")
                    .summary(
                        "Read the signed-in dashboard, a library page, search results or a title",
                    )
                    .response::<200, Json<BrowseResponse>>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/browse/resolve",
            post_with(resolve, |op| {
                protected(op)
                    .id("resolveItems")
                    .tag("Library")
                    .summary(
                        "Hydrate up to 100 granted queue or list items, including their parents",
                    )
                    .response::<200, Json<Page>>()
                    .response::<400, Json<Problem>>()
            }),
        )
}

/// What `GET /v1/browse` answers to this question, for the tools.
pub(crate) async fn page_of(
    session: &Session,
    pool: &PgPool,
    question: Value,
) -> Result<Value, ApiError> {
    let question = serde_json::from_value(question).map_err(|_| invalid())?;
    let Json(page) = browse(session.clone(), State(pool.clone()), Query(question)).await?;
    serde_json::to_value(page).map_err(ApiError::unavailable)
}

/// What `GET /v1/profile/stats` answers to this question, for the tools.
pub(crate) async fn stats_of(
    session: &Session,
    pool: &PgPool,
    question: Value,
) -> Result<Value, ApiError> {
    let question = serde_json::from_value(question).map_err(|_| invalid())?;
    let Json(stats) = stats::read(session.clone(), State(pool.clone()), Query(question)).await?;
    serde_json::to_value(stats).map_err(ApiError::unavailable)
}

async fn browse(
    session: Session,
    State(pool): State<PgPool>,
    Query(f): Query<Browse>,
) -> Result<Json<BrowseResponse>, ApiError> {
    if f.q.len() > 256
        || f.offset > 10_000_000
        || f.genre.as_ref().is_some_and(|v| v.len() > 256)
        || f.keyword.as_ref().is_some_and(|v| v.len() > 256)
        || (f.after.is_some()
            && (f.offset != 0 || !matches!(f.view, View::Library | View::Saved | View::Search)))
        || (f.filters.is_some() && !matches!(f.view, View::Library | View::Saved))
        || (f.sound_filtered()
            && !(f.group.as_deref() == Some("songs")
                && matches!(f.view, View::Library | View::Shuffle)))
        || !f.sound_valid()
    {
        return Err(invalid());
    }
    let user = session.user;
    let may_see_activity = session.rights.permissions.may_see_activity;
    let age = session.rights.age;
    let mut page = Screen::default();
    let allowed: Vec<Uuid> = if matches!(f.view, View::Dashboard) {
        page.revision = Some(fingerprint(&pool, user).await?);
        page.libraries = dashboard::libraries(&pool, user, &f, age).await?;
        page.libraries.iter().map(|l| l.id).collect()
    } else if matches!(f.view, View::Home) {
        page.revision = Some(fingerprint(&pool, user).await?);
        // Only the outline and the whole page show how many titles a library
        // has. The other parts are asked many at once and need their names.
        let counted = f.section.is_none() && f.part.as_deref().is_none_or(|p| p == "outline");
        page.libraries = if counted {
            libraries(session, State(pool.clone())).await?.0
        } else {
            named_libraries(&pool, user).await?
        };
        page.libraries.iter().map(|l| l.id).collect()
    } else {
        sqlx::query_scalar(
            "SELECT a.library_id FROM library_access a JOIN libraries l ON l.id=a.library_id
             WHERE a.account_id=$1 AND l.removed_at IS NULL",
        )
        .bind(user)
        .fetch_all(&pool)
        .await?
    };
    let libs = if let Some(id) = f.library_id {
        if !allowed.contains(&id) {
            return Err(hidden());
        }
        vec![id]
    } else {
        allowed
    };
    let mut f = f;
    f.age = age;
    // An open page of a person who was joined into another keeps working.
    if matches!(f.view, View::Person)
        && let Some(id) = f.person.as_deref().and_then(|id| Uuid::parse_str(id).ok())
    {
        f.person = Some(crate::http::people::kept(&pool, id).await?.to_string());
    }
    // The rules say which copies to merge.
    if matches!(f.view, View::Smart) {
        let rules = smart::SmartRules::of(&pool, user, &f).await?;
        if let Some(group) = rules.group() {
            f.group = Some(group.into());
        }
        page.smart = Some(rules);
    }
    if matches!(f.view, View::Home)
        && f.section.is_none()
        && home::only_video(&pool, user, f.part.as_deref()).await?
    {
        f.group = Some("video".into());
    }
    // What nobody has started tells what others have started.
    if matches!(f.view, View::Shuffle)
        && f.filter.as_deref() == Some("unwatched_everyone")
        && !may_see_activity
    {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "activity_not_allowed"));
    }
    f.copies = copies::Copies::load(&pool, &libs, &f).await?;
    let mut links = None;
    match f.view {
        View::Facets => {
            let facets = facet_page(&pool, user, &libs, &f).await?;
            check_grants(&pool, user, &libs).await?;
            return Ok(Json(BrowseResponse::Facets(facets)));
        }
        View::Home if f.section.is_some() => page.home_section(&pool, user, &libs, &f).await?,
        View::Home => {
            let part = f.part.as_deref();
            let (pinned, ()) = tokio::try_join!(
                home::pinned_lists(&pool, user, &libs, &f.copies, part),
                page.home(&pool, user, &libs, &f.copies, part),
            )?;
            page.put_pinned(pinned);
        }
        View::Dashboard if f.section.is_some() => {
            page.dashboard_section(&pool, user, &libs, &f).await?
        }
        View::Dashboard => page.dashboard(&pool, user, &libs, &f).await?,
        View::Shuffle
            if matches!(
                f.filter.as_deref(),
                Some("unwatched" | "unwatched_everyone")
            ) =>
        {
            page.put(
                "results",
                dashboard::roulette(&pool, user, &libs, &f).await?,
            )
        }
        View::Detail => links = Some(page.detail(&pool, &libs, &f).await?),
        View::Person => page.person(&pool, &libs, &f).await?,
        View::Search => page.search(&pool, user, &libs, &f).await?,
        View::Lists => page.list_cards(&pool, user, &libs, &f).await?,
        View::Music => page.music(&pool, user, &libs, &f).await?,
        View::Library | View::Saved => {
            if matches!(f.view, View::Library)
                && f.filters.is_none()
                && f.group.as_deref() == Some("albums")
                && let Some(shelf) = f.sort.as_deref().and_then(media::MusicAlbumShelf::from_key)
            {
                page.music_album_section(&pool, user, &libs, &f, shelf)
                    .await?;
            } else {
                page.library_page(&pool, user, &libs, &f).await?;
            }
        }
        View::Smart => page.smart_page(&pool, user, &libs, &f).await?,
        View::Shuffle | View::Playlist => page.queue_results(&pool, user, &libs, &f).await?,
    }
    let detail = f.id.filter(|_| matches!(f.view, View::Detail));
    page.hydrate(&pool, user, false, detail, &f.copies).await?;
    page.mark_arrivals(&pool, &libs, &f).await?;
    if page.next_cursor.is_some() {
        page.next_cursor = page
            .shelves
            .get("results")
            .and_then(|ids| ids.last())
            .copied();
    }
    if matches!(f.view, View::Dashboard) {
        page.finish_dashboard();
    } else if matches!(f.view, View::Home) && f.section.is_none() {
        page.home = Some(page.home_layout(&pool, user, f.part.as_deref()).await?);
        if f.part.as_deref().is_some_and(|part| part != "outline") {
            page.libraries.clear();
        }
    }
    if f.section.is_some() {
        page.libraries.clear();
    }
    if let Some((links, record)) = links {
        let page = &mut page.0;
        let row = page
            .items
            .iter_mut()
            .find(|row| Some(row.id) == f.id)
            .ok_or_else(hidden)?;
        super::video_neighbors(&pool, user, row).await?;
        if matches!(row.kind.as_str(), "movie" | "episode" | "music_video") {
            display::video_versions(&pool, user, row, &f.copies.members(row.id)).await?;
        }
        // Batched catalog fields already include local overview overrides.
        super::display::apply(row, &record, &Value::Null);
        if let Value::Object(details) = links
            && let Some(fields) = row.display.details.as_object_mut()
        {
            fields.extend(details);
        }
        if let Some(reading) = &mut page.reading {
            reading.actions(row);
        }
        page.finish_detail(f.library_id)?;
    }
    // Even a one-album mix stays in track mode. Only a request for the
    // specific album carries album semantics, including subsequent pages.
    if let Some(id) = f.id
        && (matches!(f.view, View::Detail)
            || (matches!(f.view, View::Library) && f.sort.as_deref() == Some("sequence")))
    {
        for item in &mut page.items {
            item.album_playback = item.kind == "track" && item.parent_id == Some(id);
        }
    }
    if let Some(person) = f.person.as_ref().filter(|_| matches!(f.view, View::Person)) {
        let ids: Vec<_> = page.items.iter().map(|i| i.id).collect();
        let roles: Vec<(Uuid, String, Value)> = sqlx::query_as(
            "SELECT c.entity_id,c.role,jsonb_agg(jsonb_strip_nulls(jsonb_build_object(
                'person',p.id,'name',p.name,'photo',p.photo,'character',c.character,'job',c.job,
                'department',c.department)) ORDER BY c.ordinal,p.name,p.id)
             FROM item_credits c JOIN people p ON c.credit_type='person' AND p.id=c.person_id
             WHERE c.entity_id=ANY($1) AND p.id=$2 GROUP BY c.entity_id,c.role",
        )
        .bind(ids)
        .bind(Uuid::parse_str(person).map_err(|_| invalid())?)
        .fetch_all(&pool)
        .await?;
        for (key, section, mut entries) in roles {
            super::credit_portraits(&mut entries);
            if let Some(item) = page.items.iter_mut().find(|i| i.id == key) {
                item.display.details[&section] = entries;
            }
        }
        page.items.sort_by_key(|i| std::cmp::Reverse(i.year));
    }
    if page.libraries.is_empty() {
        check_grants(&pool, user, &libs).await?;
    } else {
        let libraries: Vec<_> = page.libraries.iter().map(|l| l.id).collect();
        check_grants(&pool, user, &libraries).await?;
    }
    Ok(Json(BrowseResponse::Library(Box::new(page.0))))
}
