//! Start one track or chapter. Reading a sequence and issuing a ticket does
//! not select the queue entry. Both decks can stay live during a transition.
mod analyze;
mod offline;

use super::encoded;
use super::steps::Steps;
use super::*;
use crate::http::{
    client::{
        Audible, Item, audible, audio_item, audio_label, copy_files, picked_file, preferred_file,
        reading::Chapter,
    },
    profile::{playback_queue, queued_song},
};
use axum::http::HeaderMap;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/play/audio",
            post_with(start_audio, |op| {
                protected(op)
                    .id("playAudio")
                    .tag("Playback")
                    .summary("Start or preload a track or audiobook chapter")
                    .response::<201, Json<AudioPlay>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/play/audio/prepare",
            post_with(offline::prepare_downloads, |op| {
                protected(op)
                    .id("prepareSongs")
                    .tag("Playback")
                    .summary("Describe up to 20 songs to keep on the client's disk")
                    .response::<200, Json<offline::PreparedSongs>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/songs/analyze",
            post_with(analyze::analyze_songs, |op| {
                protected(op)
                    .id("analyzeSongs")
                    .tag("Playback")
                    .summary("Measure up to 20 songs that are about to play, and say what is known")
                    .response::<200, Json<analyze::AnalyzedSongs>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/play/audio/order",
            post_with(audio_order, |op| {
                protected(op)
                    .id("audioOrder")
                    .tag("Playback")
                    .summary("Refresh the listening order without opening a stream")
                    .response::<200, Json<AudioOrder>>()
                    .response::<422, Json<Problem>>()
            }),
        )
}

#[derive(Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum AudioIntent {
    Start,
    Resume,
}

#[derive(Default, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Repeat {
    #[default]
    Off,
    One,
    All,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Order {
    Queue,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AudioRequest {
    #[serde(flatten)]
    order: AudioOrderRequest,
    profile: Profile,
    /// The song is prepared before the one that plays has ended. Its answer
    /// may take a few seconds longer, for the volume of a song played first.
    #[serde(default)]
    preload: bool,
    /// Play this file of the song or chapter and no other, as a party does.
    file_id: Option<Uuid>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AudioOrderRequest {
    item: Uuid,
    /// Optional track in an album or chapter in a book.
    member: Option<Uuid>,
    intent: AudioIntent,
    /// Follow the visible profile queue instead of the album or book.
    context: Option<Order>,
    #[serde(default)]
    repeat: Repeat,
}

#[derive(Serialize, JsonSchema)]
struct AudioContext {
    kind: &'static str,
    id: Option<Uuid>,
    purpose: Option<&'static str>,
    revision: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct AudioPlay {
    item: Item,
    file_id: Uuid,
    chapter: Option<Chapter>,
    playback: Started,
    /// Milliseconds within the track or chapter.
    position_ms: i64,
    /// Absolute seek position in the file, including the chapter offset.
    file_position_ms: i64,
    #[serde(flatten)]
    order: AudioOrder,
    quality: AudioQuality,
    loudness: loudness::Loudness,
    gapless: loudness::Gapless,
    /// Where a track is audible. Chapters have no values.
    audible: Audible,
    /// How the song begins and ends, where that is measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    edges: Option<crate::sonic::edges::Known>,
}

#[derive(Serialize, JsonSchema)]
struct AudioOrder {
    context: AudioContext,
    member: Uuid,
    index: usize,
    total: usize,
    previous_id: Option<Uuid>,
    next_id: Option<Uuid>,
}

struct Sequence {
    context: AudioContext,
    ids: Vec<Uuid>,
    index: usize,
    /// The file the listener chose for the queued track.
    chosen: Option<Uuid>,
}

impl Sequence {
    fn new(kind: &'static str, root: Uuid, ids: Vec<Uuid>, member: Option<Uuid>) -> Result<Self> {
        let index = match member {
            Some(id) => ids.iter().position(|v| *v == id).ok_or_else(hidden)?,
            None if ids.is_empty() => return Err(bad("missing_source")),
            None => 0,
        };
        Ok(Self {
            context: AudioContext {
                kind,
                id: Some(root),
                purpose: (kind == "album").then_some("album_playback"),
                revision: None,
            },
            ids,
            index,
            chosen: None,
        })
    }

    fn neighbors(&self, repeat: Repeat) -> (Option<Uuid>, Option<Uuid>) {
        match repeat {
            Repeat::One => (Some(self.ids[self.index]), Some(self.ids[self.index])),
            Repeat::All => {
                let n = self.ids.len();
                (
                    Some(self.ids[(self.index + n - 1) % n]),
                    Some(self.ids[(self.index + 1) % n]),
                )
            }
            Repeat::Off => (
                self.index.checked_sub(1).map(|i| self.ids[i]),
                self.ids.get(self.index + 1).copied(),
            ),
        }
    }

    fn snapshot(self, repeat: Repeat) -> AudioOrder {
        let (previous_id, next_id) = self.neighbors(repeat);
        AudioOrder {
            member: self.ids[self.index],
            index: self.index,
            total: self.ids.len(),
            context: self.context,
            previous_id,
            next_id,
        }
    }

    async fn album(pool: &PgPool, user: Uuid, req: &AudioOrderRequest) -> Result<Self> {
        // Use the entire playable album, including discs outside the client's page.
        let (albums, hidden_tracks) =
            crate::http::client::album_copies(pool, user, req.item).await?;
        // An album of music starts at its first song, also on a resume.
        let ids = sqlx::query_scalar::<_, Uuid>(
            "SELECT i.id
             FROM entities root JOIN libraries l ON l.id=root.library_id AND l.removed_at IS NULL
             JOIN library_access a ON a.library_id=root.library_id
             JOIN entities i ON i.parent_id=root.id AND i.library_id=root.library_id
             JOIN music_tracks t ON t.id=i.id
             WHERE root.id=ANY($1) AND a.account_id=$2 AND root.kind='album' AND root.available
               AND i.id NOT IN (SELECT unnest($3::uuid[])) AND i.available AND i.kind='track' AND EXISTS (
                 SELECT FROM entity_files link JOIN library_files f ON f.id=link.file_id
                 JOIN library_paths path ON path.id=f.library_path_id AND path.library_id=i.library_id
                 WHERE link.entity_id=i.id AND f.class='primary' AND f.status='ok')
             ORDER BY t.disc_number,t.track_number,i.display_title,i.id",
        )
        .bind(albums)
        .bind(user)
        .bind(hidden_tracks)
        .fetch_all(pool)
        .await?;
        Self::new("album", req.item, ids, req.member)
    }

    async fn queue(pool: &PgPool, user: Uuid, req: &AudioOrderRequest) -> Result<Self> {
        let (ids, album, revision, files) = playback_queue(pool, user).await?;
        let mut order = Self::new("queue", req.item, ids, Some(req.member.unwrap_or(req.item)))?;
        order.chosen = files.get(&order.ids[order.index]).copied();
        order.context.id = None;
        order.context.purpose = album.then_some("album_playback");
        order.context.revision = Some(revision);
        Ok(order)
    }
}

#[derive(Clone, Serialize, JsonSchema)]
struct AudioFormat {
    codec: String,
    sample_rate: Option<u32>,
    bit_depth: Option<u32>,
    channels: Option<u32>,
    channel_layout: Option<String>,
    bit_rate: Option<u32>,
    label: String,
}

#[derive(Serialize, JsonSchema)]
struct AudioQuality {
    source: AudioFormat,
    delivered: AudioFormat,
    /// The original encoded audio reaches the client without conversion.
    original_audio: bool,
}

impl AudioQuality {
    fn from_stream(stream: &Value, plan: &Plan) -> Self {
        let codec = plan.audio_codec.clone();
        let sample_rate = plan::positive(&stream["sample_rate"]);
        let bit_depth = plan::bit_depth(stream);
        let source = AudioFormat {
            label: audio_label(
                &codec,
                bit_depth,
                sample_rate,
                plan::positive(&stream["bit_rate"]),
            ),
            codec,
            sample_rate,
            bit_depth,
            channels: plan::positive(&stream["channels"]),
            channel_layout: stream["channel_layout"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            bit_rate: plan::positive(&stream["bit_rate"]),
        };
        let delivered = if plan.copy_audio {
            source.clone()
        } else {
            AudioFormat {
                codec: "aac".into(),
                sample_rate: plan.audio_sample_rate,
                bit_depth: None,
                channels: Some(plan.channels),
                channel_layout: None,
                bit_rate: Some(plan.kbps * 1000),
                label: audio_label("aac", None, plan.audio_sample_rate, Some(plan.kbps * 1000)),
            }
        };
        Self {
            source,
            delivered,
            original_audio: plan.copy_audio,
        }
    }
}

impl AudioQuality {
    fn encoded(&mut self, info: encoded::Info, kbps: u32) {
        self.delivered = AudioFormat {
            codec: "aac".into(),
            sample_rate: Some(info.sample_rate),
            bit_depth: None,
            channels: Some(info.channels),
            channel_layout: None,
            bit_rate: Some(kbps * 1000),
            label: audio_label("aac", None, Some(info.sample_rate), Some(kbps * 1000)),
        };
        self.original_audio = false;
    }
}

/// The request for the song that follows, as the player will make it.
fn order_after(selection: &Selection, req: &AudioRequest) -> Option<AudioOrderRequest> {
    let next = selection.order.neighbors(req.order.repeat).1?;
    if next == selection.id || selection.chapter.is_some() {
        return None;
    }
    let queued = req.order.context.is_some();
    let item = match (queued, selection.order.context.kind) {
        (true, _) => next,
        (false, "album") => selection.order.context.id?,
        _ => return None,
    };
    Some(AudioOrderRequest {
        item,
        member: Some(next),
        intent: AudioIntent::Start,
        context: queued.then_some(Order::Queue),
        repeat: req.order.repeat,
    })
}

struct Candidate {
    file_id: Uuid,
    /// The track that holds the file: the song, or a copy of it that was picked.
    owner: Uuid,
    source: Source,
    plan: Plan,
    pending: bool,
    /// Part of the edition that the album lists first.
    preferred: bool,
    /// The player cannot read this file and gets a converted copy. The plan is
    /// for a player like it that can.
    converted: Option<Profile>,
}

impl Candidate {
    fn stream(&self) -> &Value {
        let Some(stream) = self.source.probe["streams"].as_array().and_then(|streams| {
            streams
                .iter()
                .find(|s| s["index"].as_u64() == self.plan.audio.map(u64::from))
        }) else {
            return &Value::Null;
        };
        stream
    }

    fn rank(&self, item: Uuid) -> (bool, bool, bool, u32, u32, u32, bool, bool, bool) {
        let stream = self.stream();
        let codec = self.plan.audio_codec.as_str();
        (
            self.converted.is_none(),
            self.plan.copy_audio,
            matches!(codec, "flac" | "alac" | "wavpack" | "ape") || codec.starts_with("pcm_"),
            plan::bit_depth(stream).unwrap_or_default(),
            plan::positive(&stream["sample_rate"]).unwrap_or_default(),
            plan::positive(&stream["bit_rate"]).unwrap_or_default(),
            self.preferred,
            self.owner == item,
            self.plan.action == Action::Direct,
        )
    }
}

/// How this device would play one file, or why it cannot.
async fn consider(
    pool: &PgPool,
    session: &Session,
    file_id: Uuid,
    pending: bool,
    profile: &Profile,
) -> Result<std::result::Result<Candidate, &'static str>> {
    let source = source(pool, session, file_id).await?;
    if source.probe["encrypted"] == true {
        return Ok(Err("encrypted"));
    }
    let extension = source.file.path.rsplit('.').next().unwrap_or_default();
    // A player of whole files takes a smaller copy, not a converted stream:
    // its music limit is applied where the copy is made.
    let mut limits = source.limits;
    if profile.seekable_files_only() {
        limits.max_music_kbps = None;
    }
    let mut converted = None;
    let mut plan = plan::decide(&source.probe, profile, extension, &limits);
    if matches!(plan, Err("no_compatible_output"))
        && let Some(other) = profile.with_copy(&source.probe, extension)
    {
        plan = plan::decide(&source.probe, &other, extension, &limits);
        converted = Some(other);
    }
    let plan = match plan {
        Ok(p) if p.audio.is_some() && p.video.is_none() => p,
        Ok(_) => return Ok(Err("not_playable")),
        Err("invalid_profile") => return Err(bad("invalid_profile")),
        Err(error) => return Ok(Err(error)),
    };
    Ok(Ok(Candidate {
        file_id,
        owner: Uuid::nil(),
        source,
        plan,
        pending,
        preferred: false,
        converted,
    }))
}

/// The file that the listener asked for, if this device can play it.
async fn asked(
    pool: &PgPool,
    session: &Session,
    file_id: Uuid,
    pending: bool,
    profile: &Profile,
) -> Option<Candidate> {
    let found = consider(pool, session, file_id, pending, profile)
        .await
        .ok()?
        .ok()?;
    files::open(pool, &found.source.file).await.ok()?;
    Some(found)
}

/// The file to play. A track takes the file chosen for the queued song, then the
/// file the account picked for the song, while that file plays. Otherwise it
/// takes the best quality among its own files and those of its copies, with the
/// preferred edition first among equal files. A file that the request names is
/// the only one it takes.
async fn choose(
    pool: &PgPool,
    session: &Session,
    selection: &Selection,
    profile: &Profile,
) -> Result<Candidate> {
    let item = selection.id;
    let chapter = selection.chapter.as_ref().map(|c| c.file_id);
    if selection.only.is_some() && chapter.is_some() && chapter != selection.only {
        return Err(hidden());
    }
    let file = selection.only.or(chapter);
    let mut ids = sqlx::query_as::<_, (Uuid, bool)>(
        "SELECT f.id,f.probed_at IS NULL FROM entity_files link JOIN entities i ON i.id=link.entity_id
         JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.library_id=i.library_id
         JOIN library_files f ON f.id=link.file_id
         JOIN library_paths path ON path.id=f.library_path_id AND path.library_id=i.library_id
         WHERE i.available AND i.id=$1 AND a.account_id=$2 AND ($3::uuid IS NULL OR f.id=$3)
           AND f.class='primary' AND f.status='ok' ORDER BY link.part_number,f.id",
    )
    .bind(item)
    .bind(session.user)
    .bind(file)
    .fetch_all(pool)
    .await?;
    if selection.only.is_some() {
        let &(file_id, pending) = ids.first().ok_or_else(hidden)?;
        let mut found = consider(pool, session, file_id, pending, profile)
            .await?
            .map_err(super::refused)?;
        files::open(pool, &found.source.file).await?;
        found.owner = item;
        return Ok(found);
    }
    // A file that fails is left out below, so that it cannot fail the request
    // while another file can play.
    let several = ids.len() > 1;
    if let Some(at) = ids
        .iter()
        .position(|row| Some(row.0) == selection.order.chosen)
    {
        let (file_id, pending) = ids.remove(at);
        if let Some(mut found) = asked(pool, session, file_id, pending, profile).await {
            found.owner = item;
            return Ok(found);
        }
    }
    if selection.item.is_track()
        && let Some(picked) = picked_file(pool, session.user, item).await?
    {
        ids.retain(|row| row.0 != picked.file_id);
        if let Some(mut found) = asked(pool, session, picked.file_id, picked.pending, profile).await
        {
            found.owner = picked.track_id;
            return Ok(found);
        }
    }
    let mut preferred = None;
    if several {
        let context = &selection.order.context;
        let album = context.id.filter(|_| context.kind == "album");
        let album = album.or(selection.item.parent());
        preferred = preferred_file(pool, session.user, item, album).await?;
    }
    let mut found = Vec::new();
    let mut reason = "missing_source";
    for (file_id, pending) in ids {
        match consider(pool, session, file_id, pending, profile).await? {
            Ok(mut candidate) => {
                candidate.owner = item;
                candidate.preferred = preferred == Some(file_id);
                found.push(candidate);
            }
            Err(error) => reason = error,
        }
    }
    if selection.item.is_track() {
        for copy in copy_files(pool, session.user, item).await? {
            // A copy that fails must not fail the song.
            if let Ok(Ok(mut candidate)) =
                consider(pool, session, copy.file_id, copy.pending, profile).await
            {
                candidate.owner = copy.track_id;
                found.push(candidate);
            }
        }
    }
    found.sort_by_key(|candidate| std::cmp::Reverse(candidate.rank(item)));
    // A song with one file of its own takes it unopened, and the stream reports
    // what is wrong with it. Of several, the one that opens is taken.
    let several = found.iter().filter(|c| c.owner == item).count() > 1;
    let mut closed = None;
    for candidate in found {
        if candidate.owner == item && !several
            || files::open(pool, &candidate.source.file).await.is_ok()
        {
            return Ok(candidate);
        }
        if candidate.owner == item {
            closed.get_or_insert(candidate);
        }
    }
    // None opens: the first of the song's own, for the same report.
    closed.ok_or_else(|| super::refused(reason))
}

struct Selection {
    id: Uuid,
    item: Item,
    order: Sequence,
    chapter: Option<Chapter>,
    /// The file that the request names.
    only: Option<Uuid>,
}

async fn select(pool: &PgPool, user: Uuid, req: &AudioOrderRequest) -> Result<Selection> {
    let kind: String = sqlx::query_scalar(
        "SELECT i.kind FROM entities i JOIN library_access a ON a.library_id=i.library_id
         JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         WHERE i.id=$1 AND a.account_id=$2 AND i.available",
    )
    .bind(req.item)
    .bind(user)
    .fetch_one(pool)
    .await?;
    let queued = req.context.is_some();
    let queue = if queued {
        Some(Sequence::queue(pool, user, req).await?)
    } else {
        None
    };
    match kind.as_str() {
        "track" | "album" => {
            let order = match (queue, kind.as_str()) {
                (Some(_), "album") => return Err(bad("invalid_context")),
                (Some(queue), _) if queue.ids[queue.index] != req.item => return Err(hidden()),
                (Some(queue), _) => queue,
                (None, "album") => Sequence::album(pool, user, req).await?,
                _ => Sequence::new("track", req.item, vec![req.item], req.member)?,
            };
            let id = order.ids[order.index];
            let album = (kind == "album").then_some(req.item);
            let (item, _) =
                audio_item(pool, user, id, album, order.context.purpose.is_some()).await?;
            Ok(Selection {
                id,
                item,
                order,
                chapter: None,
                only: None,
            })
        }
        "audiobook" => {
            let (item, book) = audio_item(pool, user, req.item, None, false).await?;
            let member = req
                .member
                .filter(|m| !queued || *m != req.item)
                .or_else(|| {
                    if req.intent == AudioIntent::Resume {
                        book.next
                    } else {
                        None
                    }
                });
            let chapters = Sequence::new(
                "audiobook",
                req.item,
                book.chapters.iter().map(|c| c.id).collect(),
                member,
            )?;
            let chapter = book.chapters[chapters.index].clone();
            Ok(Selection {
                id: req.item,
                item,
                order: queue.unwrap_or(chapters),
                chapter: Some(chapter),
                only: None,
            })
        }
        _ => Err(bad("not_playable")),
    }
}

async fn audio_order(
    session: Session,
    State(pool): State<PgPool>,
    Json(req): Json<AudioOrderRequest>,
) -> Result<Json<AudioOrder>> {
    let order = if req.context.is_some() && req.member.unwrap_or(req.item) == req.item {
        // The normal refresh after a queue edit needs neither the source
        // probe nor the display data for the current song.
        sqlx::query_scalar::<_, Uuid>(
            "SELECT i.id FROM entities i JOIN library_access a ON a.library_id=i.library_id
             JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
             WHERE i.id=$1 AND a.account_id=$2 AND i.kind IN ('track','audiobook') AND i.available",
        )
        .bind(req.item)
        .bind(session.user)
        .fetch_one(&pool)
        .await?;
        Sequence::queue(&pool, session.user, &req).await?
    } else {
        select(&pool, session.user, &req).await?.order
    };
    Ok(Json(order.snapshot(req.repeat)))
}

async fn start_audio(
    session: Session,
    State(pool): State<PgPool>,
    Json(mut req): Json<AudioRequest>,
) -> Result<(StatusCode, Json<AudioPlay>)> {
    let mut steps = Steps::new("song");
    let quality = req.profile.take_music_quality();
    let mut selection = select(&pool, session.user, &req.order).await?;
    selection.only = req.file_id;
    steps.done("select");
    let candidate = choose(&pool, &session, &selection, &req.profile).await?;
    steps.done("choose");
    if candidate.pending {
        // A first probe may split a whole-file placeholder into embedded chapters.
        // Never return the placeholder ID after it has ceased to be a valid target.
        if selection.chapter.is_some()
            && req.order.member == Some(candidate.file_id)
            && req.order.context.is_none()
        {
            req.order.member = None;
        }
        let previous = selection.id;
        selection = select(&pool, session.user, &req.order).await?;
        if selection.id != previous
            || selection
                .chapter
                .as_ref()
                .is_some_and(|c| c.file_id != candidate.file_id)
        {
            return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required"));
        }
    }
    issue(
        &pool, &session, req, selection, candidate, quality, &mut steps,
    )
    .await
}

/// A lossy stream at or below the chosen bitrate is sent as it is: encoding it
/// again would only lose quality.
fn small_enough(probe: &Value, stream: &Value, codec: &str, kbps: u32) -> bool {
    let lossy = matches!(
        codec,
        "mp1" | "mp2" | "mp3" | "aac" | "vorbis" | "opus" | "ac3" | "eac3" | "musepack8"
    ) || codec.starts_with("wma") && codec != "wmalossless";
    lossy
        && plan::positive(&stream["bit_rate"])
            .or_else(|| plan::positive(&probe["format"]["bit_rate"]))
            .is_none_or(|bits| bits <= kbps * 1000)
}

/// The copy a song needs at this bitrate, if it needs one. One that the player
/// cannot read always does, also a chapter.
fn smaller_copy(selection: &Selection, candidate: &Candidate, kbps: u32) -> Option<encoded::Job> {
    if candidate.converted.is_some() {
        return job(candidate, kbps);
    }
    if selection.chapter.is_some() {
        return None;
    }
    copy_of(candidate, kbps)
}

fn copy_of(candidate: &Candidate, kbps: u32) -> Option<encoded::Job> {
    let codec = &candidate.plan.audio_codec;
    if small_enough(&candidate.source.probe, candidate.stream(), codec, kbps) {
        return None;
    }
    job(candidate, kbps)
}

fn job(candidate: &Candidate, kbps: u32) -> Option<encoded::Job> {
    let stream = candidate.stream();
    let plan = &candidate.plan;
    if plan.action != Action::Direct {
        return None;
    }
    Some(encoded::Job {
        file_id: candidate.file_id,
        file: candidate.source.file.clone(),
        stream: plan.audio?,
        channels: plan::positive(&stream["channels"])?,
        sample_rate: plan::positive(&stream["sample_rate"])?,
        kbps,
    })
}

/// What a player of another API gets for a song.
pub(in crate::http) enum WholeSong {
    /// This file as it is.
    Original(Uuid),
    /// A smaller copy in M4A, or the part that was asked for.
    Copy(Response),
}

/// A song for a player that asks for whole files and knows no tickets. It gets
/// a smaller copy when it wants one of at most `wish` kbps, or when the original
/// is above the music limit of the account. `files` are those of the song that
/// the account can open, the best first.
pub(in crate::http) async fn whole_song(
    pool: &PgPool,
    session: &Session,
    files: &[Uuid],
    wish: Option<u32>,
    headers: &HeaderMap,
) -> Result<WholeSong> {
    let limits = session.rights.limits;
    if wish.is_none() && limits.max_music_kbps.is_none() {
        return files
            .first()
            .map(|file| WholeSong::Original(*file))
            .ok_or_else(hidden);
    }
    let profile = Profile::whole_files();
    for &file in files {
        let Ok(candidate) = consider(pool, session, file, false, &profile).await? else {
            continue;
        };
        let allowed = limits.allows_original(&candidate.source.probe);
        let kbps = copy_rate(wish, &limits, allowed);
        let Some(job) = kbps.and_then(|kbps| copy_of(&candidate, kbps)) else {
            if allowed {
                return Ok(WholeSong::Original(file));
            }
            continue;
        };
        // The place among the streams of the account comes before the work.
        let ticket = files::standing_ticket(pool, session, file, files::Sends::Copy).await?;
        let patience = std::time::Duration::from_secs(if allowed { 30 } else { 60 });
        let made = match encoded::start(pool, job) {
            Some(task) => tokio::time::timeout(patience, task).await,
            None => Ok(Ok(None)),
        };
        return match made {
            Ok(Ok(Some((folder, _)))) => encoded::send(pool, file, &ticket, &folder, headers)
                .await
                .map(WholeSong::Copy),
            // The copy is kept for later when it is done.
            _ if allowed => Ok(WholeSong::Original(file)),
            _ => Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy")),
        };
    }
    // Heya cannot plan any of them, but the app may know the format.
    for &file in files {
        if crate::rights::original_allowed(pool, &session.rights, file)
            .await
            .map_err(ApiError::unavailable)?
        {
            return Ok(WholeSong::Original(file));
        }
    }
    Err(super::refused("quality_not_allowed"))
}

/// The bitrate of the copy to make, or none for the original.
fn copy_rate(wish: Option<u32>, limits: &crate::rights::Limits, allowed: bool) -> Option<u32> {
    // Heya makes nothing smaller than the last one.
    let wish = wish.map(|wish| {
        let rates = [320, 256, 192, 128];
        rates.into_iter().find(|kbps| *kbps <= wish).unwrap_or(128)
    });
    if limits.max_music_kbps.is_none() || allowed && wish.is_none() {
        return wish;
    }
    let most = limits.music_copy()?;
    Some(wish.map_or(most, |wish| wish.min(most)))
}

#[cfg(test)]
#[test]
fn a_copy_is_never_above_the_wish_or_the_limit() {
    let limits = |most| crate::rights::Limits {
        max_music_kbps: most,
        ..crate::rights::Limits::NONE
    };
    let rate = |wish, most, allowed| copy_rate(wish, &limits(most), allowed);
    assert_eq!(rate(None, None, true), None);
    assert_eq!(rate(Some(200), None, true), Some(192));
    assert_eq!(rate(Some(64), None, true), Some(128));
    assert_eq!(rate(None, Some(256), true), None);
    assert_eq!(rate(None, Some(256), false), Some(256));
    assert_eq!(rate(Some(320), Some(200), true), Some(192));
    assert_eq!(rate(Some(128), Some(320), false), Some(128));
    // No copy is small enough.
    assert_eq!(rate(Some(320), Some(96), false), None);
}

/// Whether the player gets a copy or nothing, and the bitrate of the copy. That
/// is so over the account's music limit, and for a file it cannot read.
fn rate_for(
    session: &Session,
    profile: &Profile,
    candidate: &Candidate,
    asked: Option<u32>,
    original_only: bool,
) -> Result<(bool, Option<u32>)> {
    let limits = session.rights.limits;
    let converted = candidate.converted.is_some();
    let asked = asked.or_else(|| converted.then(|| profile.copy_kbps()));
    // A converted copy can be larger than an original within the limit.
    if limits.allows_original(&candidate.source.probe)
        && !(converted && limits.max_music_kbps.is_some())
    {
        return Ok((converted, asked));
    }
    let most = limits
        .music_copy()
        .filter(|_| !original_only)
        .ok_or_else(|| super::refused("quality_not_allowed"))?;
    Ok((true, Some(asked.map_or(most, |kbps| kbps.min(most)))))
}

/// Start on the song after this one, so that the change of song does not wait.
fn prepare_next(
    pool: PgPool,
    session: Session,
    order: AudioOrderRequest,
    profile: Profile,
    quality: Option<u32>,
) {
    tokio::spawn(async move {
        let Ok(selection) = select(&pool, session.user, &order).await else {
            return;
        };
        let Ok(candidate) = choose(&pool, &session, &selection, &profile).await else {
            return;
        };
        if let Ok((_, Some(kbps))) = rate_for(&session, &profile, &candidate, quality, false)
            && let Some(job) = smaller_copy(&selection, &candidate, kbps)
            && !job.too_long(candidate.plan.duration_ms)
        {
            encoded::start(&pool, job);
        }
    });
}

async fn issue(
    pool: &PgPool,
    session: &Session,
    req: AudioRequest,
    selection: Selection,
    candidate: Candidate,
    quality: Option<u32>,
    steps: &mut Steps,
) -> Result<(StatusCode, Json<AudioPlay>)> {
    let converted = candidate.converted.is_some();
    let wished = quality;
    let (forced, quality) = if req.profile.seekable_files_only() {
        let original_only = req.profile.bit_perfect || req.profile.exclusive;
        rate_for(session, &req.profile, &candidate, quality, original_only)?
    } else {
        (false, quality)
    };
    let quality_kbps = quality.unwrap_or_default();
    let job = quality.and_then(|kbps| smaller_copy(&selection, &candidate, kbps));
    if converted
        && job
            .as_ref()
            .is_some_and(|job| job.too_long(candidate.plan.duration_ms))
    {
        return Err(bad("too_long_to_convert"));
    }
    let busy = || ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy");
    let mut copy = job.and_then(|job| encoded::start(pool, job));
    let mut made = None;
    if forced {
        let task = copy.take().ok_or_else(|| {
            if converted {
                busy()
            } else {
                super::refused("quality_not_allowed")
            }
        })?;
        made = match tokio::time::timeout(std::time::Duration::from_secs(60), task).await {
            Ok(Ok(Some(ready))) => Some(ready),
            // Asking again would fail again.
            Ok(_) if converted => return Err(bad("copy_failed")),
            // The work goes on, so the copy is there when the player asks again.
            _ => return Err(busy()),
        };
    }
    let next = order_after(&selection, &req);
    if quality.is_some()
        && let Some(next) = next
    {
        prepare_next(
            pool.clone(),
            session.clone(),
            next,
            req.profile.clone(),
            wished,
        );
    }
    let song = selection.id;
    let Selection {
        item,
        order,
        chapter,
        ..
    } = selection;
    let mut quality = AudioQuality::from_stream(candidate.stream(), &candidate.plan);
    let (mut loudness, mut gapless) = loudness::describe(
        &candidate.source.probe,
        candidate.stream(),
        order.context.purpose.is_some() && chapter.is_none(),
    );
    if chapter.is_none() {
        analyze::feed(
            pool,
            session.user,
            song,
            candidate.file_id,
            candidate.source.file.stamp.clone(),
            !req.preload,
            loudness.known(),
        );
    }
    if req.profile.bit_perfect {
        loudness.unity();
    } else if chapter.is_none() {
        loudness
            .fallback(
                pool,
                candidate.file_id,
                &candidate.source.file.stamp,
                &candidate.source.probe,
                loudness::patience(req.preload),
            )
            .await?;
    }
    steps.done("loudness");
    let file_id = candidate.file_id;
    let owner = candidate.owner;
    let stamp = candidate.source.file.stamp.clone();
    // Analysis reads the first audio stream. Its times do not fit another mix.
    let one_mix = candidate.source.probe["streams"]
        .as_array()
        .is_some_and(|s| s.iter().filter(|s| s["codec_type"] == "audio").count() == 1);
    // The music limit of a player of whole files was applied above, to the copy
    // or to the original, as in `consider`.
    let mut source = candidate.source;
    if req.profile.seekable_files_only() {
        source.limits.max_music_kbps = None;
    }
    let profile = candidate.converted.as_ref().unwrap_or(&req.profile);
    let mut prepared = prepare(pool, file_id, source, profile).await?;
    steps.done("prepare");
    // Known before the ticket exists: it opens the copy only.
    prepared.copy_only = forced;
    let audible = if chapter.is_none() && one_mix {
        let length = i64::try_from(prepared.plan.duration_ms).unwrap_or_default();
        audible(pool, file_id, &stamp, length).await?
    } else {
        Audible::default()
    };
    let edges = if chapter.is_none() && one_mix {
        crate::sonic::ends::known_or_soon(pool, file_id, &stamp).await?
    } else {
        None
    };
    let duration = chapter
        .as_ref()
        .and_then(|c| c.duration_ms)
        .unwrap_or_else(|| i64::try_from(prepared.plan.duration_ms).unwrap_or(i64::MAX));
    // A chapter goes on from its place. A song only as the queue's waiting one.
    let resume = match &chapter {
        Some(chapter) => chapter.resume_position,
        None if req.order.intent == AudioIntent::Resume && req.order.context.is_some() => {
            queued_song(pool, session.user)
                .await?
                .filter(|(song, _)| *song == req.order.item)
                .map_or(0, |(_, ms)| ms)
        }
        None => 0,
    };
    let position_ms = if req.order.intent == AudioIntent::Resume
        && resume > 0
        && (duration == 0 || resume < duration)
    {
        resume
    } else {
        0
    };
    let file_position_ms = chapter
        .as_ref()
        .map_or(0, |c| c.start_ms)
        .saturating_add(position_ms);
    // A session names the track that holds its file. Progress names the song.
    let scope = PlayScope::Audio {
        item: owner,
        start: chapter.as_ref().map(|chapter| chapter.start_ms),
        duration: chapter.as_ref().and_then(|chapter| chapter.duration_ms),
        next: order.neighbors(req.order.repeat).1,
        song: chapter.is_none().then_some(song),
        ahead: req.preload,
    };
    steps.done("place");
    let mut playback = prepared.issue(pool, session, scope, None).await?;
    steps.done("ticket");
    // Past the wait, this song plays from the original and the copy is kept for later.
    if made.is_none()
        && let Some(task) = copy
        && let Ok(Ok(Some(ready))) =
            tokio::time::timeout(std::time::Duration::from_secs(2), task).await
    {
        made = Some(ready);
    }
    if let Some((folder, info)) = made
        && let Some((_, ticket)) = playback.url.split_once("?ticket=")
    {
        playback.url = format!("/v1/playback/{}/audio.m4a?ticket={ticket}", playback.id);
        saved::copy(pool, playback.id, &folder).await?;
        encoded::attach(playback.id, folder);
        gapless = loudness::Gapless::exact(info.delay_samples, info.padding_samples);
        quality.encoded(info, quality_kbps);
    }
    Ok((
        StatusCode::CREATED,
        Json(AudioPlay {
            item,
            file_id,
            chapter,
            playback,
            position_ms,
            file_position_ms,
            order: order.snapshot(req.order.repeat),
            quality,
            loudness,
            gapless,
            audible,
            edges,
        }),
    ))
}
