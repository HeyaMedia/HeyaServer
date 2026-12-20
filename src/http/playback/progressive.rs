//! Sequential MP4 for a browser without a playlist player. Each seek gets
//! a replacement session, so FFmpeg never needs to index or cache the movie.
use super::*;
use axum::{
    body::{Body, Bytes},
    http::Method,
};
use std::io;
use tokio::{io::AsyncReadExt, sync::mpsc, time::timeout};

type Sender = mpsc::Sender<io::Result<Bytes>>;

pub(super) async fn serve(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
    method: Method,
) -> Result<Response> {
    let live = load(&pool, id, &key).await?;
    if !live.plan.fragmented() || key.rendition.is_some() {
        return Err(hidden());
    }
    let (_handle, path, _) = files::open(&live.file).await?;
    let headers = [
        (header::CONTENT_TYPE, "video/mp4"),
        (header::CACHE_CONTROL, "private, no-store"),
        (header::ACCEPT_RANGES, "none"),
        (header::HeaderName::from_static("x-accel-buffering"), "no"),
    ];
    if method == Method::HEAD {
        return Ok((headers, Body::empty()).into_response());
    }
    // A media element can request bytes=0-. This stream always starts at
    // the session offset and sends an ordinary 200 without a Content-Range.
    let launch = timeout(Duration::from_secs(30), render::stream(&path, &live.plan));
    tokio::pin!(launch);
    let pipe = loop {
        tokio::select! {
            result=&mut launch => match result {
                Ok(Ok(stream))=>break stream,
                _=>{
                    record_failure(&pool,id).await;
                    return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE,"conversion_failed"));
                }
            },
            _=tokio::time::sleep(Duration::from_secs(1))=>{load(&pool,id,&key).await?;}
        }
    };
    let digest = account::digest(&key.ticket);
    if !record(&pool, id, &digest, &pipe, 0).await? {
        return Err(hidden());
    }
    // Bounded buffering pushes back through stdout. Poll the ticket even
    // while the player is paused and stop FFmpeg if the player goes away.
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(deliver(pool, id, digest, pipe, tx));
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|result| (result, rx))
    });
    Ok((headers, Body::from_stream(stream)).into_response())
}

async fn record(
    pool: &PgPool,
    id: Uuid,
    digest: &[u8],
    pipe: &render::Pipe,
    bytes: i64,
) -> sqlx::Result<bool> {
    let rows = sqlx::query(
        "UPDATE playback p SET decoder=$3,encoder=$4,error_code=NULL,
        plan=CASE WHEN $6 AND NOT(p.plan->'reasons' ? 'pipeline_failover')
          THEN jsonb_set(p.plan,'{reasons}',(p.plan->'reasons') || '[\"pipeline_failover\"]'::jsonb) ELSE p.plan END,
        last_read_at=CASE WHEN $5>0 THEN clock_timestamp() ELSE p.last_read_at END,
        delivered_bytes=p.delivered_bytes+$5
        FROM file_ticket t JOIN login_session s ON s.digest=t.session_digest
        JOIN account u ON u.id=s.account_id JOIN library_file f ON f.id=t.file_id
        JOIN library_access a ON a.account_id=u.id AND a.library_id=f.library_id
        WHERE p.id=$1 AND p.ticket=t.digest AND t.digest=$2 AND u.enabled
        AND s.expires_at>now() AND t.expires_at>now() AND t.stamp=f.stamp
        AND NOT f.retired AND f.missing_since IS NULL",
    )
    .bind(id)
    .bind(digest)
    .bind(&pipe.decoder)
    .bind(&pipe.encoder)
    .bind(bytes)
    .bind(pipe.lease.as_ref().is_some_and(|l| l.retries > 0))
    .execute(pool)
    .await?;
    Ok(rows.rows_affected() == 1)
}

async fn record_failure(pool: &PgPool, id: Uuid) {
    if let Err(error) =
        sqlx::query("UPDATE playback SET error_code='conversion_failed' WHERE id=$1")
            .bind(id)
            .execute(pool)
            .await
    {
        tracing::warn!(%error,"could not record MP4 conversion failure");
    }
}

async fn deliver(pool: PgPool, id: Uuid, digest: Vec<u8>, mut pipe: render::Pipe, tx: Sender) {
    let mut pending = std::mem::take(&mut pipe.initial);
    let mut bytes = 0;
    let mut check = tokio::time::interval(Duration::from_secs(1));
    check.tick().await;
    let mut buffer = vec![0; 64 * 1024];
    let mut idle = tokio::time::Instant::now();
    loop {
        tokio::select! {
            biased;
            _=tx.closed()=>return,
            _=check.tick()=>{
                if !matches!(record(&pool,id,&digest,&pipe,bytes).await,Ok(true)) {
                    let _=tx.try_send(Err(io::Error::other("playback ended")));
                    return;
                }
                bytes=0;
                if idle.elapsed()>Duration::from_secs(120) {
                    // A client that stopped consuming bytes can pause for a
                    // long time. Do not penalize the encoder for backpressure.
                    if pending.is_empty() && let Some(lease) = &pipe.lease {
                        lease.failed().await;
                    }
                    record_failure(&pool, id).await;
                    let _ = tx.try_send(Err(io::Error::other("MP4 stream idle")));
                    return;
                }
            }
            permit=tx.reserve(),if !pending.is_empty()=>{
                let Ok(permit)=permit else{return};
                bytes+=pending.len() as i64;
                permit.send(Ok(std::mem::take(&mut pending)));
                idle=tokio::time::Instant::now();
            }
            chunk=pipe.stdout.read(&mut buffer),if pending.is_empty()=>match chunk{
                Ok(0)=>{
                    if let Ok(Ok(status))=timeout(Duration::from_secs(5),pipe.child.wait()).await
                        && status.success()
                    {
                        let _=record(&pool,id,&digest,&pipe,bytes).await;
                        return;
                    }
                    break;
                }
                Ok(n)=>pending=Bytes::copy_from_slice(&buffer[..n]),
                Err(_)=>break,
            },
        }
    }
    if let Some(lease) = &pipe.lease {
        lease.failed().await;
    }
    record_failure(&pool, id).await;
    let _ = tx.try_send(Err(io::Error::other("MP4 conversion stopped")));
}

pub(super) fn parse_time(value: &str) -> Option<u64> {
    let (time, ms) = value.split_once('.')?;
    if ms.len() != 3 {
        return None;
    }
    let mut fields = time.rsplit(':');
    let seconds = fields.next()?.parse::<u64>().ok()?;
    let minutes = fields.next()?.parse::<u64>().ok()?;
    let hours = fields.next().unwrap_or("0").parse::<u64>().ok()?;
    if hours > 9999 || minutes >= 60 || seconds >= 60 || fields.next().is_some() {
        return None;
    }
    Some(((hours * 60 + minutes) * 60 + seconds) * 1000 + ms.parse::<u64>().ok()?)
}

fn timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

// Both subtitle paths already return FFmpeg-normalized WebVTT. Keep cues
// crossing a seek, including their styling, and drop cues that have ended.
pub(super) fn rebase_subtitles(bytes: Vec<u8>, start: u64) -> Result<Vec<u8>> {
    if start == 0 {
        return Ok(bytes);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| bad("unsupported_subtitle"))?;
    let text = text.replace("\r\n", "\n");
    let mut out = String::new();
    for block in text.split("\n\n").filter(|block| !block.is_empty()) {
        let mut lines = block.lines();
        let Some(first) = lines.next() else { continue };
        if first.starts_with("WEBVTT")
            || first.starts_with("NOTE")
            || first == "STYLE"
            || first == "REGION"
        {
            out.push_str(block);
            out.push_str("\n\n");
            continue;
        }
        let (name, line) = if first.contains(" --> ") {
            (None, first)
        } else {
            (Some(first), lines.next().unwrap_or_default())
        };
        let Some((from, until)) = line.split_once(" --> ") else {
            continue;
        };
        let (end, settings) =
            until.split_at(until.find(char::is_whitespace).unwrap_or(until.len()));
        let (Some(a), Some(b)) = (parse_time(from), parse_time(end)) else {
            continue;
        };
        if b <= start {
            continue;
        }
        if let Some(name) = name {
            out.push_str(name);
            out.push('\n');
        }
        out.push_str(&format!(
            "{} --> {}{}\n",
            timestamp(a.saturating_sub(start)),
            timestamp(b - start),
            settings
        ));
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
    }
    Ok(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cues_are_relative_to_the_restarted_stream() {
        let src=b"WEBVTT\n\n00:01.000 --> 00:02.000\nEarlier\n\ncue-2\n00:02.000 --> 00:03.250 align:start\nNow\n\n01:13:59.999 --> 01:14:00.001\nLater\n";
        let Ok(bytes) = rebase_subtitles(src.to_vec(), 2500) else {
            panic!("valid WebVTT was rejected");
        };
        let result = String::from_utf8(bytes).unwrap();
        assert!(!result.contains("Earlier"));
        assert!(result.contains("cue-2\n00:00:00.000 --> 00:00:00.750 align:start\nNow"));
        assert!(result.contains("01:13:57.499 --> 01:13:57.501\nLater"));
    }
}
