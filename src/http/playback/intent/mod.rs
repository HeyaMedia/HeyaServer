//! Account-owned video sessions. Only an explicit start or transition issues a ticket.
mod page;
mod sequence;
mod transition;
mod versions;
mod warm;
pub(super) use warm::{Warm, discard};

use super::steps::Steps;
use super::*;
use crate::http::client::{Item, play_item, protected};
use sequence::Context;
use versions::{VideoPart, VideoVersion};

const AUTOPLAY_LIMIT: u32 = 3;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(page::routes())
        .merge(transition::routes())
        .merge(warm::routes())
        .api_route(
            "/v1/play",
            post_with(start_video, |op| {
                protected(op)
                    .id("playVideo")
                    .tag("Playback")
                    .summary("Start a movie, episode, season or series")
                    .response::<201, Json<Play>>()
                    .response::<503, Json<Problem>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/languages",
            get_with(languages, |op| {
                protected(op)
                    .id("playbackLanguages")
                    .tag("Playback")
                    .summary("List language preferences for video playback")
                    .response::<200, Json<tracks::Languages>>()
            }),
        )
}

/// The version of a title that a start would take.
pub(super) async fn version(
    pool: &PgPool,
    account: Uuid,
    title: Uuid,
    limits: &crate::rights::Limits,
) -> Result<Uuid> {
    let profile = Profile::default();
    let work = versions::choose(pool, account, title, None, &profile, limits).await?;
    let (index, _) = work.locate(0, None)?;
    Ok(work.parts[index].file_id)
}

async fn languages(_: Session) -> Json<tracks::Languages> {
    Json(tracks::languages())
}

#[derive(Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "VideoIntent")]
enum Intent {
    Resume,
    Start,
    Episode,
    Random,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "VideoRequest")]
struct Request {
    item: Uuid,
    intent: Intent,
    context: Option<Context>,
    file_id: Option<Uuid>,
    profile: Profile,
    audio_track: Option<i32>,
    subtitle_track: Option<i32>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "VideoPlayback")]
struct Play {
    item: Item,
    file_id: Uuid,
    playback: Started,
    part_index: usize,
    part_position_ms: i64,
    position_ms: i64,
    duration_ms: Option<i64>,
    parts: Vec<VideoPart>,
    versions: Vec<VideoVersion>,
    #[serde(flatten)]
    choices: tracks::Choices,
    up_next: UpNext,
    /// The sequence of an episode. Send it back to continue the same order.
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<Context>,
    /// The episode before this one in the sequence.
    #[serde(skip_serializing_if = "Option::is_none")]
    previous: Option<Item>,
}

#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Transition {
    None,
    NextPart,
    NextEpisode,
}

#[derive(Serialize, JsonSchema)]
struct UpNext {
    action: Transition,
    item: Option<Item>,
    show_at_ms: Option<i64>,
    autoplay: bool,
    countdown_seconds: u32,
    consecutive: u32,
    still_watching_after: u32,
    requires_confirmation: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct StateData {
    pub item_id: Uuid,
    file_id: Uuid,
    part_index: usize,
    parts: Vec<VideoPart>,
    context: Option<Context>,
    profile: Profile,
    audio_track: Option<i32>,
    subtitle_track: Option<i32>,
    selected_tracks: (Option<i32>, Option<i32>),
    consecutive: u32,
    following: Option<Uuid>,
    preceding: Option<Uuid>,
}

async fn autoplay(pool: &PgPool, user: Uuid) -> Result<bool> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id=$1 AND key='autoplay'")
            .bind(user)
            .fetch_optional(pool)
            .await?;
    Ok(value.as_deref().and_then(|raw| preference("autoplay", raw)) != Some("false"))
}

impl StateData {
    /// The profile that a client sends does not carry this.
    pub(super) fn quality_fallback(&self) -> bool {
        self.profile.allow_quality_fallback
    }

    pub(super) fn with_quality_fallback(mut self, allowed: bool) -> Self {
        self.profile.allow_quality_fallback = allowed;
        self
    }

    pub(super) fn issued(&self) -> (Option<i64>, Option<i64>, Option<Uuid>) {
        let part = &self.parts[self.part_index];
        (part.start_ms, part.duration_ms, self.transition().1)
    }

    fn transition(&self) -> (Transition, Option<Uuid>) {
        if self.part_index + 1 < self.parts.len() {
            (Transition::NextPart, Some(self.item_id))
        } else if let Some(next) = self.following {
            (Transition::NextEpisode, Some(next))
        } else {
            (Transition::None, None)
        }
    }
}

fn cue(prepared: &Prepared, action: Transition) -> Option<i64> {
    let duration = i64::try_from(prepared.plan.duration_ms)
        .ok()
        .filter(|n| *n > 0)?;
    match action {
        Transition::None => None,
        Transition::NextPart => Some(duration),
        Transition::NextEpisode => Some(
            prepared
                .markers
                .iter()
                .filter(|m| {
                    m.start_ms >= duration / 2
                        && crate::library::markers::closes(m, &prepared.markers, duration)
                })
                .map(|m| m.start_ms)
                .min()
                .unwrap_or_else(|| duration - (duration / 4).min(30_000)),
        ),
    }
}

struct Pending {
    item: Item,
    work: versions::Work,
    part_position_ms: i64,
    choices: tracks::Choices,
    prepared: Prepared,
    state: StateData,
    staging_from: Option<(Uuid, Snapshot)>,
}

async fn build(
    pool: &PgPool,
    session: &Session,
    request: Request,
    seek: Option<i64>,
    consecutive: u32,
    warm: Option<&Warm>,
) -> Result<Pending> {
    let mut steps = Steps::new("video, before the ticket");
    let selection = sequence::select(
        pool,
        session.user,
        request.item,
        request.intent,
        request.context,
    )
    .await?;
    steps.done("choose");
    let (item, mut work) = tokio::try_join!(
        play_item(pool, session.user, selection.item),
        versions::choose(
            pool,
            session.user,
            selection.item,
            request.file_id,
            &request.profile,
            &session.rights.limits,
        ),
    )?;
    steps.done("version");
    let resume = if matches!(request.intent, Intent::Resume | Intent::Episode) {
        item.resume_position.unwrap_or_default()
    } else {
        0
    };
    let (index, within) = work.locate(resume, request.file_id)?;
    let file_id = work.parts[index].file_id;
    // Ask for skip marks now: the answer comes while the rest is made ready.
    crate::library::markers::online::prefetch(pool, file_id);
    let src = source(pool, session, file_id).await?;
    steps.done("file");
    if src.probe["encrypted"] == true {
        return Err(bad("encrypted"));
    }
    let mut profile = request.profile.clone();
    profile.stream_start_ms = seek
        .unwrap_or(within)
        .try_into()
        .map_err(|_| bad("invalid_position"))?;
    let choices = tracks::choose(
        pool,
        session.user,
        file_id,
        &src.probe,
        &mut profile,
        request.audio_track,
        request.subtitle_track,
    )
    .await?;
    steps.done("tracks");
    let prepared = prepare_video(pool, file_id, src, &profile, warm).await?;
    steps.done("plan");
    if prepared.plan.video.is_none() {
        return Err(bad("not_playable"));
    }
    let duration = i64::try_from(prepared.plan.duration_ms)
        .ok()
        .filter(|n| *n > 0);
    if duration.is_some() {
        work.parts[index].duration_ms = duration;
        let mut start = Some(0i64);
        for part in &mut work.parts {
            part.start_ms = start;
            start = start
                .zip(part.duration_ms)
                .and_then(|(a, b)| a.checked_add(b));
        }
        work.duration_ms = start;
    }
    let position = seek.unwrap_or(within);
    if position < 0
        || seek.is_some() && duration.is_some_and(|d| position > d)
        || prepared.plan.fragmented() && duration.is_some_and(|d| position >= d)
    {
        return Err(bad("invalid_position"));
    }
    let part_position_ms = if duration.is_some_and(|d| position > d) {
        0
    } else {
        position
    };
    let state = StateData {
        item_id: selection.item,
        file_id,
        part_index: index,
        parts: work.parts.clone(),
        context: selection.context,
        profile: request.profile,
        audio_track: request.audio_track,
        subtitle_track: request.subtitle_track,
        selected_tracks: choices.selected(),
        consecutive,
        following: selection.following,
        preceding: selection.preceding,
    };
    Ok(Pending {
        item,
        work,
        part_position_ms,
        choices,
        prepared,
        state,
        staging_from: None,
    })
}

impl Pending {
    async fn start(
        self,
        pool: &PgPool,
        session: &Session,
        previous: Option<(Uuid, Snapshot)>,
    ) -> Result<Play> {
        let Self {
            item,
            work,
            part_position_ms,
            choices,
            prepared,
            state,
            staging_from,
        } = self;
        let (action, next) = state.transition();
        // Have the next episode's markers ready before it starts.
        if action == Transition::NextEpisode
            && let Some(id) = next
            && crate::library::markers::online::enabled(pool).await?
            && let Ok(work) = versions::choose(
                pool,
                session.user,
                id,
                None,
                &state.profile,
                &session.rights.limits,
            )
            .await
            && let Some(part) = work.parts.first()
        {
            crate::library::markers::online::prefetch(pool, part.file_id);
        }
        // Each card of an episode goes over its whole show.
        let card = async |id: Option<Uuid>| match id {
            Some(id) => play_item(pool, session.user, id).await.map(Some),
            None => Ok(None),
        };
        let (card, earlier) = tokio::try_join!(card(next), card(state.preceding))?;
        let context = state.context;
        let enabled = match action {
            Transition::NextPart => true,
            Transition::NextEpisode => autoplay(pool, session.user).await?,
            Transition::None => false,
        };
        let up_next = UpNext {
            action,
            item: card,
            show_at_ms: cue(&prepared, action),
            autoplay: enabled,
            countdown_seconds: if action == Transition::NextEpisode {
                10
            } else {
                0
            },
            consecutive: state.consecutive,
            still_watching_after: AUTOPLAY_LIMIT,
            requires_confirmation: enabled
                && action == Transition::NextEpisode
                && state.consecutive >= AUTOPLAY_LIMIT,
        };
        let position_ms = work.parts[state.part_index]
            .start_ms
            .unwrap_or_default()
            .saturating_add(part_position_ms);
        let scope = match &staging_from {
            Some((old, snapshot)) => PlayScope::Quality(&state, *old, snapshot),
            None => PlayScope::Video(&state),
        };
        let playback = prepared.issue(pool, session, scope, previous).await?;
        Ok(Play {
            item,
            file_id: state.file_id,
            playback,
            part_index: state.part_index,
            part_position_ms,
            position_ms,
            duration_ms: work.duration_ms,
            parts: work.parts,
            versions: work.versions,
            choices,
            up_next,
            context,
            previous: earlier,
        })
    }
}

async fn start_video(
    session: Session,
    State(pool): State<PgPool>,
    Json(request): Json<Request>,
) -> Result<(StatusCode, Json<Play>)> {
    let mut steps = Steps::new("video");
    let pending = build(&pool, &session, request, None, 0, None).await?;
    steps.done("prepare");
    let play = pending.start(&pool, &session, None).await?;
    steps.done("start");
    Ok((StatusCode::CREATED, Json(play)))
}
