use super::*;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/play/{id}/next",
            post_with(next, |op| {
                protected(op)
                    .id("nextVideo")
                    .tag("Playback")
                    .summary("Advance an active session to the next part or episode")
                    .response::<201, Json<Play>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/play/{id}/renew",
            post_with(renew, |op| {
                protected(op)
                    .id("renewVideo")
                    .tag("Playback")
                    .summary("Replace a live session at a file position")
                    .response::<201, Json<Play>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/play/{id}/quality",
            post_with(switch_quality, |op| {
                protected(op)
                    .id("changeVideoQuality")
                    .tag("Playback")
                    .summary("Stage playback at a different quality without closing the current session")
                    .response::<201, Json<Play>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/play/{id}/tracks",
            post_with(switch_tracks, |op| {
                protected(op)
                    .id("changeVideoTracks")
                    .tag("Playback")
                    .summary("Select audio and subtitles for an active session")
                    .response::<200, Json<Switched>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
            }),
        )
}

#[derive(sqlx::FromRow)]
pub(super) struct Active {
    pub state: DbJson<StateData>,
    pub snapshot: Value,
    pub plan: DbJson<Plan>,
    changed: bool,
    expired: bool,
}

pub(super) fn conflict(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code)
}

pub(super) async fn active(pool: &PgPool, session: &Session, id: Uuid) -> Result<Active> {
    let active = sqlx::query_as::<_, Active>(
        "SELECT p.plan->'_intent' AS state,p.plan->'_intent' AS snapshot,p.plan,f.stamp<>t.stamp AS changed,
             t.expires_at<=clock_timestamp() AS expired
         FROM playback p JOIN file_ticket t ON t.digest=p.ticket
         JOIN library_file f ON f.id=t.file_id JOIN library_access a ON a.library_id=f.library_id
         JOIN media_source s ON s.file_id=f.id AND s.item_id=(p.plan#>>'{_intent,item_id}')::uuid
         JOIN media_item i ON i.id=s.item_id AND i.library_id=f.library_id
         WHERE p.id=$1 AND t.session_digest=$2 AND a.account_id=$3 AND i.available
           AND p.plan ? '_intent' AND NOT f.retired AND f.missing_since IS NULL",
    )
    .bind(id)
    .bind(&session.digest)
    .bind(session.user)
    .fetch_one(pool)
    .await?;
    if active.expired {
        return Err(ApiError::new(StatusCode::GONE, "playback_expired"));
    }
    if active.changed {
        return Err(conflict("rescan_required"));
    }
    if active.state.parts.get(active.state.part_index).map(|p| p.file_id) != Some(active.state.file_id) {
        return Err(conflict("sequence_changed"));
    }
    Ok(active)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NextVideo {
    #[serde(default)]
    automatic: bool,
    preparation: Option<u32>,
    part_position_ms: Option<i64>,
}

async fn next(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<NextVideo>,
) -> Result<(StatusCode, Json<Play>)> {
    let current = active(&pool, &session, id).await?;
    let warm = if input.automatic {
        warm::take(id, &current, input.preparation, input.part_position_ms)?
    } else {
        discard(id);
        None
    };
    let pending = successor(&pool, &session, current.state.0, input.automatic, warm.as_ref()).await?;
    let prepared = &pending.prepared;
    let warm = warm.filter(|w| {
        w.matches(prepared.file_id, &prepared.stamp, &prepared.plan) && w.boundaries == prepared.boundaries
    });
    let play = pending.start(&pool, &session, Some((id, current.snapshot))).await?;
    if let Some(warm) = warm {
        warm.promote(&play);
    }
    Ok((StatusCode::CREATED, Json(play)))
}

pub(super) async fn successor(
    pool: &PgPool,
    session: &Session,
    state: StateData,
    automatic: bool,
    warm: Option<&Warm>,
) -> Result<Pending> {
    let (action, next) = state.transition();
    let item = next.ok_or_else(|| conflict("no_next"))?;
    let src = source(pool, session.user, state.file_id).await?;
    files::open(&src.file).await?;
    let (file_id, consecutive) = if action == Transition::NextPart {
        (
            Some(state.parts[state.part_index + 1].file_id),
            state.consecutive,
        )
    } else {
        if automatic {
            if !autoplay(pool, session.user).await? {
                return Err(conflict("autoplay_disabled"));
            }
            if state.consecutive >= AUTOPLAY_LIMIT {
                return Err(conflict("confirmation_required"));
            }
        }
        let current = sequence::select(
            pool,
            session.user,
            state.item_id,
            Intent::Episode,
            state.context,
        )
        .await?;
        if current.following != Some(item) {
            return Err(conflict("sequence_changed"));
        }
        (
            None,
            if automatic {
                state.consecutive + 1
            } else {
                0
            },
        )
    };
    let mut profile = state.profile;
    profile.allow_quality_fallback = true;
    // Stream indices are local to the old file, even for consecutive discs.
    let audio = state.audio_track.or_else(|| profile.audio_stream.and_then(|n| n.try_into().ok()));
    let sub = state.subtitle_track.or_else(|| profile.subtitle_stream.and_then(|n| n.try_into().ok()));
    profile.audio_stream = None;
    profile.subtitle_stream = None;
    let mut request = Request {
        item,
        intent: Intent::Start,
        context: state.context,
        file_id,
        profile,
        audio_track: None,
        subtitle_track: sub.filter(|&n| n == -1),
    };
    if let Some(file) = file_id {
        let next = source(pool, session.user, file).await?;
        request.audio_track = tracks::corresponding(&src.probe, &next.probe, "audio", audio);
        if request.subtitle_track.is_none() {
            request.subtitle_track = tracks::corresponding(&src.probe, &next.probe, "subtitle", sub);
        }
    }
    let pending = build(pool, session, request, Some(0), consecutive, warm).await?;
    if action == Transition::NextPart {
        let current = versions::choose(pool, session.user, state.item_id, Some(state.file_id), &pending.state.profile).await?;
        if pending.state.part_index != state.part_index + 1
            || current.parts.get(state.part_index).map(|p| p.file_id) != Some(state.file_id)
        {
            return Err(conflict("sequence_changed"));
        }
    }
    Ok(pending)
}

impl StateData {
    fn replay(self) -> Request {
        Request {
            item: self.item_id,
            intent: Intent::Start,
            context: self.context,
            file_id: Some(self.file_id),
            profile: self.profile,
            audio_track: self.audio_track,
            subtitle_track: self.subtitle_track,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RenewVideo {
    part_position_ms: i64,
    #[serde(default)]
    decoder_failed: bool,
}

async fn renew(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<RenewVideo>,
) -> Result<(StatusCode, Json<Play>)> {
    let current = active(&pool, &session, id).await?;
    discard(id);
    let mut state = current.state.0;
    state.profile.allow_quality_fallback = true;
    if input.decoder_failed && current.plan.action == Action::Direct
        || current.plan.reasons.iter().any(|r| r == "decoder_failed")
    {
        state.profile.compatible_stream();
    }
    let consecutive = state.consecutive;
    let pending = build(
        &pool,
        &session,
        state.replay(),
        Some(input.part_position_ms),
        consecutive,
        None,
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(pending.start(&pool, &session, Some((id, current.snapshot))).await?),
    ))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct QualityChange {
    quality: plan::Quality,
    part_position_ms: i64,
}

async fn switch_quality(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<QualityChange>,
) -> Result<(StatusCode, Json<Play>)> {
    let current = active(&pool, &session, id).await?;
    let state = current.state.0;
    let requested = (state.audio_track, state.subtitle_track);
    let selected = state.selected_tracks;
    let consecutive = state.consecutive;
    let mut request = state.replay();
    if current.plan.reasons.iter().any(|reason| reason == "decoder_failed") {
        request.profile.compatible_stream();
    }
    request.profile.quality = input.quality;
    if let Some((audio, subtitle)) = selected {
        request.audio_track = audio;
        request.subtitle_track = Some(subtitle.unwrap_or(-1));
    } else {
        // Older plans did not save resolved track IDs. Embedded stream IDs
        // are still available in the delivery plan.
        request.audio_track = current.plan.audio.and_then(|id| i32::try_from(id).ok()).or(request.audio_track);
        if current.plan.external_subtitle.is_none() {
            request.subtitle_track = Some(current.plan.subtitle.and_then(|id| i32::try_from(id).ok()).unwrap_or(-1));
        }
    }
    let mut pending = build(&pool, &session, request, Some(input.part_position_ms), consecutive, None).await?;
    (pending.state.audio_track, pending.state.subtitle_track) = requested;
    pending.staging_from = Some((id, current.snapshot));
    Ok((StatusCode::CREATED, Json(pending.start(&pool, &session, None).await?)))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TrackChange {
    audio_track: Option<i32>,
    subtitle_track: Option<i32>,
    part_position_ms: i64,
}

#[derive(Serialize, JsonSchema)]
struct Switched {
    reused: bool,
    plan: Plan,
    #[serde(flatten)]
    choices: tracks::Choices,
    replacement: Option<Play>,
}

async fn switch_tracks(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<TrackChange>,
) -> Result<Json<Switched>> {
    if input.audio_track.is_none() && input.subtitle_track.is_none() {
        return Err(bad("invalid_track"));
    }
    let current = active(&pool, &session, id).await?;
    discard(id);
    let consecutive = current.state.consecutive;
    let mut request = current.state.0.replay();
    request.profile.allow_quality_fallback = true;
    if current.plan.reasons.iter().any(|r| r == "decoder_failed") {
        request.profile.compatible_stream();
    }
    request.audio_track = input.audio_track.or(request.audio_track);
    request.subtitle_track = input.subtitle_track.or(request.subtitle_track);
    let pending = build(
        &pool,
        &session,
        request,
        Some(input.part_position_ms),
        consecutive,
        None,
    )
    .await?;
    let plan = pending.prepared.plan.clone();
    let reused = current.plan.action == Action::Direct
        && plan.action == Action::Direct
        && !tracks::needs_vtt(&current.plan)
        && !tracks::needs_vtt(&plan);
    let (choices, replacement) = if reused {
        let stored = stored_plan(&plan, Some(&pending.state))?;
        sqlx::query(
            "UPDATE playback p SET plan=CASE WHEN p.plan#>'{_intent,last_observed_at}' IS NULL THEN $1::jsonb
                ELSE jsonb_set($1::jsonb,'{_intent,last_observed_at}',p.plan#>'{_intent,last_observed_at}') END
             FROM file_ticket t,library_file f,library_access a
            WHERE p.id=$2 AND p.ticket=t.digest AND t.session_digest=$3 AND t.expires_at>now()
              AND t.file_id=f.id AND f.stamp=t.stamp AND NOT f.retired AND f.missing_since IS NULL
              AND f.library_id=a.library_id AND a.account_id=$4 AND p.plan->'_intent'=$5 RETURNING p.id",
        )
        .bind(DbJson(stored))
        .bind(id)
        .bind(&session.digest)
        .bind(session.user)
        .bind(current.snapshot)
        .fetch_optional(&pool)
        .await?.ok_or_else(|| conflict("playback_changed"))?;
        (pending.choices, None)
    } else {
        let replacement = pending.start(&pool, &session, Some((id, current.snapshot))).await?;
        (replacement.choices.clone(), Some(replacement))
    };
    Ok(Json(Switched {
        reused,
        plan,
        choices,
        replacement,
    }))
}
