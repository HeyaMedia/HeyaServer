//! The account's own play history, newest first, and its removal: the plays,
//! and the listens of songs that are not in the library (`outside_listens`).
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
    /// Only plays from here. Leave out for all.
    source: Option<PlaySource>,
    /// Only plays that started before this instant, to begin at a month.
    until: Option<DateTime<Utc>>,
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
            Self::Video => &["movie", "episode", "music_video"],
            Self::Music => &["track"],
            Self::All => &[
                "movie",
                "episode",
                "music_video",
                "track",
                "audiobook",
                "book",
            ],
        }
    }
}

/// Where a play came from.
#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum PlaySource {
    Heya,
    ListenBrainz,
    LastFm,
    Plex,
}

impl PlaySource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Heya => "heya",
            Self::ListenBrainz => "listenbrainz",
            Self::LastFm => "lastfm",
            Self::Plex => "plex",
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MonthsQuery {
    kind: Option<PlayKind>,
    /// Part of a title, series, artist or album, ignoring case.
    q: Option<String>,
    /// Counts the months of this source only. The sources are always all.
    source: Option<PlaySource>,
    /// Minutes the reader's clock is ahead of UTC. Months follow it.
    #[serde(default)]
    utc_offset: i32,
}

#[derive(Serialize, JsonSchema)]
struct PlayMonth {
    /// As `2025-03`.
    month: String,
    plays: i64,
}

#[derive(Serialize, JsonSchema)]
struct PlaySourceCount {
    #[schemars(extend("enum" = ["heya", "listenbrainz", "lastfm", "plex"]))]
    source: String,
    plays: i64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PlayMonths")]
struct Months {
    /// Newest first, only months with plays.
    months: Vec<PlayMonth>,
    /// Only sources with plays.
    sources: Vec<PlaySourceCount>,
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
    /// Null for a listen of a song that is not in the library. It then has
    /// text names only, and nothing to play.
    item_id: Option<Uuid>,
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
    #[schemars(extend("enum" = ["heya", "listenbrainz", "lastfm", "plex"]))]
    source: String,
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
            "/v1/profile/plays/months",
            get_with(months, |op| {
                protected(op)
                    .id("listPlayMonths")
                    .tag("Profile")
                    .summary("Count the current account's plays by month and by source")
                    .response::<200, Json<Months>>()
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
/// cursor or NULL, $4 the kinds, $5 the page size, $6 the source or NULL, $7
/// the instant before which plays started or NULL. `OFFSET 0` keeps the parent
/// names as lookups, because a join can read every entity.
macro_rules! page {
    ($with:expr, $filter:literal) => {
        concat!(
            $with,
            // Choose the page first, so that names are read for its rows only.
            "page AS (
             SELECT e.id,e.entity_id,e.started_at,e.played_ms,e.completed,e.device_name,e.source,
                i.kind,i.display_title,i.parent_id
             FROM play_events e JOIN entities i ON i.id=e.entity_id AND i.available
             JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$1
             JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
             WHERE e.account_id=$1 AND i.kind=ANY($4)
               AND ($6::text IS NULL OR e.source=$6)
               AND e.started_at<coalesce($7::timestamptz,'infinity')",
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
                e.started_at,e.played_ms,e.completed,e.device_name AS device,e.source
             FROM page e
             LEFT JOIN LATERAL (
                SELECT season.id AS season_id,ts.season_number AS season,
                    series.id AS series_id,series.display_title AS series_title
                FROM entities season LEFT JOIN entity_specs ts ON ts.kind='season' AND ts.id=season.id
                LEFT JOIN entities series ON series.id=season.parent_id AND series.available
                WHERE season.id=e.parent_id AND e.kind='episode' AND season.available OFFSET 0
             ) tv ON true
             LEFT JOIN LATERAL (
                SELECT album.id AS album_id,album.display_title AS album_title,
                    coalesce(own.id,artist.id) AS artist_id,
                    coalesce(own.names,artist.display_title) AS artist_title
                FROM entities album
                LEFT JOIN entities artist ON artist.id=album.parent_id AND artist.available
                -- Who performs a song on a compilation.
                LEFT JOIN LATERAL (
                    SELECT (array_agg(a.id ORDER BY c.position,a.sort_title,a.id))[1] AS id,
                        string_agg(a.display_title,', ' ORDER BY c.position,a.sort_title,a.id) AS names
                    FROM item_credits c JOIN entities a ON c.credit_type='artist' AND a.id=c.artist_id AND a.available
                    WHERE c.entity_id=e.entity_id AND c.role='performer'
                    HAVING NOT bool_or(a.id=album.parent_id)
                ) own ON true
                WHERE album.id=e.parent_id AND e.kind='track' AND album.available OFFSET 0
             ) music ON true
             LEFT JOIN entity_specs te ON te.kind='episode' AND te.id=e.entity_id
             LEFT JOIN entity_specs tr ON tr.kind='track' AND tr.id=e.entity_id
             ORDER BY e.started_at DESC,e.id DESC"
        )
    };
}

const PLAYS: &str = page!("WITH ", "");

/// The titles that a pattern finds, as CTEs that end in `matched`. Names are
/// matched in the catalog first, so that the history is not read title by title.
macro_rules! matched {
    ($pattern:literal) => {
        concat!(
            "named AS MATERIALIZED (
                SELECT id,kind FROM entities WHERE available AND display_title ILIKE ",
            $pattern,
            " ESCAPE '!'
             ), matched AS MATERIALIZED (
                SELECT id FROM named WHERE kind IN ('movie','episode','music_video','track','audiobook','book')
                UNION SELECT c.id FROM named n JOIN entities c ON c.parent_id=n.id WHERE n.kind='album'
                UNION SELECT g.id FROM named n JOIN entities c ON c.parent_id=n.id
                    JOIN entities g ON g.parent_id=c.id WHERE n.kind IN ('series','artist')
                UNION SELECT c.entity_id FROM named n JOIN item_credits c ON c.credit_type='artist' AND c.artist_id=n.id
             )"
        )
    };
}

/// $8 is the pattern.
const SEARCH: &str = page!(
    concat!("WITH ", matched!("$8"), ", "),
    "AND e.entity_id=ANY(ARRAY(SELECT id FROM matched))"
);

/// The listens without a song. They are songs, so only a list with music has
/// them. $1 to $3 as above, $4 the source, $5 the end, $6 the pattern, $7 the
/// page size.
const OUTSIDE: &str = "SELECT id,NULL::uuid AS item_id,'track' AS kind,title,
        NULL::uuid AS series_id,NULL::text AS series_title,NULL::uuid AS season_id,
        NULL::int AS season,NULL::uuid AS artist_id,artist AS artist_title,
        NULL::uuid AS album_id,album AS album_title,NULL::int AS number,
        started_at,played_ms,true AS completed,NULL::text AS device,source
     FROM outside_listens
     WHERE account_id=$1 AND started_at<=coalesce($2::timestamptz,'infinity')
       AND (started_at,id)<(coalesce($2::timestamptz,'infinity'),
           coalesce($3::uuid,'ffffffff-ffff-ffff-ffff-ffffffffffff'))
       AND ($4::text IS NULL OR source=$4)
       AND started_at<coalesce($5::timestamptz,'infinity')
       AND ($6::text IS NULL OR title ILIKE $6 ESCAPE '!' OR artist ILIKE $6 ESCAPE '!'
           OR album ILIKE $6 ESCAPE '!')
     ORDER BY started_at DESC,id DESC LIMIT $7";

/// The plays that the account can see, as the CTE `shown`, out of a CTE `ev` of
/// its plays with an `entity_id`. $1 is the account. Both ways give the same
/// rows. `all` is for an account that `sees_all`: only the few titles that are
/// not available are taken out. `limited` looks up each title that was played.
macro_rules! shown {
    (all) => {
        "closed AS MATERIALIZED (
            SELECT id FROM entities WHERE NOT available
         ), shown AS (
            SELECT e.* FROM ev e
            WHERE NOT EXISTS (SELECT FROM closed c WHERE c.id=e.entity_id)
         )"
    };
    (limited) => {
        concat!(
            "allowed AS MATERIALIZED (
                SELECT i.id FROM (SELECT DISTINCT entity_id FROM ev) h
                JOIN entities i ON i.id=h.entity_id AND i.available
                JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$1
                JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
                WHERE true",
            crate::rights::age_open!("i", "$1"),
            "), shown AS (SELECT e.* FROM ev e JOIN allowed s ON s.id=e.entity_id)"
        )
    };
}
pub(super) use shown;

/// Whether no title is hidden from the account for who it is: it has no age
/// limit and every library, and no removed library has titles left. Anything
/// unsure is a no. Whoever adds a new reason to hide a title from an account must
/// add it here.
pub(super) async fn sees_all(pool: &PgPool, user: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT coalesce((SELECT max_age IS NULL FROM accounts WHERE id=$1),false)
            AND NOT EXISTS (SELECT FROM libraries l WHERE CASE WHEN l.removed_at IS NULL
                THEN NOT EXISTS (SELECT FROM library_access a
                    WHERE a.library_id=l.id AND a.account_id=$1)
                ELSE EXISTS (SELECT FROM entities e WHERE e.library_id=l.id) END)",
    )
    .bind(user)
    .fetch_one(pool)
    .await
}

/// Plays per month of the reader's clock and per source. $1 is the account, $2
/// the kinds, $3 whether songs are among them, $4 the reader's offset.
macro_rules! months {
    ($way:tt, $with:expr, $found:literal, $outside:literal) => {
        concat!(
            "WITH ",
            $with,
            "ev AS MATERIALIZED (
                SELECT entity_id,started_at,source FROM play_events
                WHERE account_id=$1 AND kind=ANY($2)",
            $found,
            "), ",
            shown!($way),
            ", found AS (
                SELECT started_at,source FROM shown
                UNION ALL
                SELECT started_at,source FROM outside_listens WHERE account_id=$1 AND $3",
            $outside,
            ") SELECT to_char(date_trunc('month',started_at AT TIME ZONE 'UTC'+$4*interval '1 minute'),
                    'YYYY-MM') AS month,source,count(*) FROM found GROUP BY 1,2"
        )
    };
}

/// $5 is the pattern.
macro_rules! months_found {
    ($way:tt) => {
        months!(
            $way,
            concat!(matched!("$5"), ", "),
            " AND entity_id=ANY(ARRAY(SELECT id FROM matched))",
            " AND (title ILIKE $5 ESCAPE '!' OR artist ILIKE $5 ESCAPE '!' OR album ILIKE $5 ESCAPE '!')"
        )
    };
}

const MONTHS: [&str; 2] = [months!(all, "", "", ""), months!(limited, "", "", "")];
const MONTHS_FOUND: [&str; 2] = [months_found!(all), months_found!(limited)];

/// A search text as a pattern that means only itself.
fn pattern(q: Option<&str>) -> Result<Option<String>, ApiError> {
    let q = q.unwrap_or("").trim();
    if q.len() > 256 {
        return Err(invalid());
    }
    Ok((!q.is_empty()).then(|| {
        format!(
            "%{}%",
            q.replace('!', "!!").replace('%', "!%").replace('_', "!_")
        )
    }))
}

async fn months(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<MonthsQuery>,
) -> Result<Json<Months>, ApiError> {
    if !(-14 * 60..=14 * 60).contains(&query.utc_offset) {
        return Err(invalid());
    }
    let pattern = pattern(query.q.as_deref())?;
    let kinds = query.kind.unwrap_or_default().kinds();
    let way = usize::from(!sees_all(&pool, session.user).await?);
    let statements = if pattern.is_some() {
        MONTHS_FOUND
    } else {
        MONTHS
    };
    let mut read = sqlx::query_as::<_, (String, String, i64)>(statements[way])
        .bind(session.user)
        .bind(kinds)
        .bind(kinds.contains(&"track"))
        .bind(query.utc_offset);
    if let Some(pattern) = pattern {
        read = read.bind(pattern);
    }
    let mut months = BTreeMap::<String, i64>::new();
    let mut sources = BTreeMap::<String, i64>::new();
    for (month, source, plays) in read.fetch_all(&pool).await? {
        if query.source.is_none_or(|wanted| wanted.as_str() == source) {
            *months.entry(month).or_default() += plays;
        }
        *sources.entry(source).or_default() += plays;
    }
    Ok(Json(Months {
        months: months
            .into_iter()
            .rev()
            .map(|(month, plays)| PlayMonth { month, plays })
            .collect(),
        sources: sources
            .into_iter()
            .map(|(source, plays)| PlaySourceCount { source, plays })
            .collect(),
    }))
}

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
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(invalid());
    }
    let before = query.before.as_deref().map(cursor).transpose()?;
    let pattern = pattern(query.q.as_deref())?;
    let kind = query.kind.unwrap_or_default();
    let source = query.source.map(PlaySource::as_str);
    let mut read = sqlx::query_as::<_, Play>(if pattern.is_some() { SEARCH } else { PLAYS })
        .bind(session.user)
        .bind(before.map(|(at, _)| at))
        .bind(before.map(|(_, id)| id))
        .bind(kind.kinds())
        .bind(limit + 1)
        .bind(source)
        .bind(query.until);
    if let Some(pattern) = pattern.clone() {
        read = read.bind(pattern);
    }
    let mut entries = read.fetch_all(&pool).await?;
    if kind.kinds().contains(&"track") {
        let mut outside: Vec<Play> = sqlx::query_as(OUTSIDE)
            .bind(session.user)
            .bind(before.map(|(at, _)| at))
            .bind(before.map(|(_, id)| id))
            .bind(source)
            .bind(query.until)
            .bind(pattern)
            .bind(limit + 1)
            .fetch_all(&pool)
            .await?;
        for listen in &mut outside {
            listen.creator.clone_from(&listen.artist_title);
        }
        entries.append(&mut outside);
        entries.sort_by_key(|play| std::cmp::Reverse((play.started_at, play.id)));
    }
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
        .flat_map(|play| [play.item_id, play.album_id, play.series_id])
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
        if let Some(item) = play.item_id.and_then(|id| items.get(&id)) {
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
        "SELECT FROM account_items WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id IN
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
    let outside = sqlx::query(concat!("DELETE FROM outside_listens WHERE ", chosen!()))
        .bind(user)
        .bind(play)
        .bind(before)
        .execute(&mut *tx)
        .await?
        .rows_affected() as i64;
    let counted: i64 = removed.iter().map(|row| row.plays).sum();
    let plays = counted + outside;
    if counted > 0 {
        uncount(&mut tx, user, &removed).await?;
    }
    if plays > 0 {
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
         UPDATE account_items p SET
            play_count=greatest(p.play_count-d.counted,0),
            previous_play_count=CASE WHEN p.previous_play_count IS NOT NULL
                THEN greatest(p.previous_play_count-d.counted,0) END,
            last_played_at=",
        moved!("last_played_at"),
        ",previous_last_played_at=",
        moved!("previous_last_played_at"),
        " FROM d WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=d.entity_id"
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
