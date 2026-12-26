use super::*;

pub(super) fn active_video(op: TransformOperation<'_>) -> TransformOperation<'_> {
    protected(op)
        .response::<409, Json<Problem>>()
        .response::<410, Json<Problem>>()
        .response::<503, Json<Problem>>()
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/play/{id}/next",
            post_with(next, |op| {
                active_video(op)
                    .id("nextVideo")
                    .tag("Playback")
                    .summary("Advance an active session to the next part or episode")
                    .response::<201, Json<Play>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/play/{id}/previous",
            post_with(previous, |op| {
                active_video(op)
                    .id("previousVideo")
                    .tag("Playback")
                    .summary("Return an active session to the previous episode")
                    .response::<201, Json<Play>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/play/{id}/renew",
            post_with(renew, |op| {
                active_video(op)
                    .id("renewVideo")
                    .tag("Playback")
                    .summary("Replace a live session at a file position")
                    .response::<201, Json<Play>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/play/{id}/quality",
            post_with(switch_quality, |op| {
                active_video(op)
                    .id("changeVideoQuality")
                    .tag("Playback")
                    .summary(
                        "Stage playback at a different quality without closing the current session",
                    )
                    .response::<201, Json<Play>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/play/{id}/tracks",
            post_with(switch_tracks, |op| {
                active_video(op)
                    .id("changeVideoTracks")
                    .tag("Playback")
                    .summary("Select audio and subtitles for an active session")
                    .response::<200, Json<Switched>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
}

pub(super) struct Active {
    pub state: StateData,
    pub snapshot: Snapshot,
    pub plan: Plan,
}

pub(super) fn conflict(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code)
}

pub(super) async fn active(pool: &PgPool, session: &Session, id: Uuid) -> Result<Active> {
    let row: Option<(Observation, Uuid, Uuid, Option<String>)> =
        sqlx::query_as(files::active_ticket!(
            "SELECT p.last_observed_at,p.file_id,p.entity_id,subtitle.stamp",
            "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND p.entity_id IS NOT NULL"
        ))
        .bind(id)
        .bind(session.id)
        .bind(&session.digest)
        .fetch_optional(pool)
        .await?;
    let Some((observed, file_id, entity, subtitle_stamp)) = row else {
        let reason: Option<(bool, bool)> = sqlx::query_as(
            "SELECT p.expires_at<=clock_timestamp(),p.file_stamp<>f.content_stamp
             FROM playback_sessions p JOIN account_sessions s ON s.id=p.account_session_id AND s.account_id=p.account_id
             JOIN accounts a ON a.id=s.account_id JOIN library_files f ON f.id=p.file_id
             JOIN library_paths root ON root.id=f.library_path_id JOIN libraries l ON l.id=root.library_id
             JOIN library_access g ON g.account_id=a.id AND g.library_id=l.id
             JOIN entity_files link ON link.file_id=f.id AND link.entity_id=p.entity_id
             JOIN entities e ON e.id=link.entity_id AND e.library_id=l.id AND e.available
             WHERE p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND s.revoked_at IS NULL
               AND s.expires_at>clock_timestamp() AND NOT a.disabled AND l.removed_at IS NULL AND f.status='ok'",
        )
        .bind(id).bind(session.id).bind(&session.digest).fetch_optional(pool).await?;
        return Err(match reason {
            Some((true, _)) => ApiError::new(StatusCode::GONE, "playback_expired"),
            Some((_, true)) => conflict("rescan_required"),
            _ => hidden(),
        });
    };
    recall(pool, id).await?;
    let runtime = live::require(id)?;
    runtime.check_subtitle_stamp(subtitle_stamp.as_deref())?;
    let state = runtime.video.clone().ok_or_else(hidden)?;
    if state.item_id != entity
        || state.file_id != file_id
        || state.parts.get(state.part_index).map(|part| part.file_id) != Some(file_id)
    {
        return Err(conflict("sequence_changed"));
    }
    Ok(Active {
        state,
        plan: runtime.plan.clone(),
        snapshot: Snapshot { observed, runtime },
    })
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
    let pending = successor(
        &pool,
        &session,
        current.state,
        input.automatic,
        warm.as_ref(),
    )
    .await?;
    let prepared = &pending.prepared;
    let warm = warm.filter(|w| {
        w.matches(prepared.file_id, &prepared.stamp, &prepared.plan)
            && w.boundaries == prepared.boundaries
    });
    let play = pending
        .start(&pool, &session, Some((id, current.snapshot)))
        .await?;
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
    let src = source(pool, session, state.file_id).await?;
    files::open(pool, &src.file).await?;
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
        (None, if automatic { state.consecutive + 1 } else { 0 })
    };
    let mut request = episode(&state, item);
    request.file_id = file_id;
    // Stream indices are local to the old file, even for consecutive discs.
    if let Some(file) = file_id {
        let audio = state
            .audio_track
            .or_else(|| state.profile.audio_stream.and_then(|n| n.try_into().ok()));
        let next = source(pool, session, file).await?;
        request.audio_track = tracks::corresponding(&src.probe, &next.probe, "audio", audio);
        if request.subtitle_track.is_none() {
            request.subtitle_track =
                tracks::corresponding(&src.probe, &next.probe, "subtitle", subtitle(&state));
        }
    }
    let pending = build(pool, session, request, Some(0), consecutive, warm).await?;
    if action == Transition::NextPart {
        let current = versions::choose(
            pool,
            session.user,
            state.item_id,
            Some(state.file_id),
            &pending.state.profile,
            &session.rights.limits,
        )
        .await?;
        if pending.state.part_index != state.part_index + 1
            || current.parts.get(state.part_index).map(|p| p.file_id) != Some(state.file_id)
        {
            return Err(conflict("sequence_changed"));
        }
    }
    Ok(pending)
}

/// The subtitle that the viewer chose, or else the one that played.
fn subtitle(state: &StateData) -> Option<i32> {
    state.subtitle_track.or_else(|| {
        state
            .profile
            .subtitle_stream
            .and_then(|n| n.try_into().ok())
    })
}

/// Another title of the sequence. Only Off carries over: the languages of the
/// account choose the tracks of the new file.
fn episode(state: &StateData, item: Uuid) -> Request {
    let mut profile = state.profile.clone();
    profile.allow_quality_fallback = true;
    profile.audio_stream = None;
    profile.subtitle_stream = None;
    Request {
        item,
        intent: Intent::Start,
        context: state.context,
        file_id: None,
        profile,
        audio_track: None,
        subtitle_track: subtitle(state).filter(|&n| n == -1),
    }
}

async fn previous(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<(StatusCode, Json<Play>)> {
    let current = active(&pool, &session, id).await?;
    discard(id);
    let state = current.state;
    let item = state.preceding.ok_or_else(|| conflict("no_previous"))?;
    let selection = sequence::select(
        &pool,
        session.user,
        state.item_id,
        Intent::Episode,
        state.context,
    )
    .await?;
    if selection.preceding != Some(item) {
        return Err(conflict("sequence_changed"));
    }
    let request = episode(&state, item);
    let pending = build(&pool, &session, request, Some(0), 0, None).await?;
    let play = pending
        .start(&pool, &session, Some((id, current.snapshot)))
        .await?;
    Ok((StatusCode::CREATED, Json(play)))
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

    fn replay_selected(self) -> Request {
        let (audio, subtitle) = self.selected_tracks;
        let mut request = self.replay();
        request.audio_track = audio;
        request.subtitle_track = Some(subtitle.unwrap_or(-1));
        request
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
    let mut state = current.state;
    state.profile.allow_quality_fallback = true;
    if input.decoder_failed
        && (current.plan.action == Action::Direct || current.plan.copies_video())
        || current.plan.reasons.iter().any(|r| r == "decoder_failed")
    {
        state.profile.compatible_stream();
    }
    let requested = (state.audio_track, state.subtitle_track);
    let consecutive = state.consecutive;
    let mut pending = build(
        &pool,
        &session,
        state.replay_selected(),
        Some(input.part_position_ms),
        consecutive,
        None,
    )
    .await?;
    (pending.state.audio_track, pending.state.subtitle_track) = requested;
    Ok((
        StatusCode::CREATED,
        Json(
            pending
                .start(&pool, &session, Some((id, current.snapshot)))
                .await?,
        ),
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
    let state = current.state;
    let requested = (state.audio_track, state.subtitle_track);
    let consecutive = state.consecutive;
    let mut request = state.replay_selected();
    if current
        .plan
        .reasons
        .iter()
        .any(|reason| reason == "decoder_failed")
    {
        request.profile.compatible_stream();
    }
    request.profile.quality = input.quality;
    let mut pending = build(
        &pool,
        &session,
        request,
        Some(input.part_position_ms),
        consecutive,
        None,
    )
    .await?;
    (pending.state.audio_track, pending.state.subtitle_track) = requested;
    pending.staging_from = Some((id, current.snapshot));
    Ok((
        StatusCode::CREATED,
        Json(pending.start(&pool, &session, None).await?),
    ))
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
    let (item, before) = (current.state.item_id, current.state.selected_tracks);
    let mut request = current.state.replay();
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
        let snapshot = current.snapshot;
        let _mutation = snapshot.runtime.mutation.lock().await;
        snapshot.current(id)?;
        let mut tx = pool.begin().await?;
        let file: Uuid = sqlx::query_scalar(files::active_ticket!("SELECT f.id",
            "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND p.last_observed_at IS NOT DISTINCT FROM $4
             AND p.mode='direct' AND p.file_stamp=$5 FOR UPDATE OF p"))
            .bind(id).bind(session.id).bind(&session.digest).bind(snapshot.observed).bind(&pending.prepared.stamp)
            .fetch_optional(&mut *tx).await?.ok_or_else(playback_changed)?;
        let selected = sqlx::query_as::<_, (Option<Uuid>, Option<Uuid>, Option<String>)>(
            "SELECT au.id,sub.id,sub.codec FROM library_files f
             LEFT JOIN file_streams au ON au.file_id=f.id AND au.kind='audio' AND au.source='embedded' AND au.stream_index=$2
             LEFT JOIN file_streams sub ON sub.file_id=f.id AND sub.kind='subtitle' AND sub.source='embedded' AND sub.stream_index=$3
             WHERE f.id=$1 AND ($2::integer IS NULL OR au.id IS NOT NULL) AND ($3::integer IS NULL OR sub.id IS NOT NULL)",
        )
        .bind(file).bind(plan.audio.map(|index| index as i32)).bind(plan.subtitle.map(|index| index as i32))
        .fetch_optional(&mut *tx).await?.ok_or_else(playback_changed)?;
        sqlx::query("UPDATE playback_sessions SET audio_stream_id=$2,subtitle_stream_id=$3,subtitle_codec=$4,audio_codec=$5 WHERE id=$1")
            .bind(id).bind(selected.0).bind(selected.1).bind(selected.2).bind(&plan.audio_codec)
            .execute(&mut *tx).await?;
        saved::revise(&mut tx, id, &plan, &pending.state, &snapshot.runtime.issued).await?;
        tx.commit().await?;
        live::revise(id, &snapshot.runtime, plan.clone(), pending.state);
        (pending.choices, None)
    } else {
        let replacement = pending
            .start(&pool, &session, Some((id, current.snapshot)))
            .await?;
        (replacement.choices.clone(), Some(replacement))
    };
    let picked = choices.picked(before, (input.audio_track, input.subtitle_track));
    // The tracks have switched; a choice that cannot be saved must not undo that.
    if languages::remember(&pool, session.user, item, picked)
        .await
        .is_err()
    {
        tracing::warn!(%item, "could not keep the track choice");
    }
    Ok(Json(Switched {
        reused,
        plan,
        choices,
        replacement,
    }))
}
