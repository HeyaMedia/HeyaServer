//! What an account played over a period: totals, the time of day, and the
//! artists, titles and sounds behind them.
use super::plays::{sees_all, shown};
use super::*;
use crate::scrobble::history::key_of;
use chrono::{DateTime, Datelike, Days, NaiveDate, Utc};
use sqlx::types::Json as Rows;
use std::collections::BTreeSet;

const TOP: i64 = 10;
/// Styles below this score say little about a song.
const MIN_STYLE: f32 = 0.1;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StatsQuery {
    /// Days up to and including today, at most 3650. Omit for everything.
    days: Option<i32>,
    /// One year of the reader's clock. Not with `days`.
    year: Option<i32>,
    /// `numbers` is all but the sounds, `labels` the sounds alone. Omit for
    /// both. The device labels come with the numbers.
    part: Option<StatsPart>,
    /// Minutes the reader's clock is ahead of UTC. Days and hours follow it.
    #[serde(default)]
    utc_offset: i32,
    /// Only this kind of title.
    group: Option<StatsGroup>,
}

#[derive(Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum StatsPart {
    Numbers,
    Labels,
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum StatsGroup {
    Music,
    Movies,
    Tv,
    Audiobooks,
}

impl StatsGroup {
    fn kind(self) -> &'static str {
        match self {
            Self::Music => "track",
            Self::Movies => "movie",
            Self::Tv => "episode",
            Self::Audiobooks => "audiobook",
        }
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct StatsTotal {
    #[schemars(extend("enum" = ["music", "movies", "tv", "audiobooks"]))]
    group: String,
    /// Plays that counted: half a song or four minutes, or a title's end.
    plays: i64,
    played_ms: i64,
    titles: i64,
    previous_plays: i64,
    previous_ms: i64,
    /// Of `plays`, the listens of songs that are not in the library.
    plays_outside: i64,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct StatsSpan {
    /// The day, or the first day of the month.
    date: NaiveDate,
    #[schemars(extend("enum" = ["music", "movies", "tv", "audiobooks"]))]
    group: String,
    played_ms: i64,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct StatsHour {
    /// Monday is 1.
    weekday: i32,
    hour: i32,
    played_ms: i64,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct StatsTop {
    #[schemars(extend("enum" = ["artist", "album", "track", "movie", "series", "audiobook"]))]
    kind: String,
    /// Null for an artist, album or song that is not in the library. It then
    /// has names only.
    id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artist_title: Option<String>,
    plays: i64,
    played_ms: i64,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct StatsYear {
    year: i32,
    plays: i64,
    played_ms: i64,
}

#[derive(Serialize, Deserialize, JsonSchema, sqlx::FromRow)]
struct StatsLabel {
    #[schemars(extend("enum" = ["style", "genre", "mood", "tempo", "device"]))]
    kind: String,
    name: String,
    /// The average score from 0 to 1 for a mood, otherwise milliseconds played.
    value: f64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PlayStats")]
pub(super) struct Stats {
    /// The first play on record.
    since: Option<DateTime<Utc>>,
    #[schemars(extend("enum" = ["day", "month"]))]
    span: String,
    totals: Vec<StatsTotal>,
    spans: Vec<StatsSpan>,
    hours: Vec<StatsHour>,
    top: Vec<StatsTop>,
    /// Every year with plays of the chosen group, whatever the period.
    years: Vec<StatsYear>,
    labels: Vec<StatsLabel>,
    /// Days in a row with something played, up to today or yesterday.
    streak: usize,
    longest_streak: usize,
}

/// All numbers in one statement, so that the history is read once. A title is
/// looked up once however often it was played, and only where the top lists or
/// the account's limits need it.
/// $1 is the account, $2 its offset, $3 the first instant of the period or
/// NULL, $4 the kind of title or NULL, $5 the first instant of the period
/// before, $6 the end of the period or NULL, $7 the span, $8 the length of the
/// top lists, $9 and $10 the names and IDs of the library's artists.
macro_rules! numbers {
    ($way:tt) => {
        concat!(
    "WITH ev AS MATERIALIZED (
        SELECT entity_id,started_at,played_ms,completed,device_name,
            CASE kind WHEN 'track' THEN 'music' WHEN 'movie' THEN 'movies'
                WHEN 'episode' THEN 'tv' ELSE 'audiobooks' END AS media,kind
        FROM play_events WHERE account_id=$1 AND ($4::text IS NULL OR kind=$4)
     ), ",
    shown!($way),
        ", away AS MATERIALIZED (
        SELECT artist_key,title_key,artist,album,title,started_at,played_ms
        FROM outside_listens WHERE account_id=$1 AND ($4::text IS NULL OR $4='track')
     ), p AS MATERIALIZED (
        SELECT q.*,started_at AT TIME ZONE 'UTC'+$2*interval '1 minute' AS local,
            ($3::timestamptz IS NULL OR started_at>=$3)
                AND ($6::timestamptz IS NULL OR started_at<$6) AS now,
            coalesce(started_at>=$5 AND started_at<$3,false) AS before
        FROM (
            SELECT entity_id,started_at,played_ms,completed,device_name,media,false AS outside
            FROM shown
            UNION ALL
            SELECT NULL,started_at,played_ms,true,NULL,'music',true FROM away
        ) q
     ), one AS MATERIALIZED (
        SELECT entity_id,media,count(*) FILTER (WHERE completed) AS plays,
            sum(played_ms)::bigint AS ms
        FROM p WHERE now AND NOT outside GROUP BY 1,2
     ), titled AS MATERIALIZED (
        SELECT o.entity_id AS id,o.plays,o.ms,i.kind,i.parent_id
        -- Looked up title by title: the planner would otherwise read every
        -- entity of every library.
        FROM one o CROSS JOIN LATERAL (
            SELECT kind,parent_id FROM entities WHERE id=o.entity_id OFFSET 0) i
     ), upper AS MATERIALIZED (
        SELECT id,parent_id FROM entities
        WHERE id=ANY(ARRAY(SELECT DISTINCT parent_id FROM titled WHERE parent_id IS NOT NULL))
     ), artists AS MATERIALIZED (
        SELECT * FROM unnest($9::text[],$10::uuid[]) AS a(artist_key,id)
     ), songs AS MATERIALIZED (
        SELECT artist_key,title_key,min(artist) AS artist,min(title) AS title,
            album,count(*) AS plays,sum(played_ms)::bigint AS ms
        FROM away WHERE ($3::timestamptz IS NULL OR started_at>=$3)
            AND ($6::timestamptz IS NULL OR started_at<$6)
        GROUP BY artist_key,title_key,album
     ), counted AS MATERIALIZED (
            SELECT kind,id,key,min(title) AS title,min(artist_title) AS artist_title,
                sum(plays)::bigint AS plays,sum(ms)::bigint AS played_ms
            FROM (
                SELECT t.kind,t.id,''::text AS key,NULL::text AS title,NULL::text AS artist_title,
                    s.plays,s.ms
                FROM titled s LEFT JOIN upper u ON u.id=s.parent_id
                CROSS JOIN LATERAL (VALUES
                    (CASE WHEN s.kind IN ('track','movie','audiobook') THEN s.kind END,s.id),
                    (CASE WHEN s.kind='track' THEN 'album' END,u.id),
                    (CASE s.kind WHEN 'track' THEN 'artist' WHEN 'episode' THEN 'series' END,
                        u.parent_id)
                ) t(kind,id)
                WHERE t.kind IS NOT NULL AND t.id IS NOT NULL
                UNION ALL
                SELECT t.kind,t.id,t.key,t.title,t.artist_title,s.plays,s.ms
                FROM songs s LEFT JOIN artists a ON a.artist_key=s.artist_key
                CROSS JOIN LATERAL (VALUES
                    ('track',NULL::uuid,s.artist_key||chr(31)||s.title_key,s.title,s.artist),
                    (CASE WHEN s.album IS NOT NULL THEN 'album' END,NULL,
                        s.artist_key||chr(31)||lower(s.album),s.album,s.artist),
                    ('artist',a.id,CASE WHEN a.id IS NULL THEN s.artist_key ELSE '' END,
                        CASE WHEN a.id IS NULL THEN s.artist END,NULL)
                ) t(kind,id,key,title,artist_title)
                WHERE t.kind IS NOT NULL
            ) parts GROUP BY kind,id,key
     ), ranked AS (
        -- The first of each kind: sorting all of them to keep $8 takes longer
        -- than everything else here.
        SELECT r.* FROM (SELECT DISTINCT kind FROM counted) k CROSS JOIN LATERAL (
            SELECT kind,id,title,artist_title,plays,played_ms,row_number() OVER (
                    ORDER BY plays DESC,played_ms DESC,coalesce(id::text,key)) AS place
            FROM counted c
            WHERE c.kind=k.kind AND (plays>0 OR played_ms>=60000)
            ORDER BY plays DESC,played_ms DESC,coalesce(id::text,key) LIMIT $8
        ) r
     )
     SELECT
        least((SELECT min(started_at) FROM play_events WHERE account_id=$1),
            (SELECT min(started_at) FROM outside_listens WHERE account_id=$1)) AS since,
        (SELECT coalesce(json_agg(t ORDER BY t.\"group\"),'[]') FROM (
            SELECT media AS \"group\",
                count(*) FILTER (WHERE completed AND now) AS plays,
                coalesce(sum(played_ms) FILTER (WHERE now),0)::bigint AS played_ms,
                (SELECT count(*) FROM one o WHERE o.plays>0 AND o.media=p.media)
                    + CASE WHEN media='music' THEN (SELECT count(*) FROM
                        (SELECT DISTINCT artist_key,title_key FROM songs) d) ELSE 0 END AS titles,
                count(*) FILTER (WHERE completed AND before) AS previous_plays,
                coalesce(sum(played_ms) FILTER (WHERE before),0)::bigint AS previous_ms,
                count(*) FILTER (WHERE outside AND now) AS plays_outside
            FROM p WHERE now OR before GROUP BY media) t) AS totals,
        (SELECT coalesce(json_agg(t ORDER BY t.date,t.\"group\"),'[]') FROM (
            SELECT date_trunc($7,local)::date AS date,media AS \"group\",
                sum(played_ms)::bigint AS played_ms
            FROM p WHERE now GROUP BY 1,2) t) AS spans,
        (SELECT coalesce(json_agg(t ORDER BY t.weekday,t.hour),'[]') FROM (
            SELECT extract(isodow FROM local)::int AS weekday,extract(hour FROM local)::int AS hour,
                sum(played_ms)::bigint AS played_ms
            FROM p WHERE now GROUP BY 1,2) t) AS hours,
        (SELECT coalesce(json_agg(t ORDER BY t.kind,t.place),'[]') FROM
            (SELECT * FROM ranked) t) AS top,
        (SELECT coalesce(json_agg(t ORDER BY t.year DESC),'[]') FROM (
            SELECT extract(year FROM local)::int AS year,
                count(*) FILTER (WHERE completed) AS plays,
                sum(played_ms)::bigint AS played_ms
            FROM p GROUP BY 1) t) AS years,
        (SELECT coalesce(json_agg(d.day),'[]') FROM
            (SELECT local::date AS day FROM p GROUP BY 1) d) AS days,
        (SELECT coalesce(json_agg(t ORDER BY t.value DESC,t.name),'[]') FROM (
            SELECT 'device' AS kind,device_name AS name,sum(played_ms)::float8 AS value
            FROM p WHERE now AND device_name IS NOT NULL GROUP BY 2
            HAVING sum(played_ms)>0 ORDER BY 3 DESC,2 LIMIT $8) t) AS devices"
        )
    };
}

const NUMBERS: [&str; 2] = [numbers!(all), numbers!(limited)];

#[derive(sqlx::FromRow)]
struct Numbers {
    since: Option<DateTime<Utc>>,
    totals: Rows<Vec<StatsTotal>>,
    spans: Rows<Vec<StatsSpan>>,
    hours: Rows<Vec<StatsHour>>,
    top: Rows<Vec<StatsTop>>,
    years: Rows<Vec<StatsYear>>,
    days: Rows<Vec<NaiveDate>>,
    devices: Rows<Vec<StatsLabel>>,
}

/// The sounds and genres of what was played. $1 is the account, $2 the first
/// instant or NULL, $3 the kind of title or NULL, $4 the end or NULL, $5 the
/// lowest style score, $6 the length of each list.
const SOUNDS: &str = concat!(
    "WITH plays AS MATERIALIZED (
        SELECT e.entity_id,e.played_ms,i.kind,i.parent_id
        FROM play_events e JOIN entities i ON i.id=e.entity_id
        JOIN library_access a ON a.library_id=i.library_id AND a.account_id=e.account_id
        JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
        WHERE e.account_id=$1 AND i.available AND e.played_ms>0
            AND ($2::timestamptz IS NULL OR e.started_at>=$2)
            AND ($4::timestamptz IS NULL OR e.started_at<$4)
            AND ($3::text IS NULL OR i.kind=$3)",
    crate::rights::age_open!("i", "$1"),
    "), one AS MATERIALIZED (
        SELECT entity_id,kind,parent_id,sum(played_ms)::bigint AS played_ms
        FROM plays GROUP BY 1,2,3
     ), sounds AS MATERIALIZED (
        SELECT p.played_ms,s.* FROM one p CROSS JOIN LATERAL (
            SELECT ",
    crate::sonic::beats::tempo!("b", "w", "a"),
    " AS tempo_bpm,a.styles,a.style_scores,a.tags,a.tag_scores FROM entity_files link
            JOIN sonic_analysis a ON a.file_id=link.file_id
            LEFT JOIN file_mix b ON b.has_beats AND b.file_id=a.file_id
            LEFT JOIN file_tempo w ON w.file_id=a.file_id WHERE link.entity_id=p.entity_id
            ORDER BY a.file_id LIMIT 1) s
        WHERE p.kind='track'
     ), found AS (
        SELECT 'style' AS kind,split_part(style.name,'---',-1) AS name,sum(played_ms)::float8 AS value
        FROM sounds CROSS JOIN LATERAL (SELECT name FROM unnest(styles,style_scores) AS s(name,score)
            WHERE score>=$5 ORDER BY score DESC LIMIT 3) style GROUP BY 2
        UNION ALL
        SELECT 'mood',tag.name,sum(tag.score*played_ms)::float8/sum(played_ms)
        FROM sounds CROSS JOIN LATERAL unnest(tags,tag_scores) AS tag(name,score) GROUP BY 2
        UNION ALL
        SELECT 'tempo',(least(greatest(floor(tempo_bpm/20)*20,60),180))::int::text,sum(played_ms)::float8
        FROM sounds WHERE tempo_bpm>0 GROUP BY 2
        UNION ALL
        SELECT 'genre',d.value,sum(p.played_ms)::float8
        FROM one p LEFT JOIN entities season ON season.id=p.parent_id AND p.kind='episode'
        JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=coalesce(season.parent_id,p.entity_id) AND d.key='genre'
        WHERE p.kind IN ('movie','episode') GROUP BY 2
     )
     SELECT kind,name,value FROM (
        SELECT *,row_number() OVER (PARTITION BY kind ORDER BY value DESC,name) AS place
        FROM found WHERE value>0
     ) ranked WHERE place<=$6 ORDER BY kind,place"
);

/// The artists of the account's music by name, for listens of songs that are
/// not here. Empty when there are none.
async fn artists(pool: &PgPool, user: Uuid) -> sqlx::Result<(Vec<String>, Vec<Uuid>)> {
    let found: Vec<(Uuid, String)> = sqlx::query_as(concat!(
        "SELECT i.id,i.display_title FROM entities i
         JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$1
         JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         WHERE i.kind='artist' AND i.available
           AND EXISTS (SELECT FROM outside_listens WHERE account_id=$1)",
        crate::rights::age_open!("i", "$1"),
        " ORDER BY i.id"
    ))
    .bind(user)
    .fetch_all(pool)
    .await?;
    let mut names = std::collections::HashMap::new();
    for (id, name) in found {
        names.entry(key_of(&name)).or_insert(id);
    }
    Ok(names.into_iter().unzip())
}

/// The instant a day begins on the reader's clock.
fn midnight(day: NaiveDate, offset: i32) -> DateTime<Utc> {
    day.and_time(chrono::NaiveTime::MIN).and_utc() - chrono::Duration::minutes(offset.into())
}

/// The run of days that reaches today or yesterday, and the longest run.
fn streaks(days: &BTreeSet<NaiveDate>, today: NaiveDate) -> (usize, usize) {
    let (mut run, mut longest) = (0, 0);
    let mut last: Option<NaiveDate> = None;
    for &day in days {
        run = if last.and_then(|last| last.succ_opt()) == Some(day) {
            run + 1
        } else {
            1
        };
        longest = longest.max(run);
        last = Some(day);
    }
    let current = last.is_some_and(|last| last.checked_add_days(Days::new(1)) >= Some(today));
    (if current { run } else { 0 }, longest)
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<StatsQuery>,
) -> Result<Json<Stats>, ApiError> {
    let user = session.user;
    let offset = query.utc_offset;
    let local = Utc::now() + chrono::Duration::minutes(offset.clamp(-14 * 60, 14 * 60).into());
    let today = local.date_naive();
    if query.days.is_some_and(|days| !(1..=3650).contains(&days))
        || query
            .year
            .is_some_and(|year| query.days.is_some() || !(1970..=today.year()).contains(&year))
        || !(-14 * 60..=14 * 60).contains(&offset)
    {
        return Err(invalid());
    }
    let new_year = |year| NaiveDate::from_ymd_opt(year, 1, 1).map(|day| midnight(day, offset));
    let (start, earlier, end) = match (query.year, query.days) {
        (Some(year), _) => (new_year(year), new_year(year - 1), new_year(year + 1)),
        (None, Some(days)) => {
            let days = chrono::Duration::days(days.into());
            let start = midnight(today - days + chrono::Duration::days(1), offset);
            (Some(start), Some(start - days), None)
        }
        (None, None) => (None, None, None),
    };
    let span = if query.days.is_some_and(|days| days <= 92) {
        "day"
    } else {
        "month"
    };
    let kind = query.group.map(StatsGroup::kind);

    let numbers = async {
        if query.part == Some(StatsPart::Labels) {
            let since: Option<DateTime<Utc>> = sqlx::query_scalar(
                "SELECT least((SELECT min(started_at) FROM play_events WHERE account_id=$1),
                    (SELECT min(started_at) FROM outside_listens WHERE account_id=$1))",
            )
            .bind(user)
            .fetch_one(&pool)
            .await?;
            return Ok((since, None));
        }
        let (names, ids) = artists(&pool, user).await?;
        let way = usize::from(!sees_all(&pool, user).await?);
        let numbers: Numbers = sqlx::query_as(NUMBERS[way])
            .bind(user)
            .bind(offset)
            .bind(start)
            .bind(kind)
            .bind(earlier)
            .bind(end)
            .bind(span)
            .bind(TOP)
            .bind(names)
            .bind(ids)
            .fetch_one(&pool)
            .await?;
        Ok::<_, sqlx::Error>((numbers.since, Some(numbers)))
    };
    let sounds = async {
        if query.part == Some(StatsPart::Numbers) {
            return Ok(Vec::new());
        }
        sqlx::query_as::<_, StatsLabel>(SOUNDS)
            .bind(user)
            .bind(start)
            .bind(kind)
            .bind(end)
            .bind(MIN_STYLE)
            .bind(TOP)
            .fetch_all(&pool)
            .await
    };
    let ((since, numbers), mut labels) = tokio::try_join!(numbers, sounds)?;

    let mut stats = Stats {
        since,
        span: span.into(),
        totals: Vec::new(),
        spans: Vec::new(),
        hours: Vec::new(),
        top: Vec::new(),
        years: Vec::new(),
        labels: Vec::new(),
        streak: 0,
        longest_streak: 0,
    };
    if let Some(numbers) = numbers {
        (stats.streak, stats.longest_streak) =
            streaks(&numbers.days.0.into_iter().collect(), today);
        stats.totals = numbers.totals.0;
        stats.spans = numbers.spans.0;
        stats.hours = numbers.hours.0;
        stats.top = numbers.top.0;
        stats.years = numbers.years.0;
        labels.extend(numbers.devices.0);
    }
    stats.labels = labels;
    Ok(Json(stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_streak_lasts_until_a_whole_day_is_missed() {
        let day = |n| NaiveDate::from_ymd_opt(2026, 12, n).unwrap();
        let days = [1, 2, 3, 4, 7, 8].map(day).into();
        assert_eq!(streaks(&days, day(8)), (2, 4));
        assert_eq!(streaks(&days, day(9)), (2, 4));
        assert_eq!(streaks(&days, day(10)), (0, 4));
        assert_eq!(streaks(&BTreeSet::new(), day(1)), (0, 0));
    }
}
