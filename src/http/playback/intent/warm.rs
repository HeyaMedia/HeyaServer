//! Speculative work has no ticket and cannot report progress. A cache miss
//! (including a switch on a different worker) takes the normal /next path.
use super::*;
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::Instant,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::sync::CancellationToken;
use transition::{Active, active, active_video, conflict, successor};

const TTL: Duration = Duration::from_secs(35);
static WORK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
static ENTRIES: LazyLock<Mutex<HashMap<Uuid, Entry>>> = LazyLock::new(Default::default);

struct Entry {
    nonce: u32,
    cancel: CancellationToken,
    expires: Instant,
    ready: Option<Warm>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(in super::super) struct Warm {
    position: i64,
    parent: Uuid,
    file: Uuid,
    stamp: String,
    plan: Plan,
    pub(in super::super) boundaries: Vec<i64>,
    variant: Option<usize>,
    first: Option<render::Chunk>,
}

impl Warm {
    pub(in super::super) fn matches(&self, file: Uuid, stamp: &str, plan: &Plan) -> bool {
        // A new plan has not read the keyframe origin yet.
        let mut candidate = plan.clone();
        candidate.copy.origin_us = self.plan.copy.origin_us;
        self.file == file && self.stamp == stamp && candidate == self.plan
    }

    pub(in super::super) fn reuse(
        &self,
        file: Uuid,
        stamp: &str,
        plan: &mut Plan,
        profile: &Profile,
    ) -> bool {
        if self.matches(file, stamp, plan) {
            *plan = self.plan.clone();
            return true;
        }
        // A sparse keyframe index changes a copy plan into a transcode.
        // Avoid indexing the same file twice if the exact fallback agrees.
        if matches!(plan.action, Action::Remux | Action::ConvertAudio) && plan.video.is_some() {
            let mut fallback = plan.clone();
            if fallback.keyframe_fallback(profile).is_ok() && self.matches(file, stamp, &fallback) {
                *plan = fallback;
                return true;
            }
        }
        false
    }

    pub(super) fn promote(self, play: &Play) {
        if let Some(chunk) = self.first {
            render::remember_first(play.playback.id, self.variant, chunk);
        }
    }
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/play/{id}/prepare",
        post_with(begin, |op| {
            active_video(op)
                .id("prepareNextVideo")
                .tag("Playback")
                .summary("Warm the next automatic transition without issuing a ticket")
                .response::<204, ()>()
                .response::<422, Json<Problem>>()
                .response::<429, Json<Problem>>()
        })
        .delete_with(release, |op| {
            active_video(op)
                .id("releaseNextVideo")
                .tag("Playback")
                .summary("Discard work for an upcoming transition")
                .response::<204, ()>()
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PrepareNext {
    preparation: u32,
    part_position_ms: i64,
    preferred_height: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct ReleaseNext {
    preparation: u32,
}

pub(in super::super) fn discard(id: Uuid) {
    ENTRIES.lock().unwrap().remove(&id);
}

fn remove(id: Uuid, nonce: u32) {
    let mut entries = ENTRIES.lock().unwrap();
    if entries.get(&id).is_some_and(|e| e.nonce == nonce) {
        entries.remove(&id);
    }
}

async fn release(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(input): Query<ReleaseNext>,
) -> Result<StatusCode> {
    active(&pool, &session, id).await?;
    remove(id, input.preparation);
    Ok(StatusCode::NO_CONTENT)
}

fn parent(current: &Active) -> Uuid {
    current.snapshot.runtime.revision
}

fn remaining(current: &Active, position: i64) -> Result<i64> {
    let duration = i64::try_from(current.plan.duration_ms).unwrap_or_default();
    if duration <= 0 || !(0..=duration).contains(&position) {
        return Err(bad("invalid_position"));
    }
    Ok(duration - position)
}

pub(super) fn take(
    id: Uuid,
    current: &Active,
    nonce: Option<u32>,
    position: Option<i64>,
) -> Result<Option<Warm>> {
    let entry = ENTRIES.lock().unwrap().remove(&id);
    let Some(nonce) = nonce else { return Ok(None) };
    let position = position.ok_or_else(|| bad("invalid_position"))?;
    let left = remaining(current, position)?;
    if current.state.transition().0 == Transition::NextPart && left > 1000 {
        return Err(conflict("playback_changed"));
    }
    let Some(mut entry) = entry.filter(|e| e.nonce == nonce && e.expires > Instant::now()) else {
        return Ok(None);
    };
    let Some(warm) = entry.ready.take() else {
        return Ok(None);
    };
    if position < warm.position || warm.parent != parent(current) {
        return Err(conflict("playback_changed"));
    }
    Ok(Some(warm))
}

async fn begin(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<PrepareNext>,
) -> Result<StatusCode> {
    let current = active(&pool, &session, id).await?;
    let left = remaining(&current, input.part_position_ms)?;
    let credits = if left > 45_000 && current.state.transition().0 == Transition::NextEpisode {
        let file = current.state.file_id;
        let src = source(&pool, &session, file).await?;
        crate::library::markers::for_file(&pool, file, &src.probe)
            .await?
            .iter()
            .any(|m| {
                m.kind == "credits"
                    && m.start_ms <= input.part_position_ms.saturating_add(3000)
                    && m.end_ms >= current.plan.duration_ms as i64 - 1000
            })
    } else {
        false
    };
    if left == 0 || left > 45_000 && !credits {
        return Err(bad("invalid_position"));
    }
    let busy = || ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy");
    let _slot = WORK.try_acquire().map_err(|_| busy())?;
    let nonce = input.preparation;
    let cancel = CancellationToken::new();
    {
        let mut entries = ENTRIES.lock().unwrap();
        if entries.contains_key(&id) || entries.len() >= 4 {
            return Err(busy());
        }
        entries.insert(
            id,
            Entry {
                nonce,
                cancel: cancel.clone(),
                expires: Instant::now() + TTL,
                ready: None,
            },
        );
    }
    let expiry = cancel.clone();
    let aborted = cancel.clone().drop_guard();
    tokio::spawn(async move {
        tokio::select! {
            _ = expiry.cancelled() => {},
            _ = tokio::time::sleep(TTL) => {},
        }
        let mut entries = ENTRIES.lock().unwrap();
        if entries
            .get(&id)
            .is_some_and(|e| e.cancel.is_cancelled() || e.expires <= Instant::now())
        {
            entries.remove(&id);
        }
    });
    let job = warm(&pool, &session, id, current, input);
    let result = tokio::select! {
        _ = cancel.cancelled() => return Err(conflict("playback_changed")),
        result = tokio::time::timeout(Duration::from_secs(12), job) =>
            result.unwrap_or_else(|_| Err(busy())),
    };
    let mut entries = ENTRIES.lock().unwrap();
    let entry = entries
        .get_mut(&id)
        .filter(|e| e.nonce == nonce && !cancel.is_cancelled())
        .ok_or_else(|| conflict("playback_changed"))?;
    match result {
        Ok(data) => entry.ready = Some(data),
        Err(error) => {
            entries.remove(&id);
            return Err(error);
        }
    }
    aborted.disarm();
    Ok(StatusCode::NO_CONTENT)
}

async fn warm(
    pool: &PgPool,
    session: &Session,
    id: Uuid,
    current: Active,
    input: PrepareNext,
) -> Result<Warm> {
    let snapshot = parent(&current);
    let pending = successor(pool, session, current.state, true, None).await?;
    let prepared = pending.prepared;
    let src = source(pool, session, prepared.file_id).await?;
    if src.file.stamp != prepared.stamp {
        return Err(conflict("rescan_required"));
    }
    let mut file = files::open(pool, &src.file).await?;
    let length = file.size();
    let media = file.input().await.map_err(ApiError::unavailable)?;
    let plan = &prepared.plan;
    let height = input.preferred_height.unwrap_or(u32::MAX);
    let variant = plan
        .renditions
        .iter()
        .position(|r| r.height <= height)
        .or_else(|| plan.renditions.len().checked_sub(1));
    let first = if prepared.boundaries.len() >= 2 {
        // Keep only one initial rendition. Never leave a speculative
        // encoder running, or a cache key addressable by a live ticket.
        let key = Uuid::new_v4();
        let chunk = render::chunk(key, 0, variant, &media, plan, &prepared.boundaries).await;
        render::clear(key);
        // A large copied segment is read again on the switch.
        Some(chunk.map_err(ApiError::unavailable)?).filter(|c| c.data.len() <= 32 << 20)
    } else {
        // Prime the file header and trailing index without keeping a handle.
        let mut block = vec![0; 256 * 1024];
        file.read(&mut block).await.map_err(ApiError::unavailable)?;
        if length > block.len() as u64 {
            file.seek(std::io::SeekFrom::End(-(block.len() as i64)))
                .await
                .map_err(ApiError::unavailable)?;
            file.read(&mut block).await.map_err(ApiError::unavailable)?;
        }
        None
    };
    if parent(&active(pool, session, id).await?) != snapshot {
        return Err(conflict("playback_changed"));
    }
    Ok(Warm {
        position: input.part_position_ms,
        parent: snapshot,
        file: prepared.file_id,
        stamp: prepared.stamp,
        plan: plan.clone(),
        boundaries: prepared.boundaries,
        variant,
        first,
    })
}
