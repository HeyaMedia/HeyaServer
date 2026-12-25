//! What an account played over a period: totals, the time of day, and the
//! artists, titles and sounds behind them.
use super::*;
use chrono::{DateTime, Days, NaiveDate, Utc};
use std::collections::BTreeSet;

const TOP: i64 = 10;
/// Styles below this score say little about a song.
const MIN_STYLE: f32 = 0.1;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StatsQuery {
    /// Days up to and including today, at most 3650. Omit for everything.
    days: Option<i32>,
    /// Minutes the reader's clock is ahead of UTC. Days and hours follow it.
    #[serde(default)]
    utc_offset: i32,
    /// Only this kind of title.
    group: Option<StatsGroup>,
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

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct StatsTotal {
    #[schemars(extend("enum" = ["music", "movies", "tv", "audiobooks"]))]
    group: String,
    /// Plays that counted: half a song or four minutes, or a title's end.
    plays: i64,
    played_ms: i64,
    titles: i64,
    previous_plays: i64,
    previous_ms: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct StatsSpan {
    /// The day, or the first day of the month.
    date: NaiveDate,
    #[schemars(extend("enum" = ["music", "movies", "tv", "audiobooks"]))]
    group: String,
    played_ms: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct StatsHour {
    /// Monday is 1.
    weekday: i32,
    hour: i32,
    played_ms: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct StatsTop {
    #[schemars(extend("enum" = ["artist", "album", "track", "movie", "series", "audiobook"]))]
    kind: String,
    id: Uuid,
    plays: i64,
    played_ms: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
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
    labels: Vec<StatsLabel>,
    /// Days in a row with something played, up to today or yesterday.
    streak: usize,
    longest_streak: usize,
}

/// Plays of what the account can still see, on the reader's clock.
/// $1 is the account, $2 its offset, $3 the first instant or NULL,
/// $4 the kind of title or NULL.
macro_rules! plays {
    ($rest:expr) => {
        concat!(
            "WITH plays AS (
                SELECT e.entity_id,e.started_at,e.played_ms,e.completed,e.device_name,i.kind,i.parent_id,e.started_at AT TIME ZONE 'UTC'+$2*interval '1 minute' AS local,
                    CASE i.kind WHEN 'track' THEN 'music' WHEN 'movie' THEN 'movies'
                        WHEN 'episode' THEN 'tv' ELSE 'audiobooks' END AS \"group\"
                FROM play_events e JOIN entities i ON i.id=e.entity_id
                JOIN library_access a ON a.library_id=i.library_id AND a.account_id=e.account_id
                JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
                WHERE e.account_id=$1 AND i.available AND ($3::timestamptz IS NULL OR e.started_at>=$3)
                    AND ($4::text IS NULL OR i.kind=$4)",
            crate::rights::age_open!("i", "$1"),
            ") ",
            $rest
        )
    };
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
    if query.days.is_some_and(|days| !(1..=3650).contains(&days))
        || !(-14 * 60..=14 * 60).contains(&offset)
    {
        return Err(invalid());
    }
    let local = Utc::now() + chrono::Duration::minutes(offset.into());
    let today = local.date_naive();
    let start = query.days.map(|days| {
        (today - chrono::Duration::days(i64::from(days) - 1))
            .and_time(chrono::NaiveTime::MIN)
            .and_utc()
            - chrono::Duration::minutes(offset.into())
    });
    let earlier = start
        .zip(query.days)
        .map(|(start, days)| start - chrono::Duration::days(days.into()));
    let span = if query.days.is_some_and(|days| days <= 92) {
        "day"
    } else {
        "month"
    };

    let kind = query.group.map(StatsGroup::kind);
    let since = sqlx::query_scalar("SELECT min(started_at) FROM play_events WHERE account_id=$1")
        .bind(user)
        .fetch_one(&pool);
    let totals = sqlx::query_as(plays!(
        "SELECT \"group\",count(*) FILTER (WHERE completed AND now) AS plays,
            coalesce(sum(played_ms) FILTER (WHERE now),0)::bigint AS played_ms,
            count(DISTINCT entity_id) FILTER (WHERE completed AND now) AS titles,
            count(*) FILTER (WHERE completed AND NOT now) AS previous_plays,
            coalesce(sum(played_ms) FILTER (WHERE NOT now),0)::bigint AS previous_ms
         FROM (SELECT *,$5::timestamptz IS NULL OR started_at>=$5 AS now FROM plays) p
         GROUP BY 1 ORDER BY 1"
    ))
    .bind(user)
    .bind(offset)
    .bind(earlier)
    .bind(kind)
    .bind(start)
    .fetch_all(&pool);
    let spans = sqlx::query_as(plays!(
        "SELECT date_trunc($5,local)::date AS date,\"group\",sum(played_ms)::bigint AS played_ms
         FROM plays GROUP BY 1,2 ORDER BY 1,2"
    ))
    .bind(user)
    .bind(offset)
    .bind(start)
    .bind(kind)
    .bind(span)
    .fetch_all(&pool);
    let hours = sqlx::query_as(plays!(
        "SELECT extract(isodow FROM local)::int AS weekday,extract(hour FROM local)::int AS hour,
            sum(played_ms)::bigint AS played_ms FROM plays GROUP BY 1,2 ORDER BY 1,2"
    ))
    .bind(user)
    .bind(offset)
    .bind(start)
    .bind(kind)
    .fetch_all(&pool);
    let top = sqlx::query_as(plays!(
        "SELECT kind,id,plays,played_ms FROM (
            SELECT *,row_number() OVER (PARTITION BY kind ORDER BY plays DESC,played_ms DESC,id) AS place FROM (
                SELECT t.kind,t.id,count(*) FILTER (WHERE completed) AS plays,sum(played_ms)::bigint AS played_ms
                FROM plays p LEFT JOIN entities parent ON parent.id=p.parent_id
                CROSS JOIN LATERAL (VALUES
                    (CASE WHEN p.kind IN ('track','movie','audiobook') THEN p.kind END,p.entity_id),
                    (CASE WHEN p.kind='track' THEN 'album' END,parent.id),
                    (CASE p.kind WHEN 'track' THEN 'artist' WHEN 'episode' THEN 'series' END,parent.parent_id)
                ) t(kind,id)
                WHERE t.kind IS NOT NULL AND t.id IS NOT NULL GROUP BY 1,2
            ) counted WHERE plays>0 OR played_ms>=60000
         ) ranked WHERE place<=$5 ORDER BY kind,place"
    ))
    .bind(user)
    .bind(offset)
    .bind(start)
    .bind(kind)
    .bind(TOP)
    .fetch_all(&pool);
    let labels = sqlx::query_as(plays!(
        ", sounds AS (
            SELECT p.played_ms,s.* FROM plays p CROSS JOIN LATERAL (
                SELECT a.tempo_bpm,a.styles,a.style_scores,a.tags,a.tag_scores FROM entity_files link
                JOIN sonic_analysis a ON a.file_id=link.file_id WHERE link.entity_id=p.entity_id
                ORDER BY a.file_id LIMIT 1) s
            WHERE p.kind='track' AND p.played_ms>0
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
            FROM plays p LEFT JOIN entities season ON season.id=p.parent_id AND p.kind='episode'
            JOIN entities_details d ON d.entity_id=coalesce(season.parent_id,p.entity_id) AND d.key='genre'
            WHERE p.kind IN ('movie','episode') GROUP BY 2
            UNION ALL
            SELECT 'device',device_name,sum(played_ms)::float8 FROM plays
            WHERE device_name IS NOT NULL GROUP BY 2
         )
         SELECT kind,name,value FROM (
            SELECT *,row_number() OVER (PARTITION BY kind ORDER BY value DESC,name) AS place FROM found WHERE value>0
         ) ranked WHERE place<=$6 ORDER BY kind,place"
    ))
    .bind(user)
    .bind(offset)
    .bind(start)
    .bind(kind)
    .bind(MIN_STYLE)
    .bind(TOP)
    .fetch_all(&pool);
    let days = sqlx::query_scalar(plays!("SELECT DISTINCT local::date FROM plays"))
        .bind(user)
        .bind(offset)
        .bind(None::<DateTime<Utc>>)
        .bind(kind)
        .fetch_all(&pool);
    let (since, totals, spans, hours) = tokio::try_join!(since, totals, spans, hours)?;
    let (top, labels, days): (_, _, Vec<NaiveDate>) = tokio::try_join!(top, labels, days)?;

    let (streak, longest_streak) = streaks(&days.into_iter().collect(), today);
    Ok(Json(Stats {
        since,
        span: span.into(),
        totals,
        spans,
        hours,
        top,
        labels,
        streak,
        longest_streak,
    }))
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
