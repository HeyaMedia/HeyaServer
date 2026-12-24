//! The account's own play history: one row of `play_events` per play, newest
//! first, and its removal.
use super::*;
use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::PgConnection;
use std::collections::BTreeMap;

const PAGE: i64 = 50;
const MAX_PAGE: i64 = 100;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PlaysQuery {
    kind: Option<PlayKind>,
    /// Part of a title, series, artist or album, ignoring case.
    q: Option<String>,
    /// The `next` value of the page before.
    before: Option<String>,
    /// From 1 to 100. The default is 50.
    limit: Option<i64>,
}

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PlayKind {
    Video,
    Music,
    #[default]
    All,
}

impl PlayKind {
    fn kinds(self) -> &'static [&'static str] {
        match self {
            Self::Video => &["movie", "episode"],
            Self::Music => &["track"],
            Self::All => &["movie", "episode", "track", "audiobook", "book"],
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClearQuery {
    /// Remove only the plays that started before this time.
    before: Option<DateTime<Utc>>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Play {
    id: Uuid,
    item_id: Uuid,
    kind: String,
    title: String,
    /// The credited performers of a song or the authors of a book.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    creator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    series_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    series_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    season_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    season: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artist_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artist_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    album_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    album_title: Option<String>,
    /// The episode or track number.
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<i32>,
    #[sqlx(skip)]
    #[serde(flatten)]
    art: display::Art,
    started_at: DateTime<Utc>,
    /// Time really played, without pauses and seeks.
    played_ms: i64,
    #[sqlx(skip)]
    duration_ms: Option<i64>,
    /// The play counted: half a song or four minutes, or a title's end.
    completed: bool,
    device: Option<String>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PlayHistory")]
struct Plays {
    entries: Vec<Play>,
    next: Option<String>,
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/profile/plays",
            get_with(list, |op| {
                protected(op)
                    .id("listPlays")
                    .tag("Profile")
                    .summary("List the current account's plays, newest first")
                    .response::<200, Json<Plays>>()
                    .response::<400, Json<Problem>>()
            })
            .delete_with(clear, |op| {
                protected(op)
                    .id("clearPlays")
                    .tag("Profile")
                    .summary("Remove the current account's play history, or its older part")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/profile/plays/{id}",
            delete_with(remove, |op| {
                protected(op)
                    .id("removePlay")
                    .tag("Profile")
                    .summary("Remove one play of the current account")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
                    .response::<404, Json<Problem>>()
            }),
        )
}

/// Plays of what the account can still see. $1 is the account, $2 and $3 the
/// cursor or NULL, $4 the kinds, $5 the page size. `OFFSET 0` keeps the parent
/// names as lookups, because a join can read every entity.
macro_rules! page {
    ($with:literal, $filter:literal) => {
        concat!(
            $with,
            // Choose the page first, so that names are read for its rows only.
            "page AS (
             SELECT e.id,e.entity_id,e.started_at,e.played_ms,e.completed,e.device_name,
                i.kind,i.display_title,i.parent_id
             FROM play_events e JOIN entities i ON i.id=e.entity_id AND i.available
             JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$1
             JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
             WHERE e.account_id=$1 AND i.kind=ANY($4)",
            crate::rights::age_open!("i", "$1"),
            "
               AND e.started_at<=coalesce($2::timestamptz,'infinity')
               AND (e.started_at,e.id)<(coalesce($2::timestamptz,'infinity'),
                   coalesce($3::uuid,'ffffffff-ffff-ffff-ffff-ffffffffffff')) ",
            $filter,
            " ORDER BY e.started_at DESC,e.id DESC LIMIT $5
             )
             SELECT e.id,e.entity_id AS item_id,e.kind,e.display_title AS title,
                tv.series_id,tv.series_title,tv.season_id,tv.season,
                music.artist_id,music.artist_title,music.album_id,music.album_title,
                coalesce(te.episode_number,tr.track_number) AS number,
                e.started_at,e.played_ms,e.completed,e.device_name AS device
             FROM page e
             LEFT JOIN LATERAL (
                SELECT season.id AS season_id,ts.season_number AS season,
                    series.id AS series_id,series.display_title AS series_title
                FROM entities season LEFT JOIN tv_seasons ts ON ts.id=season.id
                LEFT JOIN entities series ON series.id=season.parent_id AND series.available
                WHERE season.id=e.parent_id AND e.kind='episode' AND season.available OFFSET 0
             ) tv ON true
             LEFT JOIN LATERAL (
                SELECT album.id AS album_id,album.display_title AS album_title,
                    artist.id AS artist_id,artist.display_title AS artist_title
                FROM entities album
                LEFT JOIN entities artist ON artist.id=album.parent_id AND artist.available
                WHERE album.id=e.parent_id AND e.kind='track' AND album.available OFFSET 0
             ) music ON true
             LEFT JOIN tv_episodes te ON te.id=e.entity_id
             LEFT JOIN music_tracks tr ON tr.id=e.entity_id
             ORDER BY e.started_at DESC,e.id DESC"
        )
    };
}

const PLAYS: &str = page!("WITH ", "");

/// $6 is the pattern. Names are matched in the catalog first, so that the
/// history is not read title by title.
const SEARCH: &str = page!(
    "WITH named AS MATERIALIZED (
        SELECT id,kind FROM entities WHERE available AND display_title ILIKE $6 ESCAPE '!'
     ), matched AS MATERIALIZED (
        SELECT id FROM named WHERE kind IN ('movie','episode','track','audiobook','book')
        UNION SELECT c.id FROM named n JOIN entities c ON c.parent_id=n.id WHERE n.kind='album'
        UNION SELECT g.id FROM named n JOIN entities c ON c.parent_id=n.id
            JOIN entities g ON g.parent_id=c.id WHERE n.kind IN ('series','artist')
        UNION SELECT c.entity_id FROM named n JOIN music_credits c ON c.artist_id=n.id
     ), ",
    "AND e.entity_id=ANY(ARRAY(SELECT id FROM matched))"
);

fn cursor(value: &str) -> Result<(DateTime<Utc>, Uuid), ApiError> {
    let (time, id) = value.split_once('/').ok_or_else(invalid)?;
    Ok((
        time.parse().map_err(|_| invalid())?,
        id.parse().map_err(|_| invalid())?,
    ))
}

async fn list(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<PlaysQuery>,
) -> Result<Json<Plays>, ApiError> {
    let limit = query.limit.unwrap_or(PAGE);
    let q = query.q.as_deref().unwrap_or("").trim();
    if !(1..=MAX_PAGE).contains(&limit) || q.len() > 256 {
        return Err(invalid());
    }
    let before = query.before.as_deref().map(cursor).transpose()?;
    let pattern = (!q.is_empty()).then(|| {
        format!(
            "%{}%",
            q.replace('!', "!!").replace('%', "!%").replace('_', "!_")
        )
    });
    let mut read = sqlx::query_as::<_, Play>(if pattern.is_some() { SEARCH } else { PLAYS })
        .bind(session.user)
        .bind(before.map(|(at, _)| at))
        .bind(before.map(|(_, id)| id))
        .bind(query.kind.unwrap_or_default().kinds())
        .bind(limit + 1);
    if let Some(pattern) = pattern {
        read = read.bind(pattern);
    }
    let mut entries = read.fetch_all(&pool).await?;
    let next = (entries.len() > limit as usize).then(|| {
        entries.truncate(limit as usize);
        let last = &entries[entries.len() - 1];
        // `Z` rather than `+00:00`, which a query string reads as a space.
        format!(
            "{}/{}",
            last.started_at.to_rfc3339_opts(SecondsFormat::Micros, true),
            last.id
        )
    });
    describe(&pool, session.user, &mut entries).await?;
    Ok(Json(Plays { entries, next }))
}

/// Artwork, length and credits as the other browse answers give them. A song
/// without a cover takes its album's, an episode without a poster its series'.
async fn describe(pool: &PgPool, user: Uuid, entries: &mut [Play]) -> sqlx::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let ids: HashSet<Uuid> = entries
        .iter()
        .flat_map(|play| [Some(play.item_id), play.album_id, play.series_id])
        .flatten()
        .collect();
    let mut items: Vec<Item> = sqlx::query_as(visible!("AND i.id=ANY($2)"))
        .bind(user)
        .bind(ids.into_iter().collect::<Vec<_>>())
        .fetch_all(pool)
        .await?;
    display::decorate_selection(
        pool,
        user,
        &mut items,
        false,
        display::Facts::Of(None),
        &mut Default::default(),
    )
    .await?;
    let items: BTreeMap<Uuid, Item> = items.into_iter().map(|item| (item.id, item)).collect();
    for play in entries {
        if let Some(item) = items.get(&play.item_id) {
            play.creator.clone_from(&item.creator);
            play.duration_ms = item.duration_ms;
            play.art = item.display.art();
        }
        let parent = play.album_id.or(play.series_id);
        if let Some(parent) = parent.and_then(|id| items.get(&id)) {
            play.art.fill(parent.display.art());
        }
    }
    Ok(())
}

async fn remove(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode, ApiError> {
    if forget(&pool, session.user, Some(id), None).await? == 0 {
        return Err(hidden());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn clear(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<ClearQuery>,
) -> Result<StatusCode, ApiError> {
    forget(&pool, session.user, None, query.before).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(sqlx::FromRow)]
struct Removed {
    entity_id: Uuid,
    plays: i64,
    counted: i64,
    latest: DateTime<Utc>,
    latest_counted: Option<DateTime<Utc>>,
}

/// $1 is the account, $2 one play or NULL, $3 the end of the range or NULL.
macro_rules! chosen {
    () => {
        "account_id=$1 AND ($2::uuid IS NULL OR id=$2) AND ($3::timestamptz IS NULL OR started_at<$3)"
    };
}

/// Remove plays and take them out of the title's play count and last played
/// time. Watched marks and resume positions stay.
async fn forget(
    pool: &PgPool,
    user: Uuid,
    play: Option<Uuid>,
    before: Option<DateTime<Utc>>,
) -> sqlx::Result<i64> {
    let mut tx = pool.begin().await?;
    // Playback locks progress before its play, so this takes the same order.
    sqlx::query(concat!(
        "SELECT FROM entity_progress WHERE account_id=$1 AND entity_id IN
            (SELECT entity_id FROM play_events WHERE ",
        chosen!(),
        ") ORDER BY entity_id FOR NO KEY UPDATE"
    ))
    .bind(user)
    .bind(play)
    .bind(before)
    .execute(&mut *tx)
    .await?;
    let removed: Vec<Removed> = sqlx::query_as(concat!(
        "WITH removed AS (
            DELETE FROM play_events WHERE ",
        chosen!(),
        " RETURNING entity_id,last_at,completed
         ) SELECT entity_id,count(*) AS plays,count(*) FILTER (WHERE completed) AS counted,
            max(last_at) AS latest,max(last_at) FILTER (WHERE completed) AS latest_counted
         FROM removed GROUP BY entity_id"
    ))
    .bind(user)
    .bind(play)
    .bind(before)
    .fetch_all(&mut *tx)
    .await?;
    let plays = removed.iter().map(|row| row.plays).sum();
    if plays > 0 {
        uncount(&mut tx, user, &removed).await?;
        crate::http::profile::history_changed(&mut tx, user).await?;
    }
    tx.commit().await?;
    Ok(plays)
}

/// Only a counted song sets its last played time, while every report of a film,
/// episode or audiobook does. The time moves back only when a removed play set
/// it, to the newest play that remains. A pending undo must not bring a removed
/// play back, so its saved values change in the same way.
async fn uncount(tx: &mut PgConnection, user: Uuid, removed: &[Removed]) -> sqlx::Result<()> {
    macro_rules! moved {
        ($column:literal) => {
            concat!(
                "CASE WHEN p.",
                $column,
                "<=d.set_by+interval '1 minute'
                    THEN CASE WHEN d.remaining IS NOT NULL THEN least(p.",
                $column,
                ",d.remaining) END
                    ELSE p.",
                $column,
                " END"
            )
        };
    }
    sqlx::query(concat!(
        "WITH remaining AS (
            SELECT entity_id,max(last_at) AS latest,
                max(last_at) FILTER (WHERE completed) AS latest_counted
            FROM play_events WHERE account_id=$1 AND entity_id=ANY($2) GROUP BY entity_id
         ), d AS MATERIALIZED (
            SELECT r.entity_id,r.counted,
                CASE WHEN i.kind='track' THEN r.latest_counted ELSE r.latest END AS set_by,
                CASE WHEN i.kind='track' THEN m.latest_counted ELSE m.latest END AS remaining
            FROM unnest($2::uuid[],$3::bigint[],$4::timestamptz[],$5::timestamptz[])
                AS r(entity_id,counted,latest,latest_counted)
            JOIN entities i ON i.id=r.entity_id
            LEFT JOIN remaining m ON m.entity_id=r.entity_id
         )
         UPDATE entity_progress p SET
            play_count=greatest(p.play_count-d.counted,0),
            previous_play_count=CASE WHEN p.previous_play_count IS NOT NULL
                THEN greatest(p.previous_play_count-d.counted,0) END,
            last_played_at=",
        moved!("last_played_at"),
        ",previous_last_played_at=",
        moved!("previous_last_played_at"),
        " FROM d WHERE p.account_id=$1 AND p.entity_id=d.entity_id"
    ))
    .bind(user)
    .bind(removed.iter().map(|row| row.entity_id).collect::<Vec<_>>())
    .bind(removed.iter().map(|row| row.counted).collect::<Vec<_>>())
    .bind(removed.iter().map(|row| row.latest).collect::<Vec<_>>())
    .bind(
        removed
            .iter()
            .map(|row| row.latest_counted)
            .collect::<Vec<_>>(),
    )
    .execute(tx)
    .await?;
    Ok(())
}
