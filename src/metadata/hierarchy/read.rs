use super::{Child, Parent, resolve};
use heya_metadata_client::{
    Client, Error as ClientError, Read, Uuid,
    api::{Detail, Link, LinkQuery},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::{Duration, Instant},
};

const PAGE_SIZE: i64 = 100;
const MAX_PAGES: usize = 53;
const MAX_EDITIONS: usize = 8;
const MAX_CACHED_ARTISTS: usize = 8;
const CACHE_AGE: Duration = Duration::from_secs(300);

struct ArtistEditions {
    id: Uuid,
    saved_at: Instant,
    groups: BTreeMap<Uuid, BTreeSet<Uuid>>,
}

/// Reuse the shared catalog's index of published track lists across albums.
#[derive(Default)]
pub(crate) struct EditionCache {
    artists: VecDeque<ArtistEditions>,
    releases: VecDeque<(Uuid, Instant)>,
    pub(crate) batch: std::sync::Arc<BTreeMap<Uuid, heya_metadata_client::api::CatalogBundle>>,
    pub(crate) batch_language: Option<String>,
    pub(crate) pending: BTreeMap<Uuid, Uuid>,
    pub(crate) busy: BTreeSet<Uuid>,
    pub(crate) deferred: BTreeSet<Uuid>,
}

impl EditionCache {
    pub(crate) fn invalidate(&mut self) {
        self.artists.clear();
        self.releases.clear();
        self.clear_batch();
    }

    /// A cache for jobs that run beside others, starting from the same batch.
    pub(crate) fn fork(&self) -> Self {
        Self {
            artists: VecDeque::new(),
            releases: self.releases.clone(),
            batch: self.batch.clone(),
            batch_language: self.batch_language.clone(),
            pending: self.pending.clone(),
            busy: self.busy.clone(),
            deferred: self.deferred.clone(),
        }
    }

    pub(crate) fn clear_batch(&mut self) {
        self.batch = Default::default();
        self.batch_language = None;
        self.pending.clear();
        self.busy.clear();
        self.deferred.clear();
    }

    pub(crate) async fn prefetch(
        &mut self,
        client: &Client,
        ids: Vec<Uuid>,
        lang: &str,
        depth: u8,
        queue_missing: bool,
    ) {
        self.clear_batch();
        if ids.is_empty() {
            return;
        }
        let request = heya_metadata_client::api::CatalogBulk {
            ids,
            language: Some(lang.to_owned()),
            depth,
            queue_missing,
        };
        self.keep(client.bulk(&request).await, request);
    }

    /// The same for records that are here already and may have changed.
    pub(crate) async fn prefetch_changed(
        &mut self,
        client: &Client,
        ids: Vec<Uuid>,
        lang: &str,
        queue_missing: bool,
    ) {
        self.clear_batch();
        if ids.is_empty() {
            return;
        }
        let request = heya_metadata_client::api::CatalogBulk {
            ids,
            language: Some(lang.to_owned()),
            depth: 0,
            queue_missing,
        };
        self.keep(client.changed(&request).await, request);
    }

    /// Only deferred roots are eligible for another, smaller bulk read.
    fn keep(
        &mut self,
        page: heya_metadata_client::Result<heya_metadata_client::api::CatalogBulkPage>,
        request: heya_metadata_client::api::CatalogBulk,
    ) {
        let Ok(page) = page else {
            return;
        };
        let mut records = BTreeMap::new();
        for item in page.items {
            let id = item.edition.record.id;
            if id.is_nil()
                || item.edition.revision <= 0
                || item.etag.is_empty()
                || item.links.len() > 10_000
                || records.insert(id, item).is_some()
            {
                return;
            }
        }
        if page.pending.iter().any(|(id, receipt)| {
            !request.ids.contains(id) || receipt.is_nil() || records.contains_key(id)
        }) || page.busy.iter().any(|id| {
            !request.ids.contains(id) || page.pending.contains_key(id) || records.contains_key(id)
        }) {
            return;
        }
        if request.ids.len() > 1 {
            self.deferred.extend(page.deferred.into_iter().filter(|id| {
                request.ids.contains(id)
                    && !records.contains_key(id)
                    && !page.pending.contains_key(id)
                    && !page.busy.contains(id)
            }));
        }
        self.pending = page.pending;
        self.busy = page.busy.into_iter().collect();
        self.batch = std::sync::Arc::new(records);
        self.batch_language = request.language;
    }

    /// One best-effort edition read exposes the embedded recording IDs to
    /// the metadata service. It never substitutes for the track's own lookup.
    pub(crate) async fn prime_release(&mut self, client: &Client, release: Uuid) {
        self.releases.retain(|(_, at)| at.elapsed() < CACHE_AGE);
        if release.is_nil() || self.releases.iter().any(|(id, _)| *id == release) {
            return;
        }
        if self.releases.len() >= 256 {
            self.releases.pop_front();
        }
        self.releases.push_back((release, Instant::now()));
        if let Err(error) = client.record(release, None, None).await {
            tracing::debug!(%release, %error, "could not load tagged edition before recording lookup");
        }
    }

    async fn saved(
        &mut self,
        client: &Client,
        artist: Uuid,
        group: Uuid,
    ) -> Result<BTreeSet<Uuid>, Error> {
        self.artists
            .retain(|entry| entry.saved_at.elapsed() < CACHE_AGE);
        if let Some(entry) = self.artists.iter().find(|entry| entry.id == artist) {
            return Ok(entry.groups.get(&group).cloned().unwrap_or_default());
        }
        let mut groups = BTreeMap::<_, BTreeSet<_>>::new();
        match client.discography(artist).await {
            Ok(discography) if discography.artist_id == artist => {
                for item in discography.items {
                    if item.track_lists.is_empty() {
                        continue;
                    }
                    for version in item.versions {
                        if version.relation == "release_group"
                            && let Some(id) = version.entity_id
                        {
                            groups.entry(id).or_default().extend(&item.track_lists);
                        }
                    }
                }
            }
            Ok(_) => return Err(Error::Invalid),
            Err(ClientError::Service { status: 404, .. }) => {}
            Err(err) => return Err(Error::Remote(err)),
        }
        let result = groups.get(&group).cloned().unwrap_or_default();
        if groups.len() <= 5_000 {
            if self.artists.len() == MAX_CACHED_ARTISTS {
                self.artists.pop_front();
            }
            self.artists.push_back(ArtistEditions {
                id: artist,
                saved_at: Instant::now(),
                groups,
            });
        }
        Ok(result)
    }
}

pub(super) enum Error {
    Changed,
    Pending,
    Limit,
    Invalid,
    Remote(ClientError),
}

/// A store can list the same songs beside MusicBrainz, without a disc number
/// and as records of its own. Its copy of a song must not make that song
/// ambiguous. A store list that says something else in a slot still does.
fn without_echoes(mut links: Vec<Link>) -> Vec<Link> {
    let own: Vec<Link> = links
        .iter()
        .filter(|link| link.relation == "track")
        .cloned()
        .collect();
    links.retain(|store| {
        store.relation != "store_track"
            || !own.iter().any(|track| {
                store.position == track.position
                    && store.medium.is_none_or(|n| track.medium == Some(n))
                    && resolve::title(&store.title, track)
                    && store
                        .duration_ms
                        .zip(track.duration_ms)
                        .is_some_and(|(a, b)| resolve::near(a, b))
            })
    });
    links
}

struct Reader<'a> {
    client: &'a Client,
    language: &'a str,
    batch: std::sync::Arc<BTreeMap<Uuid, heya_metadata_client::api::CatalogBundle>>,
    pages_left: usize,
    owner: Uuid,
    revision: i64,
    sources: &'a mut BTreeSet<Uuid>,
}

impl Reader<'_> {
    async fn links(&mut self, id: Uuid, relations: &[&str]) -> Result<Vec<Link>, Error> {
        if let Some(item) = self.batch.get(&id)
            && (id != self.owner || item.edition.revision == self.revision)
            && item.edition.record.language == self.language
        {
            return Ok(without_echoes(
                relations
                    .iter()
                    .flat_map(|relation| {
                        item.links
                            .iter()
                            .filter(move |link| link.relation == *relation)
                    })
                    .cloned()
                    .collect(),
            ));
        }
        let mut links = vec![];
        let mut revision = (id == self.owner).then_some(self.revision);
        for &relation in relations {
            let mut offset = 0;
            loop {
                self.pages_left = self.pages_left.checked_sub(1).ok_or(Error::Limit)?;
                let page = self
                    .client
                    .links(
                        id,
                        &LinkQuery {
                            language: Some(self.language.into()),
                            relation: Some(relation.into()),
                            offset: Some(offset),
                            limit: Some(PAGE_SIZE),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(Error::Remote)?;
                if page.revision <= 0
                    || page.links.len() > PAGE_SIZE as usize
                    || page.links.iter().any(|link| link.relation != relation)
                {
                    return Err(Error::Invalid);
                }
                if revision.is_some_and(|r| r != page.revision) {
                    return Err(Error::Changed);
                }
                revision = Some(page.revision);
                let full_page = page.links.len() == PAGE_SIZE as usize;
                links.extend(page.links);
                match page.next {
                    None => break,
                    Some(next) if next == offset + PAGE_SIZE && full_page => offset = next,
                    Some(_) => return Err(Error::Invalid),
                }
            }
        }
        Ok(without_echoes(links))
    }

    async fn edition(&mut self, id: Uuid, only_edition: bool) -> Result<Vec<Link>, Error> {
        match self.links(id, &["track", "store_track"]).await {
            Err(Error::Remote(ClientError::Service { status: 404, .. })) if only_edition => {
                // A sole linked edition can be a stub. A detail read lets
                // the shared catalogue materialize its verified track list.
                match self.client.record(id, Some(self.language), None).await {
                    Ok(Read::Pending(_)) => Err(Error::Pending),
                    Ok(Read::Found { value, .. })
                        if value.record.id == id
                            && matches!(value.record.detail, Detail::Release(_)) =>
                    {
                        self.links(id, &["track", "store_track"]).await
                    }
                    Ok(_) => Err(Error::Invalid),
                    Err(err) => Err(Error::Remote(err)),
                }
            }
            // Other editions can remain unpublished. Compare all saved lists.
            Err(Error::Remote(ClientError::Service { status: 404, .. })) => Ok(vec![]),
            result => result,
        }
    }

    async fn group(
        &mut self,
        parent: &Parent,
        cache: &mut EditionCache,
        children: &[Child],
        listed: &mut Vec<Link>,
    ) -> Result<Vec<Link>, Error> {
        let links = self.links(parent.entity_id, &["release"]).await?;
        let claim = parent.ids.get("musicbrainz_release");
        let mut editions = BTreeMap::new();
        for link in &links {
            if !link.target.as_ref().is_some_and(|t| {
                t.kind == "release"
                    && claim.is_none_or(|value| t.scheme == "musicbrainz" && &t.value == value)
            }) {
                continue;
            }
            let id = link
                .entity_id
                .filter(|id| !id.is_nil())
                .ok_or(Error::Invalid)?;
            editions.insert(id, link);
            self.sources.insert(id);
        }
        if claim.is_some() && editions.len() != 1 {
            return Ok(vec![]);
        }
        // A choice among editions leaves some of the record's tracks out.
        let mut whole = editions.len() <= MAX_EDITIONS;
        let mut all = Vec::new();
        if editions.len() > MAX_EDITIONS {
            let saved = match parent.artist_id {
                Some(artist) => cache.saved(self.client, artist, parent.entity_id).await?,
                None => BTreeSet::new(),
            };
            let has_saved = editions.keys().any(|id| saved.contains(id));
            if has_saved {
                // Discography can group equivalent albums for display. Only
                // editions directly linked by this release group take part.
                editions.retain(|id, _| saved.contains(id));
            } else {
                // The verified group's title may differ from a local alias.
                // Keep all editions matching either spelling, then compare slots.
                editions.retain(|_, link| {
                    resolve::title(&parent.title, link)
                        || resolve::title(&parent.record.title, link)
                });
                if let Some(year) = parent.year {
                    editions.retain(|_, link| edition_year(link) == Some(year));
                }
                if editions.len() > MAX_EDITIONS
                    && let Some(day) = parent.record.date.as_deref().filter(|d| d.len() == 10)
                {
                    // The release group's full date identifies the original
                    // date cohort. Never truncate a set of tied editions.
                    editions.retain(|_, link| link.date.as_deref() == Some(day));
                }
            }
            if has_saved
                && editions.len() > MAX_EDITIONS
                && let Some(year) = parent.year
            {
                editions.retain(|_, link| edition_year(link).is_none_or(|value| value == year));
            }
            if editions.len() > MAX_EDITIONS || editions.is_empty() {
                return Err(Error::Limit);
            }
        }
        let only_edition = editions.len() == 1;
        let compare = !only_edition
            && claim.is_none()
            && children.len() >= 3
            && children
                .iter()
                .all(|child| child.duration_ms.is_some_and(|d| d > 0));
        let mut tracks: Option<Vec<Link>> = None;
        for id in editions.into_keys() {
            let list = self.edition(id, only_edition || compare).await?;
            if list.is_empty() && compare {
                return Ok(Vec::new());
            }
            whole &= !list.is_empty();
            all.extend(list.iter().cloned());
            if list.is_empty() || (compare && !resolve::same_edition(parent, children, &list)) {
                continue;
            }
            // Never pool disjoint slots from different pressings. A common
            // track must have one recording identity at the same disc/slot
            // in every published edition under consideration.
            if let Some(common) = tracks.as_mut() {
                common.retain(|link| {
                    let mut slot = list
                        .iter()
                        .filter(|other| {
                            other.medium == link.medium && other.position == link.position
                        })
                        .peekable();
                    link.entity_id.is_some()
                        && slot.peek().is_some()
                        && slot.all(|other| other.entity_id == link.entity_id)
                });
            } else {
                tracks = Some(list);
            }
        }
        if whole {
            *listed = all;
        }
        Ok(tracks.unwrap_or_default())
    }
}

/// Only a single unambiguous pressing with one recording can corroborate
/// a missing collaboration credit. Keep this optional read bounded.
pub(super) async fn single_recording(
    client: &Client,
    cache: &EditionCache,
    parent: &Parent,
    group: &Link,
) -> Option<Link> {
    let id = group.entity_id?;
    let mut sources = BTreeSet::new();
    let mut reader = Reader {
        client,
        language: &parent.language,
        batch: cache.batch.clone(),
        owner: parent.entity_id,
        revision: parent.revision,
        pages_left: 5,
        sources: &mut sources,
    };
    let editions = match reader.links(id, &["release"]).await {
        Err(Error::Remote(ClientError::Service { status: 404, .. })) => {
            let Read::Found { value, .. } =
                client.record(id, Some(&parent.language), None).await.ok()?
            else {
                return None;
            };
            if value.record.id != id
                || value.record.ids.get("musicbrainz") != Some(&group.target.as_ref()?.value)
            {
                return None;
            }
            reader.links(id, &["release"]).await.ok()?
        }
        result => result.ok()?,
    };
    let [edition] = editions.as_slice() else {
        return None;
    };
    if edition.target.as_ref()?.scheme != "musicbrainz" || !resolve::title(&group.title, edition) {
        return None;
    }
    let tracks = reader.edition(edition.entity_id?, true).await.ok()?;
    let [track] = tracks.as_slice() else {
        return None;
    };
    let target = track.target.as_ref()?;
    (target.kind == "recording"
        && target.scheme == "musicbrainz"
        && track.medium == Some(1)
        && track.position == Some(1)
        && track.entity_id.is_some_and(|id| !id.is_nil())
        && resolve::joint_credit(&parent.record, track))
    .then(|| track.clone())
}

fn edition_year(link: &Link) -> Option<i32> {
    link.date.as_deref()?.get(..4)?.parse().ok()
}

pub(super) async fn scope(
    client: &Client,
    parent: &Parent,
    cache: &mut EditionCache,
    sources: &mut BTreeSet<Uuid>,
    children: &[Child],
    // Every track of an album's record, when all of it could be read.
    listed: &mut Vec<Link>,
) -> Result<Vec<Link>, Error> {
    let mut reader = Reader {
        client,
        language: &parent.language,
        batch: cache.batch.clone(),
        pages_left: MAX_PAGES,
        owner: parent.entity_id,
        revision: parent.revision,
        sources,
    };
    let relations: &[_] = match (parent.kind.as_str(), &parent.record.detail) {
        ("tv", Detail::Tv(_)) | ("anime", Detail::Anime(_)) => &["season"],
        ("season", Detail::Anime(_) | Detail::Tv(_)) if parent.number.is_none() => {
            &["episode", "placement"]
        }
        ("season", Detail::Season(s) | Detail::AnimeSeason(s))
            if parent.number == Some(s.number) =>
        {
            &["episode"]
        }
        ("artist", Detail::Artist(_)) => &["release_group", "release", "store_release"],
        ("album", Detail::Release(_))
            if parent
                .ids
                .get("musicbrainz_release")
                .is_none_or(|id| parent.record.ids.get("musicbrainz") == Some(id)) =>
        {
            &["track", "store_track"]
        }
        ("album", Detail::ReleaseGroup(_)) => {
            return reader.group(parent, cache, children, listed).await;
        }
        _ => return Err(Error::Invalid),
    };
    let mut links = reader.links(parent.entity_id, relations).await?;
    if parent.kind == "album" {
        listed.clone_from(&links);
    }
    if matches!(parent.kind.as_str(), "anime" | "tv")
        && (parent.record.ids.contains_key("tvdb")
            || links
                .iter()
                .any(|link| link.relation == "season" && link.source.as_deref() == Some("thexem")))
    {
        // Both pages must describe the same series revision. Only the series
        // exposes source numbering across the boundaries of individual seasons.
        links.extend(reader.links(parent.entity_id, &["placement"]).await?);
        // The seasons that TheXEM's order replaces, for a show without it.
        if links
            .iter()
            .any(|link| link.relation == "season" && link.source.as_deref() == Some("thexem"))
        {
            links.extend(reader.links(parent.entity_id, &["source_season"]).await?);
        }
    }
    Ok(links)
}
