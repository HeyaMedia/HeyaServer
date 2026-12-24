//! The load of the server over days, kept in `server_history`, and the jobs it
//! finished, in `server_job_hours`. Only numbers are stored.
use std::collections::{BTreeMap, HashSet};

use super::*;
use crate::http::traffic;
use chrono::DurationRound;
use sysinfo::{Disks, Networks};

/// Minutes in one row, and how many days such rows are kept.
const STEPS: [(i16, i32); 3] = [(1, 1), (15, 7), (60, 31)];

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/history",
            get_with(history, |op| {
                admin(op, "adminHistory")
                    .summary("Read the load of the server over an hour, a day, a week or a month")
                    .response::<200, Json<History>>()
            }),
        )
        .api_route(
            "/v1/admin/history/jobs",
            get_with(jobs, |op| {
                admin(op, "adminJobHistory")
                    .summary("Read finished jobs by hour and queue")
                    .response::<200, Json<Vec<JobHour>>>()
            }),
        )
}

#[derive(Clone, sqlx::FromRow)]
struct Row {
    at: crate::Timestamp,
    cpu_percent: f32,
    memory_used_bytes: i64,
    memory_total_bytes: i64,
    network_in_rate: i64,
    network_out_rate: i64,
    disk_read_rate: i64,
    disk_write_rate: i64,
    streams: i16,
    conversions: i16,
    requests: i64,
    answer_steps: Vec<i32>,
}

/// One row for several: rates and use are the mean, streams and conversions
/// the highest, and requests the sum.
fn merge(at: crate::Timestamp, rows: &[Row]) -> Option<Row> {
    let count = i64::try_from(rows.len()).ok().filter(|n| *n > 0)?;
    let mean = |of: fn(&Row) -> i64| rows.iter().map(of).sum::<i64>() / count;
    let mut answer_steps = Vec::new();
    for row in rows {
        if answer_steps.len() < row.answer_steps.len() {
            answer_steps.resize(row.answer_steps.len(), 0);
        }
        for (sum, n) in answer_steps.iter_mut().zip(&row.answer_steps) {
            *sum += n;
        }
    }
    Some(Row {
        at,
        cpu_percent: rows.iter().map(|r| r.cpu_percent).sum::<f32>() / count as f32,
        memory_used_bytes: mean(|r| r.memory_used_bytes),
        memory_total_bytes: mean(|r| r.memory_total_bytes),
        network_in_rate: mean(|r| r.network_in_rate),
        network_out_rate: mean(|r| r.network_out_rate),
        disk_read_rate: mean(|r| r.disk_read_rate),
        disk_write_rate: mean(|r| r.disk_write_rate),
        streams: rows.iter().map(|r| r.streams).max().unwrap_or_default(),
        conversions: rows.iter().map(|r| r.conversions).max().unwrap_or_default(),
        requests: rows.iter().map(|r| r.requests).sum(),
        answer_steps,
    })
}

/// Loopback, tunnels and other virtual interfaces. What goes through a tunnel
/// is counted again by the card below it.
const VIRTUAL: [&str; 11] = [
    "lo",
    "utun",
    "tun",
    "tap",
    "wg",
    "tailscale",
    "bridge",
    "br-",
    "docker",
    "veth",
    "awdl",
];

/// What one look at the host found.
pub(super) struct Look {
    pub(super) cpu_percent: f32,
    pub(super) memory_used_bytes: u64,
    pub(super) memory_total_bytes: u64,
    pub(super) streams: u32,
    pub(super) conversions: i32,
}

/// Collects the looks of one minute and writes its row.
pub(super) struct Recorder {
    pool: PgPool,
    /// None where the host does not tell.
    networks: Option<Networks>,
    disks: Option<Disks>,
    minute: i64,
    since: std::time::Instant,
    looks: Vec<Look>,
}

impl Recorder {
    pub(super) fn new(pool: PgPool) -> Self {
        Self {
            pool,
            networks: Networks::new_with_refreshed_list().ok(),
            disks: Disks::new_with_refreshed_list().ok(),
            minute: chrono::Utc::now().timestamp().div_euclid(60),
            since: std::time::Instant::now(),
            looks: Vec::new(),
        }
    }

    pub(super) async fn add(&mut self, look: Look) {
        let minute = chrono::Utc::now().timestamp().div_euclid(60);
        if minute != self.minute {
            if let Err(error) = self.write().await {
                tracing::warn!(%error, "could not keep the load of the server");
            }
            self.minute = minute;
            self.looks.clear();
        }
        self.looks.push(look);
    }

    async fn write(&mut self) -> sqlx::Result<()> {
        let seconds = self.since.elapsed().as_secs_f64().max(1.0);
        self.since = std::time::Instant::now();
        let rate = |bytes: u64| (bytes as f64 / seconds) as i64;
        let (mut received, mut sent) = (0, 0);
        if let Some(networks) = &mut self.networks {
            networks.refresh(true);
            // Only real cards: the server talking to itself is not traffic.
            for (name, net) in &*networks {
                let name = name.to_string_lossy();
                if !VIRTUAL.iter().any(|kind| name.starts_with(kind)) {
                    received += net.received();
                    sent += net.transmitted();
                }
            }
        }
        let (mut read, mut written) = (0, 0);
        if let Some(disks) = &mut self.disks {
            disks.refresh(true);
            // Volumes of one device report the same counters.
            let mut devices = HashSet::new();
            for usage in disks.iter().map(|disk| disk.usage()) {
                if devices.insert((usage.total_read_bytes, usage.total_written_bytes)) {
                    read += usage.read_bytes;
                    written += usage.written_bytes;
                }
            }
        }
        let Some(at) = chrono::DateTime::from_timestamp(self.minute * 60, 0) else {
            return Ok(());
        };
        let (requests, answer_steps) = traffic::minute_tally(self.minute);
        let looks: Vec<Row> = self
            .looks
            .iter()
            .map(|look| Row {
                at,
                cpu_percent: look.cpu_percent,
                memory_used_bytes: look.memory_used_bytes as i64,
                memory_total_bytes: look.memory_total_bytes as i64,
                network_in_rate: rate(received),
                network_out_rate: rate(sent),
                disk_read_rate: rate(read),
                disk_write_rate: rate(written),
                streams: look.streams.min(i16::MAX as u32) as i16,
                conversions: look.conversions.clamp(0, i32::from(i16::MAX)) as i16,
                requests: 0,
                answer_steps: Vec::new(),
            })
            .collect();
        let Some(mut row) = merge(at, &looks) else {
            return Ok(());
        };
        row.requests = requests as i64;
        row.answer_steps = answer_steps;
        save(&self.pool, 1, &row).await?;
        for (step, _) in &STEPS[1..] {
            let length = chrono::Duration::minutes(i64::from(*step));
            let from = at.duration_trunc(length).unwrap_or(at);
            let rows = rows(&self.pool, 1, from, from + length).await?;
            if let Some(row) = merge(from, &rows) {
                save(&self.pool, *step, &row).await?;
            }
        }
        for (step, days) in STEPS {
            sqlx::query(
                "DELETE FROM server_history
                 WHERE step_minutes=$1 AND at<now()-make_interval(days=>$2)",
            )
            .bind(step)
            .bind(days)
            .execute(&self.pool)
            .await?;
        }
        count_jobs(&self.pool).await
    }
}

async fn save(pool: &PgPool, step: i16, row: &Row) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO server_history(step_minutes,at,cpu_percent,memory_used_bytes,
             memory_total_bytes,network_in_rate,network_out_rate,disk_read_rate,disk_write_rate,
             streams,conversions,requests,answer_steps)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
         ON CONFLICT(step_minutes,at) DO UPDATE SET cpu_percent=excluded.cpu_percent,
             memory_used_bytes=excluded.memory_used_bytes,
             memory_total_bytes=excluded.memory_total_bytes,
             network_in_rate=excluded.network_in_rate,network_out_rate=excluded.network_out_rate,
             disk_read_rate=excluded.disk_read_rate,disk_write_rate=excluded.disk_write_rate,
             streams=excluded.streams,conversions=excluded.conversions,
             requests=excluded.requests,answer_steps=excluded.answer_steps",
    )
    .bind(step)
    .bind(row.at)
    .bind(row.cpu_percent)
    .bind(row.memory_used_bytes)
    .bind(row.memory_total_bytes)
    .bind(row.network_in_rate)
    .bind(row.network_out_rate)
    .bind(row.disk_read_rate)
    .bind(row.disk_write_rate)
    .bind(row.streams)
    .bind(row.conversions)
    .bind(row.requests)
    .bind(&row.answer_steps)
    .execute(pool)
    .await?;
    Ok(())
}

async fn rows(
    pool: &PgPool,
    step: i16,
    from: crate::Timestamp,
    to: crate::Timestamp,
) -> sqlx::Result<Vec<Row>> {
    sqlx::query_as(
        "SELECT at,cpu_percent,memory_used_bytes,memory_total_bytes,network_in_rate,
             network_out_rate,disk_read_rate,disk_write_rate,streams,conversions,requests,
             answer_steps
         FROM server_history WHERE step_minutes=$1 AND at>=$2 AND at<$3 ORDER BY at",
    )
    .bind(step)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await
}

/// Count the jobs of this hour and the one before it again, and of the whole
/// day when nothing is kept yet.
async fn count_jobs(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "WITH back AS (
             SELECT date_trunc('hour',now())-CASE
                 WHEN EXISTS (SELECT FROM server_job_hours) THEN interval '1 hour'
                 ELSE interval '23 hours' END AS since)
         INSERT INTO server_job_hours(hour,queue,done,failed)
         SELECT date_trunc('hour',j.finalized_at),j.queue,
             count(*) FILTER (WHERE j.state='completed'),
             count(*) FILTER (WHERE j.state='discarded')
         FROM river_job j,back
         WHERE j.state IN ('completed','discarded') AND j.finalized_at>=back.since
         GROUP BY 1,2
         ON CONFLICT(hour,queue) DO UPDATE SET done=excluded.done,failed=excluded.failed",
    )
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM server_job_hours WHERE hour<now()-interval '7 days'")
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Deserialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Range {
    Hour,
    Day,
    Week,
    Month,
}

#[derive(Deserialize, JsonSchema)]
struct Asked {
    /// The default is `day`.
    range: Option<Range>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServerHistory")]
struct History {
    /// The time that each point covers. A time without a point had no
    /// server running.
    step_seconds: i64,
    /// Oldest first, at most 124.
    points: Vec<Point>,
}

#[derive(Serialize, JsonSchema)]
struct Point {
    at: crate::Timestamp,
    cpu_percent: f32,
    memory_used_bytes: i64,
    memory_total_bytes: i64,
    network_in_bytes_per_second: i64,
    network_out_bytes_per_second: i64,
    disk_read_bytes_per_second: i64,
    disk_write_bytes_per_second: i64,
    /// The most at one time.
    streams: i16,
    conversions: i16,
    requests: i64,
    /// Half of the requests got an answer within this time. Null without requests.
    median_ms: Option<f64>,
    /// 95 of 100 requests got an answer within this time.
    slow_ms: Option<f64>,
}

async fn history(
    _: Admin,
    State(pool): State<PgPool>,
    Query(asked): Query<Asked>,
) -> Result<Json<History>> {
    // The stored step, the hours shown and the minutes of one point.
    let (step, hours, minutes) = match asked.range.unwrap_or(Range::Day) {
        Range::Hour => (1, 1, 1),
        Range::Day => (15, 24, 15),
        Range::Week => (60, 7 * 24, 120),
        Range::Month => (60, 31 * 24, 360),
    };
    let now = chrono::Utc::now();
    let length = chrono::Duration::minutes(minutes);
    let mut groups: BTreeMap<crate::Timestamp, Vec<Row>> = BTreeMap::new();
    for row in rows(&pool, step, now - chrono::Duration::hours(hours), now).await? {
        let at = row.at.duration_trunc(length).unwrap_or(row.at);
        groups.entry(at).or_default().push(row);
    }
    let points = groups
        .into_iter()
        .filter_map(|(at, rows)| merge(at, &rows))
        .map(|row| {
            let (median_ms, slow_ms) = traffic::percentiles(&row.answer_steps);
            Point {
                at: row.at,
                cpu_percent: row.cpu_percent,
                memory_used_bytes: row.memory_used_bytes,
                memory_total_bytes: row.memory_total_bytes,
                network_in_bytes_per_second: row.network_in_rate,
                network_out_bytes_per_second: row.network_out_rate,
                disk_read_bytes_per_second: row.disk_read_rate,
                disk_write_bytes_per_second: row.disk_write_rate,
                streams: row.streams,
                conversions: row.conversions,
                requests: row.requests,
                median_ms,
                slow_ms,
            }
        })
        .collect();
    Ok(Json(History {
        step_seconds: minutes * 60,
        points,
    }))
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct JobHour {
    at: crate::Timestamp,
    queue: String,
    done: i32,
    failed: i32,
}

#[derive(Deserialize, JsonSchema)]
struct JobsAsked {
    /// 24 hours, or 7 days with `week`.
    range: Option<Range>,
}

/// Hours in which a queue finished nothing have no row.
async fn jobs(
    _: Admin,
    State(pool): State<PgPool>,
    Query(asked): Query<JobsAsked>,
) -> Result<Json<Vec<JobHour>>> {
    let hours: i32 = match asked.range {
        Some(Range::Week | Range::Month) => 7 * 24,
        _ => 24,
    };
    let rows = sqlx::query_as(
        "SELECT hour AS at,queue,done,failed FROM server_job_hours
         WHERE hour>now()-make_interval(hours=>$1) ORDER BY hour,queue",
    )
    .bind(hours)
    .fetch_all(&pool)
    .await?;
    Ok(Json(rows))
}
