//! Half a minute of a file, so that an administrator can hear what it is while
//! matching it. This is no playback: it leaves no session and no history, and
//! counts as no play. The file needs no title.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use aide::axum::routing::{get_with, post_with};
use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use tokio::{process::Command, sync::Semaphore};

use super::*;
use crate::{
    account,
    http::{
        client::unauthorized,
        files::{self, LocalFile},
        openapi::{TICKET_SECURITY, media_types, response_header},
    },
    library::{probe, volume::range},
};

const SECONDS: i64 = 30;
const LIFE: Duration = Duration::from_secs(10 * 60);
/// About 700 KB each. The oldest ones make room.
const KEPT: usize = 32;
const BYTES_MAX: u64 = 2 << 20;

struct Made {
    file: Uuid,
    session: Uuid,
    at: Instant,
    bytes: Bytes,
}

/// By the digest of the ticket. A restart ends them, and a client asks again.
static MADE: LazyLock<Mutex<HashMap<Vec<u8>, Made>>> = LazyLock::new(Default::default);
static SLOTS: Semaphore = Semaphore::const_new(2);

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/files/{id}/sample",
            post_with(make, |op| {
                errors::<409>(
                    admin(op, "adminMakeSample")
                        .summary("Make 30 seconds of a file to listen to")
                        .description(
                            "Counts as no play and leaves no history. The file needs no title.",
                        )
                        .response::<200, Json<Sample>>()
                        .response::<404, Json<Problem>>()
                        .response::<503, Json<Problem>>(),
                    &["no_sound", "rescan_required"],
                )
            }),
        )
        .api_route(
            "/v1/files/{id}/sample",
            get_with(read, |op| {
                op.security_requirement(TICKET_SECURITY)
                    .id("fileSample")
                    .tag("Playback")
                    .summary("Read a sample by its ticket")
                    .response_with::<200, Bytes, _>(|r| {
                        response_header(media_types(r, &["audio/aac"]), "Accept-Ranges", "bytes")
                    })
                    .response_with::<206, Bytes, _>(|r| media_types(r, &["audio/aac"]))
                    .response::<401, Json<Problem>>()
                    .response::<404, Json<Problem>>()
                    .response::<416, ()>()
            }),
        )
}

#[derive(Serialize, JsonSchema)]
struct Sample {
    /// Resolve against the server origin. It needs no other sign-in, and works
    /// for 10 minutes.
    url: String,
    expires_in_seconds: u64,
    /// Where in the file the sample begins.
    start_ms: i64,
}

#[derive(sqlx::FromRow)]
struct Source {
    #[sqlx(flatten)]
    file: LocalFile,
    duration_ms: Option<i64>,
}

/// About a third into the file, but with the whole sample still to come.
fn begin(duration_ms: Option<i64>) -> i64 {
    let whole = duration_ms.unwrap_or_default();
    (whole / 3).min(whole - SECONDS * 1000).max(0)
}

async fn make(
    Admin(session): Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Sample>> {
    let source: Source = sqlx::query_as(
        "SELECT f.library_path_id,f.path,f.content_stamp AS stamp,f.container,f.duration_ms
         FROM library_files f JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL
         WHERE f.id=$1 AND f.status='ok' AND f.class IN ('primary','extra')",
    )
    .bind(id)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(hidden)?;
    let _slot = SLOTS.acquire().await.map_err(ApiError::unavailable)?;
    let mut start_ms = begin(source.duration_ms);
    let mut bytes = encode(&pool, &source.file, start_ms).await?;
    if bytes.is_empty() && start_ms > 0 {
        // The file is shorter than it says.
        start_ms = 0;
        bytes = encode(&pool, &source.file, start_ms).await?;
    }
    if bytes.is_empty() {
        return Err(conflict("no_sound"));
    }
    let ticket = account::token();
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    made.retain(|_, sample| sample.at.elapsed() < LIFE);
    while made.len() >= KEPT {
        let oldest = made.iter().min_by_key(|(_, sample)| sample.at);
        let Some(oldest) = oldest.map(|(digest, _)| digest.clone()) else {
            break;
        };
        made.remove(&oldest);
    }
    made.insert(
        account::digest(&ticket),
        Made {
            file: id,
            session: session.id,
            at: Instant::now(),
            bytes: bytes.into(),
        },
    );
    Ok(Json(Sample {
        url: format!("/v1/files/{id}/sample?ticket={ticket}"),
        expires_in_seconds: LIFE.as_secs(),
        start_ms,
    }))
}

/// Empty when there is no sound from there on.
async fn encode(pool: &PgPool, file: &LocalFile, start_ms: i64) -> Result<Vec<u8>> {
    let input = files::input(pool, file).await?;
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args(["-nostdin", "-v", "error", "-protocol_whitelist"])
        .arg(input.protocols())
        .args(["-format_whitelist", probe::FORMATS, "-threads", "2"])
        .args(["-ss", &format!("{}ms", start_ms), "-i"])
        .arg(&input)
        .args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-map_metadata", "-1"])
        .args(["-t", &SECONDS.to_string(), "-ac", "2", "-ar", "48000"])
        .args(["-c:a", "aac", "-b:a", "192k", "-f", "adts", "pipe:1"]);
    let bytes = probe::output(ffmpeg, BYTES_MAX)
        .await
        .map_err(ApiError::unavailable)?;
    // A share that went away is not a file without sound.
    input.whole().map_err(ApiError::unavailable)?;
    Ok(bytes.unwrap_or_default())
}

#[derive(Deserialize, JsonSchema)]
struct SampleAccess {
    ticket: String,
}

async fn read(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(SampleAccess { ticket }): Query<SampleAccess>,
    headers: HeaderMap,
) -> Result<Response> {
    let (session, bytes) = {
        let made = MADE.lock().unwrap_or_else(|e| e.into_inner());
        made.get(&account::digest(&ticket))
            .filter(|sample| sample.file == id && sample.at.elapsed() < LIFE)
            .map(|sample| (sample.session, sample.bytes.clone()))
            .ok_or_else(hidden)?
    };
    // The sign-in that made it must still be one of an administrator.
    let open: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM account_sessions s JOIN accounts a ON a.id=s.account_id
             WHERE s.id=$1 AND s.revoked_at IS NULL AND s.expires_at>clock_timestamp()
               AND NOT a.disabled AND a.is_admin)",
    )
    .bind(session)
    .fetch_one(&pool)
    .await?;
    if !open {
        return Err(unauthorized());
    }
    let size = bytes.len() as u64;
    let common = [
        (header::CONTENT_TYPE, "audio/aac"),
        (header::ACCEPT_RANGES, "bytes"),
        (header::CACHE_CONTROL, "private, no-store"),
    ];
    let Some(asked) = headers.get(header::RANGE) else {
        return Ok((common, bytes).into_response());
    };
    Ok(match asked.to_str().ok().and_then(|v| range(v, size)) {
        Some((from, to)) => (
            StatusCode::PARTIAL_CONTENT,
            common,
            [(header::CONTENT_RANGE, format!("bytes {from}-{to}/{size}"))],
            bytes.slice(from as usize..=to as usize),
        )
            .into_response(),
        None => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{size}"))],
        )
            .into_response(),
    })
}

#[cfg(test)]
mod tests {
    use super::begin;

    #[test]
    fn a_sample_begins_a_third_in_and_stays_inside() {
        assert_eq!(begin(Some(240_000)), 80_000);
        assert_eq!(begin(Some(36_000)), 6_000);
        assert_eq!(begin(Some(12_000)), 0);
        assert_eq!(begin(None), 0);
    }
}
