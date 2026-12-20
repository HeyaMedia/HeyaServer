//! Explicit video chapters take precedence. Cross-episode evidence must
//! still point at current files in the same season when a player reads it.
mod audio;

use super::inventory::Source;
use anyhow::{Result, ensure};
use riverqueue::{Client, Job, JobArgs, WorkContext, WorkOutcome, Worker, WorkerTimeout};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Marker {
    #[schemars(extend("enum"=["intro","credits","recap"]))]
    pub kind: String,
    pub start_ms: i64,
    pub end_ms: i64,
    #[schemars(extend("enum"=["chapter","chromaprint"]))]
    pub origin: String,
}

fn millis(text: &Value) -> Option<i64> {
    let t = text.as_str()?.parse::<f64>().ok()?;
    (0.0..=172800.0)
        .contains(&t)
        .then(|| (t * 1000.).round() as i64)
}

fn chapters(probe: &Value) -> Vec<Marker> {
    let mut result = Vec::new();
    let duration = millis(&probe["format"]["duration"]).unwrap_or(i64::MAX);
    for chapter in probe["chapters"].as_array().into_iter().flatten() {
        let Some(title) = chapter["tags"]["title"].as_str() else {
            continue;
        };
        let lower = title.trim().to_lowercase();
        let kind = match lower.as_str() {
            "op" | "intro" | "opening" | "opening credits" | "opening theme" | "title sequence"
            | "オープニング" => "intro",
            "ed" | "credits" | "end credits" | "closing credits" | "ending" | "ending theme"
            | "エンディング" => "credits",
            "recap" | "previously" | "previously on" | "前回のあらすじ" => "recap",
            _ => continue,
        };
        let (Some(start_ms), Some(end_ms)) =
            (millis(&chapter["start_time"]), millis(&chapter["end_time"]))
        else {
            continue;
        };
        if end_ms <= start_ms || end_ms > duration || start_ms == 0 && end_ms == duration {
            continue;
        }
        result.push(Marker {
            kind: kind.into(),
            start_ms,
            end_ms,
            origin: "chapter".into(),
        });
    }
    result
}

pub async fn for_file(pool: &PgPool, file: Uuid, probe: &Value) -> sqlx::Result<Vec<Marker>> {
    let mut all = chapters(probe);
    let matches:Vec<Marker>=sqlx::query_as("SELECT m.kind,m.start_ms,m.end_ms,'chromaprint' origin
        FROM skip_marker m JOIN library_file f ON f.id=m.file_id AND f.stamp=m.stamp
        JOIN library_file other ON other.id=m.reference_id AND other.stamp=m.reference_stamp
        WHERE m.file_id=$1 AND f.library_id=other.library_id AND NOT f.retired AND NOT other.retired
        AND f.missing_since IS NULL AND other.missing_since IS NULL
        AND EXISTS(SELECT FROM media_source s JOIN media_item i ON i.id=s.item_id
            WHERE s.file_id=f.id AND i.parent_id=m.season_id AND i.available AND i.kind='episode')
        AND EXISTS(SELECT FROM media_source s JOIN media_item i ON i.id=s.item_id
            WHERE s.file_id=other.id AND i.parent_id=m.season_id AND i.available AND i.kind='episode')")
        .bind(file).fetch_all(pool).await?;
    for marker in matches {
        if all.iter().all(|c| {
            c.kind != marker.kind && (c.end_ms <= marker.start_ms || c.start_ms >= marker.end_ms)
        }) {
            all.push(marker);
        }
    }
    all.sort_unstable_by_key(|m| m.start_ms);
    Ok(all)
}

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "detect_markers")]
pub struct Detect {
    id: Uuid,
}
pub struct Detector(pub PgPool);

pub async fn queue(pool: &PgPool, tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<i64> {
    let jobs = Client::builder(pool.clone()).build()?;
    let result = jobs
        .insert(Detect { id })
        .opts(super::options().with_queue("markers").with_max_attempts(3))
        .tx(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO marker_run(job_id,library_id) VALUES($1,$2) ON CONFLICT DO NOTHING")
        .bind(result.id())
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(result.id())
}

#[derive(sqlx::FromRow)]
struct Episode {
    id: Uuid,
    number: i32,
    duration: Value,
    #[sqlx(flatten)]
    source: Source,
}
impl Episode {
    fn duration_ms(&self) -> i64 {
        millis(&self.duration).unwrap_or_default()
    }
}

type Evidence = BTreeMap<(Uuid, String), (Uuid, Marker)>;
fn record(evidence: &mut Evidence, id: Uuid, partner: Uuid, marker: Marker) {
    let key = (id, marker.kind.clone());
    if let Some((_, previous)) = evidence.get(&key)
        && previous.end_ms - previous.start_ms >= marker.end_ms - marker.start_ms
    {
        return;
    }
    evidence.insert(key, (partner, marker));
}

async fn season(pool: &PgPool, season: Uuid, job: i64) -> Result<i32> {
    // Multi-episode files and swapped editions are poor reference points.
    let rows:Vec<Episode>=sqlx::query_as("SELECT f.id,f.stamp,f.path,l.root_path,l.link_root,i.number,
        f.probe#>'{format,duration}' duration
        FROM media_item i JOIN media_source s ON i.id=s.item_id JOIN library_file f ON f.id=s.file_id
        JOIN library l ON l.id=f.library_id
        WHERE i.parent_id=$1 AND i.kind='episode' AND i.available AND i.number IS NOT NULL
        AND NOT f.retired AND f.missing_since IS NULL AND NOT f.probe ? 'error'
        AND f.probe->'streams' @> '[{\"codec_type\":\"audio\"},{\"codec_type\":\"video\"}]'::jsonb
        AND f.probe#>'{format,duration}' IS NOT NULL
        AND NOT EXISTS(SELECT FROM media_source t JOIN media_item j ON j.id=t.item_id
            WHERE t.file_id=f.id AND j.kind='episode' AND j.available AND j.id<>i.id)
        ORDER BY i.number,f.id")
        .bind(season).fetch_all(pool).await?;
    let rows: Vec<_> = rows.iter().filter(|e| e.duration_ms() >= 90_000).collect();
    if rows.len() < 2 {
        return Ok(0);
    }
    let mut previous: VecDeque<(&Episode, Arc<audio::Signature>)> = VecDeque::new();
    let mut evidence = Evidence::new();
    let mut failed = 0;
    for &episode in &rows {
        let result = audio::signature(pool, episode).await;
        sqlx::query("UPDATE marker_run SET processed=processed+1,reused=reused+$2,failed=failed+$3 WHERE job_id=$1")
            .bind(job).bind(i32::from(matches!(result,Ok((_,true))))).bind(i32::from(result.is_err())).execute(pool).await?;
        let Ok((signature, _)) = result else {
            failed += 1;
            continue;
        };
        let current = Arc::new(signature);
        for (reference, other) in &previous {
            if reference.number == episode.number || reference.source.stamp == episode.source.stamp
            {
                continue;
            }
            let (left, right) = (current.clone(), other.clone());
            let matches =
                tokio::task::spawn_blocking(move || audio::compare(&left, &right)).await?;
            for (here, there) in matches {
                if here.end_ms <= episode.duration_ms() && there.end_ms <= reference.duration_ms() {
                    record(&mut evidence, episode.id, reference.id, here);
                    record(&mut evidence, reference.id, episode.id, there);
                }
            }
        }
        if previous.len() == 2 {
            previous.pop_front();
        }
        previous.push_back((episode, current));
    }
    // A disconnected mount must not erase good results from an earlier run.
    if failed > 0 {
        return Ok(failed);
    }
    let stamps: BTreeMap<_, _> = rows.iter().map(|r| (r.id, &r.source.stamp)).collect();
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM skip_marker WHERE season_id=$1")
        .bind(season)
        .execute(&mut *tx)
        .await?;
    for ((id, _), (reference, m)) in &evidence {
        sqlx::query("INSERT INTO skip_marker(file_id,stamp,reference_id,reference_stamp,season_id,kind,start_ms,end_ms)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(file_id,kind) DO UPDATE SET stamp=excluded.stamp,
            reference_id=excluded.reference_id,reference_stamp=excluded.reference_stamp,season_id=excluded.season_id,
            start_ms=excluded.start_ms,end_ms=excluded.end_ms")
            .bind(id).bind(stamps[id]).bind(reference).bind(stamps[reference]).bind(season).bind(&m.kind)
            .bind(m.start_ms).bind(m.end_ms).execute(&mut *tx).await?;
    }
    sqlx::query("UPDATE marker_run SET detected=detected+$2 WHERE job_id=$1")
        .bind(job)
        .bind(evidence.len() as i32)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(0)
}

async fn detect(pool: &PgPool, job: &Job<Detect>) -> Result<()> {
    let seasons: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM media_item WHERE library_id=$1 AND kind='season' AND available ORDER BY id",
    )
    .bind(job.args.id)
    .fetch_all(pool)
    .await?;
    sqlx::query("UPDATE marker_run SET processed=0,failed=0,reused=0,detected=0 WHERE job_id=$1")
        .bind(job.id())
        .execute(pool)
        .await?;
    let mut failures = 0;
    for id in seasons {
        failures += season(pool, id, job.id()).await?;
    }
    ensure!(failures == 0, "marker_source_unavailable");
    Ok(())
}

impl Worker<Detect> for Detector {
    type Error = anyhow::Error;
    fn timeout(&self, _: &Job<Detect>) -> WorkerTimeout {
        WorkerTimeout::After(Duration::from_secs(6 * 3600))
    }
    async fn work(&self, ctx: WorkContext, job: Job<Detect>) -> Result<WorkOutcome> {
        tokio::select! {
            _=ctx.cancellation_token().cancelled()=>Ok(WorkOutcome::Cancel),
            result=detect(&self.0,&job)=>result.map(|_|WorkOutcome::Complete)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_named_chapters_with_valid_boundaries() {
        let input = serde_json::json!({"format":{"duration":"120"},"chapters":[
            {"start_time":"1.0","end_time":"12.34","tags":{"title":"OP"}},
            {"start_time":"12.34","end_time":"25.1","tags":{"title":"Recap"}},
            {"start_time":"30","end_time":"40","tags":{"title":"Opening the door"}},
            {"start_time":"111.3","end_time":"120.1","tags":{"title":"Credits"}},
            {"start_time":"93","end_time":"115","tags":{"title":"エンディング"}}
        ]});
        let result = chapters(&input);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].kind, "intro");
        assert_eq!(result[0].end_ms, 12340);
        assert_eq!(result[2].kind, "credits");
        assert_eq!(result[2].start_ms, 93000);
    }
}
