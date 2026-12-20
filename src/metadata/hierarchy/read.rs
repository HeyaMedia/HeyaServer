use super::{Parent, resolve};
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
pub(crate) struct EditionCache(VecDeque<ArtistEditions>);

impl EditionCache {
    pub(crate) fn invalidate(&mut self) {
        self.0.clear();
    }

    async fn saved(
        &mut self,
        client: &Client,
        artist: Uuid,
        group: Uuid,
    ) -> Result<BTreeSet<Uuid>, Error> {
        self.0.retain(|entry| entry.saved_at.elapsed() < CACHE_AGE);
        if let Some(entry) = self.0.iter().find(|entry| entry.id == artist) {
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
            if self.0.len() == MAX_CACHED_ARTISTS {
                self.0.pop_front();
            }
            self.0.push_back(ArtistEditions {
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
    Pending(Duration),
    Limit,
    Invalid,
    Remote(ClientError),
}

struct Reader<'a> {
    client: &'a Client,
    language: &'a str,
    pages_left: usize,
    owner: Uuid,
    revision: i64,
    sources: &'a mut BTreeSet<Uuid>,
}

impl Reader<'_> {
    async fn links(&mut self, id: Uuid, relations: &[&str]) -> Result<Vec<Link>, Error> {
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
        Ok(links)
    }

    async fn edition(&mut self, id: Uuid, only_edition: bool) -> Result<Vec<Link>, Error> {
        match self.links(id, &["track", "store_track"]).await {
            Err(Error::Remote(ClientError::Service { status: 404, .. })) if only_edition => {
                // A sole linked edition can be a stub. A detail read lets
                // the shared catalogue materialize its verified track list.
                match self.client.record(id, Some(self.language), None).await {
                    Ok(Read::Pending(p)) => Err(Error::Pending(p.retry_after)),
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
        let mut tracks: Option<Vec<Link>> = None;
        for id in editions.into_keys() {
            let list = self.edition(id, only_edition).await?;
            if list.is_empty() {
                continue;
            }
            // Never pool disjoint slots from different pressings. A common
            // track must have one recording identity at the same disc/slot
            // in every published edition under consideration.
            if let Some(common) = tracks.as_mut() {
                common.retain(|link| {
                    let mut slot = list.iter().filter(|other| {
                        other.medium == link.medium && other.position == link.position
                    }).peekable();
                    link.entity_id.is_some() && slot.peek().is_some()
                        && slot.all(|other| other.entity_id == link.entity_id)
                });
            } else {
                tracks = Some(list);
            }
        }
        Ok(tracks.unwrap_or_default())
    }
}

fn edition_year(link: &Link) -> Option<i32> {
    link.date.as_deref()?.get(..4)?.parse().ok()
}

pub(super) async fn scope(
    client: &Client,
    parent: &Parent,
    cache: &mut EditionCache,
    sources: &mut BTreeSet<Uuid>,
) -> Result<Vec<Link>, Error> {
    let mut reader = Reader {
        client,
        language: &parent.language,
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
        ("album", Detail::Release(_)) if parent.ids.get("musicbrainz_release")
            .is_none_or(|id| parent.record.ids.get("musicbrainz") == Some(id)) =>
        {
            &["track", "store_track"]
        }
        ("album", Detail::ReleaseGroup(_)) => return reader.group(parent, cache).await,
        _ => return Err(Error::Invalid),
    };
    reader.links(parent.entity_id, relations).await
}
