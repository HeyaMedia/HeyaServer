//! What an artist page asks the metadata service for: band members, groups and
//! official videos. Answers are kept in memory and the page never waits long.
use super::*;
use heya_metadata_client::{
    Client, Error,
    api::{ArtistMemberships, Membership, MusicVideoCatalog},
};
use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

/// How long one request waits. The lookup goes on after it.
const PATIENCE: Duration = Duration::from_secs(3);
/// How long an answer is kept in memory.
const KEEP: Duration = Duration::from_secs(12 * 3600);
const KEPT: usize = 512;

/// Answers of one kind by metadata artist, and the lookups under way. A text
/// also has its language in the key.
pub struct Lazy<T, K = Uuid> {
    kept: Mutex<HashMap<K, (Instant, Arc<T>)>>,
    asking: Mutex<HashSet<K>>,
}

static MEMBERS: LazyLock<Lazy<ArtistMemberships>> = LazyLock::new(Lazy::new);
static VIDEOS: LazyLock<Lazy<VideoList>> = LazyLock::new(Lazy::new);

struct Asking<T: 'static, K: Eq + Hash + 'static>(&'static Lazy<T, K>, K);
impl<T, K: Eq + Hash> Drop for Asking<T, K> {
    fn drop(&mut self) {
        lock(&self.0.asking).remove(&self.1);
    }
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}

impl<T, K> Lazy<T, K>
where
    T: Default + Send + Sync + 'static,
    K: Clone + Eq + Hash + Send + 'static,
{
    pub fn new() -> Self {
        Self {
            kept: Default::default(),
            asking: Default::default(),
        }
    }

    fn keep(&self, artist: K, value: Arc<T>) {
        let mut kept = lock(&self.kept);
        if kept.len() >= KEPT
            && !kept.contains_key(&artist)
            && let Some(oldest) = kept
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(key, _)| key.clone())
        {
            kept.remove(&oldest);
        }
        kept.insert(artist, (Instant::now(), value));
    }

    /// The kept answer, or a new one. None means the lookup still runs. Without
    /// `lookups` nothing is asked and the answer is empty.
    pub async fn get<F>(
        &'static self,
        artist: K,
        lookups: bool,
        ask: impl FnOnce(Client) -> F,
    ) -> Result<Option<Arc<T>>, ApiError>
    where
        F: Future<Output = Result<T, Error>> + Send + 'static,
    {
        self.get_when(artist, lookups, |_| true, ask).await
    }

    /// The same, and an answer that is not settled yet is not kept.
    pub async fn get_when<F>(
        &'static self,
        artist: K,
        lookups: bool,
        settled: impl Fn(&T) -> bool + Send + 'static,
        ask: impl FnOnce(Client) -> F,
    ) -> Result<Option<Arc<T>>, ApiError>
    where
        F: Future<Output = Result<T, Error>> + Send + 'static,
    {
        if let Some((at, value)) = lock(&self.kept).get(&artist)
            && at.elapsed() < KEEP
        {
            return Ok(Some(value.clone()));
        }
        if !lookups {
            return Ok(Some(Default::default()));
        }
        let client = crate::metadata::service::required().map_err(|_| unavailable())?;
        if !lock(&self.asking).insert(artist.clone()) {
            return Ok(None);
        }
        let asking = Asking(self, artist.clone());
        let answer = ask(client);
        let task = tokio::spawn(async move {
            let _asking = asking;
            let value = match answer.await {
                Ok(value) => value,
                // The service has no published record of this artist.
                Err(Error::Service {
                    status: 404, code, ..
                }) if code == "not_found" || code == "not_cached" => Default::default(),
                Err(error) => {
                    tracing::warn!(%error, "artist lookup failed");
                    return Err(unavailable());
                }
            };
            let value = Arc::new(value);
            if settled(&value) {
                self.keep(artist, value.clone());
            }
            Ok(value)
        });
        match tokio::time::timeout(PATIENCE, task).await {
            Ok(found) => Ok(Some(found.map_err(ApiError::unavailable)??)),
            Err(_) => Ok(None),
        }
    }
}

impl<T, K> Default for Lazy<T, K>
where
    T: Default + Send + Sync + 'static,
    K: Clone + Eq + Hash + Send + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

/// The metadata ID of a library artist the account can read, and whether its
/// library allows lookups. No ID without a metadata match.
pub async fn known(pool: &PgPool, user: Uuid, id: Uuid) -> Result<(Option<Uuid>, bool), ApiError> {
    sqlx::query_as(
        "SELECT m.provider_entity_key,EXISTS(SELECT FROM libraries_config c
             WHERE c.library_id=l.id AND c.library_path_id IS NULL
               AND c.key='metadata_lookups' AND c.value='true')
         FROM entities e
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
         LEFT JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
         WHERE e.id=$2 AND e.kind='artist' AND e.available",
    )
    .bind(user)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ArtistBand {
    /// `ready`, or `pending` when the same request should be sent again.
    pub(super) state: &'static str,
    /// `person`, `group` or another artist type. Null when unknown.
    kind: Option<String>,
    /// Current members first.
    pub(super) members: Vec<BandArtist>,
    /// The groups this artist belongs or belonged to, current ones first.
    pub(super) groups: Vec<BandArtist>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct BandArtist {
    /// Metadata artist ID, or a provider reference. A stable list key.
    id: String,
    pub(super) name: String,
    /// Instruments and voices. Empty when unknown.
    pub(super) instruments: Vec<String>,
    /// A year, month or day.
    pub(super) began: Option<String>,
    pub(super) ended: Option<String>,
    /// False for a past member. Null when the source does not say.
    current: Option<bool>,
    original: bool,
    /// `musicbrainz` or `discogs`.
    pub(super) source: String,
    /// The library's artist. Null when the account does not have it.
    pub(super) owned: Option<Uuid>,
}

fn unavailable() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "metadata_unavailable")
}

fn answer(state: &'static str) -> ArtistBand {
    ArtistBand {
        state,
        kind: None,
        members: Vec::new(),
        groups: Vec::new(),
    }
}

pub async fn members(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<ArtistBand>, ApiError> {
    Ok(Json(members_for(&pool, session.user, id).await?))
}

pub(super) async fn members_for(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
) -> Result<ArtistBand, ApiError> {
    let (artist, lookups) = known(pool, account, id).await?;
    let Some(artist) = artist else {
        return Ok(answer("ready"));
    };
    let found = MEMBERS
        .get(artist, lookups, move |client| async move {
            client.memberships(artist).await
        })
        .await?;
    let Some(value) = found else {
        return Ok(answer("pending"));
    };
    // One deterministic copy of each artist that this account can read.
    let provider: Vec<Uuid> = value
        .members
        .iter()
        .chain(&value.groups)
        .filter_map(|m| m.id)
        .collect();
    let owned: HashMap<Uuid, Uuid> = sqlx::query_as(
        "SELECT DISTINCT ON (m.provider_entity_key) m.provider_entity_key,e.id
         FROM entity_metadata m
         JOIN entities e ON e.id=m.entity_id AND e.kind='artist' AND e.available
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
         WHERE m.provider_entity_key=ANY($2) AND m.match_state='ready'
         ORDER BY m.provider_entity_key,e.id",
    )
    .bind(account)
    .bind(&provider)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let list = |rows: &[Membership]| {
        rows.iter()
            .map(|row| BandArtist {
                id: match (row.id, row.musicbrainz) {
                    (Some(id), _) => id.to_string(),
                    (None, Some(mbid)) => format!("musicbrainz:artist:{mbid}"),
                    (None, None) => format!("{}:{}", row.source, row.name),
                },
                name: row.name.clone(),
                instruments: row.instruments.clone(),
                began: row.began.clone(),
                ended: row.ended.clone(),
                current: row.current,
                original: row.original,
                source: row.source.clone(),
                owned: row.id.and_then(|id| owned.get(&id).copied()),
            })
            .collect()
    };
    Ok(ArtistBand {
        state: "ready",
        kind: value.kind.clone(),
        members: list(&value.members),
        groups: list(&value.groups),
    })
}

/// The names on the band part of an artist page.
#[derive(Default)]
pub struct LineUp {
    /// Those of today, with what they play.
    pub members: Vec<(String, Vec<String>)>,
    pub groups: Vec<String>,
}

/// Nothing when it cannot be had soon.
pub async fn line_up(pool: &PgPool, user: Uuid, id: Uuid) -> Option<LineUp> {
    let (artist, lookups) = known(pool, user, id).await.ok()?;
    let artist = artist?;
    let ask = move |client: Client| async move { client.memberships(artist).await };
    let found = MEMBERS.get(artist, lookups, ask).await.ok()??;
    let today = |row: &&Membership| row.current != Some(false) && row.ended.is_none();
    Some(LineUp {
        members: found
            .members
            .iter()
            .filter(today)
            .map(|row| (row.name.clone(), row.instruments.clone()))
            .collect(),
        groups: found.groups.iter().map(|row| row.name.clone()).collect(),
    })
}

#[derive(Serialize, JsonSchema)]
pub struct MusicVideos {
    /// Local copies available to this account, even during a catalog lookup.
    local: Vec<Item>,
    /// `ready`, or `pending` when the same request should be sent again.
    state: &'static str,
    /// The artist's own videos first.
    videos: Vec<MusicVideoClip>,
}

/// The shape of a title's trailers, with the same player link rules.
#[derive(Clone, Debug, Serialize, JsonSchema)]
struct MusicVideoClip {
    /// The YouTube video ID.
    id: String,
    title: String,
    /// Always `Music Video`.
    kind: &'static str,
    #[serde(serialize_with = "crate::http::still_text_address")]
    thumb: String,
    /// The artist appears on a recording credited to another first.
    featured: bool,
}

#[derive(Default)]
struct VideoList {
    clips: Vec<MusicVideoClip>,
    pending: bool,
}

impl VideoList {
    const LIMIT: usize = 48;

    fn include(&mut self, youtube: &str, title: &str, featured: bool) -> bool {
        if self.clips.len() >= Self::LIMIT
            || youtube.len() != 11
            || !youtube
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || title.trim().is_empty()
            || self.clips.iter().any(|clip| clip.id == youtube)
        {
            return false;
        }
        self.clips.push(MusicVideoClip {
            id: youtube.to_owned(),
            title: title.to_owned(),
            kind: "Music Video",
            thumb: format!("https://i.ytimg.com/vi/{youtube}/hqdefault.jpg"),
            featured,
        });
        true
    }

    // Confirmed works precede candidates. The same work can have several
    // uploads and several providers can point to the same upload.
    fn page(
        &mut self,
        artist: Uuid,
        offset: usize,
        page: MusicVideoCatalog,
    ) -> Result<Option<usize>, Error> {
        if page.artist_id != artist {
            return Err(Error::Protocol);
        }
        self.pending |= page.pending;
        let end = offset.saturating_add(page.videos.len());
        for work in page.videos {
            if work.candidate || self.clips.len() == Self::LIMIT {
                return Ok(None);
            }
            let title = match work.version.as_deref().filter(|v| !v.trim().is_empty()) {
                Some(version) => format!("{} ({version})", work.title),
                None => work.title,
            };
            for id in work.sources.iter().filter_map(|s| s.youtube.as_deref()) {
                if self.include(id, &title, work.featured) {
                    break;
                }
            }
        }
        if self.clips.len() == Self::LIMIT || end >= page.confirmed {
            return Ok(None);
        }
        match page.next {
            Some(next) if next == end && next > offset => Ok(Some(next)),
            _ => Err(Error::Protocol),
        }
    }

    async fn load(client: Client, artist: Uuid) -> Result<Self, Error> {
        let mut list = Self::default();
        let mut offset = 0;
        // Bound lookups for artists with a very large number of credits
        // that have no published upload.
        for _ in 0..8 {
            let page = match client.music_videos(artist, offset).await {
                Ok(page) => page,
                Err(Error::Service { status: 404, .. }) if offset == 0 => {
                    // Metadata services predating the combined catalog.
                    let old = client.videos(artist).await?;
                    if old.artist_id != artist {
                        return Err(Error::Protocol);
                    }
                    for video in old.videos {
                        list.include(&video.youtube, &video.title, video.featured);
                    }
                    break;
                }
                Err(error) => return Err(error),
            };
            match list.page(artist, offset, page)? {
                Some(next) => offset = next,
                None => break,
            }
        }
        Ok(list)
    }
}

/// Resolve each credit once per page. Never guess between namesakes or cache
/// links across accounts. Artist and video libraries have separate grants.
pub(super) async fn credit_videos(
    pool: &PgPool,
    user: Uuid,
    items: &mut [Item],
) -> sqlx::Result<()> {
    let names: HashSet<_> = items
        .iter()
        .filter(|i| i.kind == "music_video")
        .filter_map(|i| i.creator.as_deref())
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    let matches: HashMap<String, Uuid> = sqlx::query_as::<_, (String, Uuid)>(concat!(
        "SELECT n.name,(array_agg(e.id))[1] FROM unnest($2::text[]) n(name)
         JOIN entities e ON e.kind='artist' AND e.available AND lower(e.display_title)=lower(n.name)
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
         WHERE true ",
        crate::rights::age_open!("e", "$1"),
        " GROUP BY n.name HAVING count(*)=1"
    ))
    .bind(user)
    .bind(names.into_iter().collect::<Vec<_>>())
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    for item in items.iter_mut().filter(|i| i.kind == "music_video") {
        item.artist_id = item
            .creator
            .as_ref()
            .and_then(|name| matches.get(name).copied());
    }
    Ok(())
}

async fn local_videos(pool: &PgPool, user: Uuid, id: Uuid) -> Result<Vec<Item>, ApiError> {
    let mut items: Vec<Item> = sqlx::query_as(crate::visible!(
        "AND i.kind='music_video' AND i.id IN (
            SELECT d.entity_id FROM entity_fields d JOIN entities e ON e.id=$2
            WHERE d.field_type='detail' AND d.key='music_video_artist' AND d.ordinal=0
              AND lower(d.value)=lower(e.display_title)) ORDER BY i.sort_title,i.id"
    ))
    .bind(user)
    .bind(id)
    .fetch_all(pool)
    .await?;
    display::decorate(pool, user, &mut items, true).await?;
    items.retain(|i| i.artist_id == Some(id));
    Ok(items)
}

pub async fn videos(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<MusicVideos>, ApiError> {
    let (artist, lookups) = known(&pool, session.user, id).await?;
    let local = local_videos(&pool, session.user, id).await?;
    let found = match artist {
        Some(artist) => {
            // An upstream provider can wait hours for quota. Keep the
            // current results briefly, including those from a slow lookup
            // that finished after the HTTP request returned.
            {
                let mut kept = lock(&VIDEOS.kept);
                if let Some((at, list)) = kept.get(&artist)
                    && list.pending
                    && at.elapsed() >= Duration::from_secs(300)
                {
                    kept.remove(&artist);
                }
            }
            match VIDEOS
                .get(artist, lookups, move |client| {
                    VideoList::load(client, artist)
                })
                .await
            {
                Ok(value) => value,
                Err(_) if !local.is_empty() => Some(Default::default()),
                Err(error) => return Err(error),
            }
        }
        None => Some(Default::default()),
    };
    let Some(value) = found else {
        return Ok(Json(MusicVideos {
            local,
            state: "pending",
            videos: Vec::new(),
        }));
    };
    Ok(Json(MusicVideos {
        local,
        state: "ready",
        videos: value.clips.clone(),
    }))
}

#[cfg(test)]
mod video_tests {
    use super::*;
    use heya_metadata_client::api::{VideoEvidence, VideoWork};

    fn page(artist_id: Uuid, ids: &[&str]) -> MusicVideoCatalog {
        MusicVideoCatalog {
            artist_id,
            confirmed: 2,
            candidates: 1,
            pending: false,
            videos: vec![VideoWork {
                title: "The Pier".into(),
                sources: ids
                    .iter()
                    .map(|id| VideoEvidence {
                        provider: "imvdb".into(),
                        youtube: Some(id.to_string()),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            next: Some(1),
        }
    }

    #[test]
    fn only_one_playable_upload_per_confirmed_work() {
        let id = Uuid::nil();
        let mut list = VideoList::default();
        let first = page(id, &["bad/address", "clip_a00001", "clip_b00002"]);
        assert_eq!(list.page(id, 0, first).unwrap(), Some(1));
        let mut last = page(id, &["clip_a00001", "clip_b00002"]);
        last.pending = true;
        last.videos[0].version = Some("Alternate cut".into());
        last.videos[0].featured = true;
        last.videos.push(VideoWork {
            candidate: true,
            ..page(id, &["clip_c00003"]).videos.remove(0)
        });
        assert_eq!(list.page(id, 1, last).unwrap(), None);
        assert!(list.pending);
        assert_eq!(list.clips.len(), 2);
        assert_eq!(list.clips[0].id, "clip_a00001");
        assert_eq!(list.clips[1].id, "clip_b00002");
        assert_eq!(list.clips[1].title, "The Pier (Alternate cut)");
        assert!(list.clips[1].featured);
    }

    #[test]
    fn wrong_artist_and_stalled_pages_cannot_enter_the_cache() {
        let id = Uuid::nil();
        let mut list = VideoList::default();
        assert!(
            list.page(id, 0, page(Uuid::from_u128(1), &["clip_a00001"]))
                .is_err()
        );
        let mut empty = page(id, &[]);
        empty.next = Some(0);
        assert!(list.page(id, 0, empty).is_err());
        assert!(list.clips.is_empty());
    }
}
