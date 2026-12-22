//! One entry that holds the work of two artists of one name, and guests bound
//! to a namesake. The artist that stays must be on MusicBrainz, and so must the
//! other one, under another ID. Which artist an album belongs to then takes:
//!
//! - an album record that credits one main artist of this name, and
//! - unless MusicBrainz itself credits the record, at least two such albums in
//!   what MusicBrainz lists for one namesake and none in the discography of the
//!   bound one. A store can hold two pages for one artist, or two artists on
//!   one page, so a store ID alone says nothing.
//!
//! Albums with several main artists and unmatched albums stay.

use super::{Check, Credit, Fill, PATIENCE, PAUSE, RETRY, fold, stamp};
use crate::metadata::{
    PROVIDER_ORDINAL, hierarchy,
    snapshots::{self, Proof},
    tag_mbid,
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use heya_metadata_client::{Client, Error, Read, Uuid, api::Search};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) const SOON: Duration = Duration::from_secs(5);
const AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Albums without a MusicBrainz ID needed to name their artist.
const PROOF: usize = 2;
const HITS: i64 = 50;

/// An artist record.
pub(super) struct Profile {
    record: Uuid,
    mbid: Option<Uuid>,
    ids: BTreeMap<String, String>,
    names: HashSet<String>,
}

/// One entry of a discography.
pub(super) struct Release {
    titles: Vec<String>,
    /// MusicBrainz lists it, not only a store.
    listed: bool,
    /// Printed names and MusicBrainz IDs.
    credits: Vec<(String, Uuid)>,
}

#[derive(Default)]
pub(super) struct Seen {
    profiles: HashMap<Uuid, (Instant, Arc<Profile>)>,
    releases: HashMap<Uuid, (Instant, Arc<Vec<Release>>)>,
    namesakes: HashMap<String, (Instant, Vec<(String, Uuid)>)>,
}

/// A title without the edition notes that stores add.
fn title(text: &str) -> String {
    let mut text = fold(text);
    loop {
        let cut = [('(', ')'), ('[', ']'), ('（', '）')]
            .into_iter()
            .find_map(|(open, close)| {
                text.ends_with(close)
                    .then(|| text.rfind(open))
                    .flatten()
                    .filter(|at| *at > 0)
            })
            .or_else(|| {
                [" - ep", " - single"]
                    .into_iter()
                    .find_map(|end| text.strip_suffix(end).map(str::len))
            });
        match cut {
            Some(at) => text.truncate(text[..at].trim_end().len()),
            None => return text,
        }
    }
}

/// The only main artist that a record credits.
pub(super) fn sole(credits: &[Credit]) -> Option<(Uuid, &Credit)> {
    let mut found: Option<(Uuid, &Credit)> = None;
    for credit in credits.iter().filter(|credit| !credit.featured) {
        let record = credit.record?;
        match found {
            Some((other, _)) if other != record => return None,
            Some((_, kept)) if kept.mbid.is_some() => {}
            _ => found = Some((record, credit)),
        }
    }
    found
}

/// The two records name one person.
fn share(a: &Profile, b: &Profile) -> bool {
    a.record == b.record || a.ids.iter().any(|(key, id)| b.ids.get(key) == Some(id))
}

/// The two records cannot be one person: a source gives them other IDs.
fn differ(a: &Profile, b: &Profile) -> bool {
    a.ids
        .iter()
        .any(|(key, id)| b.ids.get(key).is_some_and(|other| other != id))
}

fn holds(releases: &[Release], titles: &BTreeSet<String>) -> usize {
    titles
        .iter()
        .filter(|title| releases.iter().any(|r| r.titles.contains(title)))
        .count()
}

/// Reads of the service. `None` means that it has no answer yet, so the caller
/// decides nothing now.
struct Reader<'a> {
    client: &'a Client,
    seen: &'a mut Seen,
    until: Instant,
    /// A read gave no answer.
    unsure: bool,
}

impl Reader<'_> {
    fn late(&self) -> bool {
        Instant::now() > self.until
    }

    async fn profile(&mut self, id: Uuid) -> Option<Arc<Profile>> {
        let found = self.read_profile(id).await;
        self.unsure |= found.is_none();
        found
    }

    async fn releases(&mut self, artist: Uuid) -> Option<Arc<Vec<Release>>> {
        let found = self.read_releases(artist).await;
        self.unsure |= found.is_none();
        found
    }

    /// The MusicBrainz artists that a search for this name finds.
    async fn namesakes(&mut self, name: &str) -> Option<Vec<(String, Uuid)>> {
        let found = self.read_namesakes(name).await;
        self.unsure |= found.is_none();
        found
    }

    async fn read_profile(&mut self, id: Uuid) -> Option<Arc<Profile>> {
        if let Some((until, found)) = self.seen.profiles.get(&id)
            && *until > Instant::now()
        {
            return Some(found.clone());
        }
        if self.late() {
            return None;
        }
        let read = tokio::time::timeout(PATIENCE, self.client.record(id, None, None));
        let profile = match read.await {
            Ok(Ok(Read::Found { value, .. })) => {
                let record = value.record;
                Profile {
                    record: record.id,
                    mbid: record.ids.get("musicbrainz").and_then(|id| tag_mbid(id)),
                    names: record
                        .aliases
                        .iter()
                        .chain(record.original_title.iter())
                        .chain([&record.title])
                        .map(|name| fold(name))
                        .collect(),
                    ids: record.ids,
                }
            }
            Ok(Err(Error::Service {
                status: 404 | 410, ..
            })) => Profile {
                record: id,
                mbid: None,
                ids: BTreeMap::new(),
                names: HashSet::new(),
            },
            _ => return None,
        };
        let profile = Arc::new(profile);
        self.seen
            .profiles
            .insert(id, (Instant::now() + AGE, profile.clone()));
        Some(profile)
    }

    async fn read_releases(&mut self, artist: Uuid) -> Option<Arc<Vec<Release>>> {
        if let Some((until, found)) = self.seen.releases.get(&artist)
            && *until > Instant::now()
        {
            return Some(found.clone());
        }
        if self.late() {
            return None;
        }
        let read = tokio::time::timeout(PATIENCE, self.client.discography(artist));
        let found = read.await.ok()?.ok()?;
        let releases: Arc<Vec<Release>> = Arc::new(
            found
                .items
                .into_iter()
                .map(|item| Release {
                    titles: item
                        .aliases
                        .iter()
                        .chain([&item.title])
                        .map(|text| title(text))
                        .collect(),
                    listed: item
                        .versions
                        .iter()
                        .any(|v| v.source.as_deref() == Some("musicbrainz")),
                    credits: item
                        .versions
                        .iter()
                        .flat_map(|version| &version.credits)
                        .filter_map(|c| Some((fold(&c.name), tag_mbid(c.id.as_deref()?)?)))
                        .collect(),
                })
                .collect(),
        );
        self.seen
            .releases
            .insert(artist, (Instant::now() + AGE, releases.clone()));
        Some(releases)
    }

    async fn read_namesakes(&mut self, name: &str) -> Option<Vec<(String, Uuid)>> {
        if let Some((until, found)) = self.seen.namesakes.get(name)
            && *until > Instant::now()
        {
            return Some(found.clone());
        }
        if self.late() {
            return None;
        }
        let query = Search {
            q: name.to_owned(),
            kind: Some("artist".into()),
            limit: Some(HITS),
            ..Default::default()
        };
        let read = tokio::time::timeout(PATIENCE, self.client.search(&query));
        let found: Vec<(String, Uuid)> = read
            .await
            .ok()?
            .ok()?
            .into_iter()
            .filter_map(|hit| Some((fold(&hit.title), hit.musicbrainz?)))
            .collect();
        self.seen
            .namesakes
            .insert(name.to_owned(), (Instant::now() + AGE, found.clone()));
        Some(found)
    }

    /// The one MusicBrainz artist of this name, other than `bound`, that made
    /// the albums of `credited`. The inner `None` says that none is certain.
    async fn owner(
        &mut self,
        name: &str,
        bound: &Profile,
        credited: &Profile,
        // The ID that the album record itself credits.
        printed: Option<Uuid>,
        titles: &BTreeSet<String>,
    ) -> Option<Option<Arc<Profile>>> {
        if holds(&*self.releases(bound.record).await?, titles) > 0 {
            return Some(None);
        }
        if let Some(mbid) = printed {
            return Some(self.profile(credited.record).await.filter(|found| {
                found.mbid == Some(mbid) && bound.mbid.is_some_and(|other| other != mbid)
            }));
        }
        if titles.len() < PROOF {
            return Some(None);
        }
        let mut names = bound.names.clone();
        names.extend(credited.names.iter().cloned());
        names.insert(fold(name));
        let mut owners: BTreeMap<Uuid, Arc<Profile>> = BTreeMap::new();
        for (listed, mbid) in self.namesakes(&fold(name)).await? {
            // A name in another script can be an alias of this one.
            if Some(mbid) == bound.mbid || !names.contains(&listed) && listed.is_ascii() {
                continue;
            }
            let found = self.profile(mbid).await?;
            if found.mbid.is_none()
                || found.mbid == bound.mbid
                || found.names.is_disjoint(&names)
                || differ(&found, credited)
            {
                continue;
            }
            let releases = self.releases(found.record).await?;
            let listed = titles.iter().filter(|title| {
                releases
                    .iter()
                    .any(|r| r.listed && r.titles.contains(title))
            });
            if listed.count() >= PROOF {
                owners.insert(found.record, found);
            }
        }
        let mut owners = owners.into_values();
        let first = owners.next();
        Some(first.filter(|_| owners.next().is_none()))
    }
}

#[derive(sqlx::FromRow)]
struct Held {
    library: Uuid,
    artist: Uuid,
    name: String,
    bound: String,
    bound_record: Uuid,
    album: Uuid,
    title: String,
    shown: String,
    record: Uuid,
    /// An administrator placed its files.
    chosen: bool,
}

#[derive(sqlx::FromRow)]
struct Guest {
    library: Uuid,
    artist: Uuid,
    name: String,
    bound: String,
    bound_record: Uuid,
    title: String,
    album_artist: String,
    /// The records of the library's artists of the album artist's name.
    hosts: String,
}

fn artists(columns: &str, joins: &str) -> String {
    format!(
        "SELECT l.id AS library,e.id AS artist,e.title AS name,b.value AS bound,
                m.provider_entity_key AS bound_record,{columns}
         FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='artist' AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
           AND m.provider_entity_key IS NOT NULL
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         JOIN LATERAL (SELECT value FROM entities_details WHERE entity_id=e.id
             AND key='musicbrainz' AND ordinal>={PROVIDER_ORDINAL}
             ORDER BY ordinal LIMIT 1) b ON true
         {joins}"
    )
}

/// Move a whole entry to the record of the right artist.
async fn rebind(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    cache: &mut hierarchy::EditionCache,
    artist: Uuid,
    name: &str,
    owner: &Profile,
) -> Result<bool> {
    let Some(mbid) = owner.mbid else {
        return Ok(false);
    };
    let job = match work::Job::find(pool, artist).await {
        Ok(job) => job,
        Err(sqlx::Error::RowNotFound) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if job.match_state != "ready" || job.review_choice_key.is_some() {
        return Ok(false);
    }
    match snapshots::rebind_artist(pool, client, &job, owner.record, mbid, cache).await? {
        Proof::Bound => {
            tracing::info!(artist=%name, to=%mbid, "its work is by another artist of this name");
            return Ok(true);
        }
        Proof::Waiting => {}
        Proof::No => {
            state.tried.insert(artist, Instant::now() + RETRY);
        }
    }
    Ok(false)
}

/// Give the albums of a second artist their own entry. One entry in a pass.
async fn albums(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    cache: &mut hierarchy::EditionCache,
    until: Instant,
) -> Result<()> {
    let sql = artists(
        "a.id AS album,a.title,a.display_title AS shown,am.provider_entity_key AS record,
         EXISTS (SELECT FROM entities t JOIN entity_files x ON x.entity_id=t.id
             JOIN library_files_details d ON d.file_id=x.file_id AND d.key='assigned'
             WHERE t.parent_id=a.id) AS chosen",
        "JOIN entities a ON a.parent_id=e.id AND a.kind='album' AND a.available
         JOIN entity_metadata am ON am.entity_id=a.id AND am.match_state='ready'
           AND am.provider_entity_key IS NOT NULL
         WHERE l.kind='music' ORDER BY e.id,a.id",
    );
    let held: Vec<Held> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    let entry_stamp = |entry: &[Held]| {
        stamp(
            entry
                .iter()
                .map(|a| {
                    (
                        &a.name,
                        &a.bound,
                        a.bound_record,
                        a.album,
                        a.record,
                        a.chosen,
                    )
                })
                .collect::<Vec<_>>(),
        )
    };
    let changed: HashSet<Uuid> = held
        .chunk_by(|a, b| a.artist == b.artist)
        .filter(|entry| !state.is_settled(Check::Albums, entry[0].artist, entry_stamp(entry)))
        .map(|entry| entry[0].artist)
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    // A library whose credits are all read is checked; the others wait.
    let mut libraries: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for album in &held {
        libraries
            .entry(album.library)
            .or_default()
            .push(album.record);
    }
    let mut ready = HashSet::new();
    for (library, records) in libraries {
        if state.read_credits(pool, client, &records, until).await? {
            ready.insert(library);
        } else {
            // The first read after a start is long. Go on soon.
            state.next = Some(Instant::now() + SOON);
        }
    }
    let held: Vec<Held> = held
        .into_iter()
        .filter(|album| ready.contains(&album.library))
        .collect();
    // Every title that a library holds from each credited artist.
    let mut made: HashMap<(Uuid, Uuid), BTreeSet<String>> = HashMap::new();
    for album in &held {
        for credit in state.credits[&album.record].iter().filter(|c| !c.featured) {
            if let Some(record) = credit.record {
                made.entry((album.library, record))
                    .or_default()
                    .insert(title(&album.title));
            }
        }
    }
    let started = Instant::now();
    let mut entries: Vec<_> = held.chunk_by(|a, b| a.artist == b.artist).collect();
    entries.sort_by_key(|entry| state.tried.get(&entry[0].artist).copied());
    for entry in entries {
        let artist = &entry[0];
        let Some(mbid) = tag_mbid(&artist.bound) else {
            continue;
        };
        if !changed.contains(&artist.artist) {
            continue;
        }
        let seen = entry_stamp(entry);
        if state
            .tried
            .get(&artist.artist)
            .is_some_and(|at| *at > started)
        {
            continue;
        }
        // Albums whose only main artist has another record than the entry.
        let other: Vec<(&Held, Uuid, String, Option<Uuid>)> = entry
            .iter()
            .filter(|album| !album.chosen)
            .filter_map(|album| {
                let credits = &state.credits[&album.record];
                if credits
                    .iter()
                    .any(|c| c.record == Some(artist.bound_record) || c.mbid == Some(mbid))
                {
                    return None;
                }
                let (record, credit) = sole(credits)?;
                Some((album, record, credit.name.clone(), credit.mbid))
            })
            .collect();
        if other.is_empty() {
            state.settled.insert((Check::Albums, artist.artist), seen);
            continue;
        }
        if Instant::now() > until {
            state.next = Some(Instant::now() + SOON);
            break;
        }
        // An entry without an answer yet does not hold up the others.
        state.tried.insert(artist.artist, Instant::now() + PAUSE);
        let mut reader = Reader {
            client,
            seen: &mut state.seen,
            until,
            unsure: false,
        };
        let Some(bound) = reader.profile(artist.bound_record).await else {
            continue;
        };
        if bound.mbid != Some(mbid) {
            continue;
        }
        let mut owners: BTreeMap<Uuid, (Arc<Profile>, Vec<&Held>)> = BTreeMap::new();
        let mut asked: HashMap<Uuid, Option<Arc<Profile>>> = HashMap::new();
        for (album, record, printed, printed_id) in other {
            let Some(credited) = reader.profile(record).await else {
                continue;
            };
            let same_name =
                |name: &String| *name == fold(&artist.name) || bound.names.contains(name);
            if share(&bound, &credited)
                || !same_name(&printed) && !credited.names.iter().any(same_name)
            {
                continue;
            }
            let owner = match asked.get(&record) {
                Some(owner) => owner.clone(),
                None => {
                    let titles = &made[&(album.library, record)];
                    let found = reader.owner(&artist.name, &bound, &credited, printed_id, titles);
                    let Some(owner) = found.await else {
                        continue;
                    };
                    asked.insert(record, owner.clone());
                    owner
                }
            };
            let Some(owner) = owner else {
                continue;
            };
            let Some(own) = reader.releases(bound.record).await else {
                continue;
            };
            let names = BTreeSet::from([title(&album.title), title(&album.shown)]);
            if holds(&own, &names) == 0 {
                owners
                    .entry(owner.record)
                    .or_insert_with(|| (owner, Vec::new()))
                    .1
                    .push(album);
            }
        }
        if owners.is_empty() {
            if !reader.unsure {
                state.settled.insert((Check::Albums, artist.artist), seen);
            }
            continue;
        }
        let total: i64 =
            sqlx::query_scalar("SELECT count(*) FROM entities WHERE parent_id=$1 AND kind='album'")
                .bind(artist.artist)
                .fetch_one(pool)
                .await?;
        // All of it is by one other artist: the entry itself is wrong.
        if owners.len() == 1
            && let Some((owner, moving)) = owners.values().next()
            && moving.len() as i64 == total
        {
            if rebind(
                pool,
                client,
                state,
                cache,
                artist.artist,
                &artist.name,
                owner,
            )
            .await?
            {
                return Ok(());
            }
            continue;
        }
        for (owner, moving) in owners.into_values() {
            let Some(mbid) = owner.mbid else {
                continue;
            };
            let ids: Vec<Uuid> = moving.iter().map(|album| album.album).collect();
            sqlx::query(
                "INSERT INTO entities_details(entity_id,key,ordinal,value)
                 SELECT id,'namesake_artist',0,$2 FROM entities WHERE id=ANY($1)
                 ON CONFLICT(entity_id,key,ordinal) DO UPDATE SET value=excluded.value",
            )
            .bind(&ids)
            .bind(mbid.to_string())
            .execute(pool)
            .await?;
            let titles: Vec<&str> = moving.iter().map(|album| album.title.as_str()).collect();
            tracing::info!(artist=%artist.name, to=%mbid, ?titles,
                "moving albums of another artist of this name");
            crate::library::republish_albums(pool, artist.library, &ids).await?;
        }
        // An album that could not move now is tried again later.
        state.tried.insert(artist.artist, Instant::now() + RETRY);
        return Ok(());
    }
    Ok(())
}

/// A guest has no albums of its own. The discography of the album artist
/// names who played on the album. One entry in a pass.
async fn guests(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    cache: &mut hierarchy::EditionCache,
    until: Instant,
) -> Result<()> {
    let sql = artists(
        "al.title,p.title AS album_artist,
         coalesce((SELECT string_agg(hm.provider_entity_key::text,',' ORDER BY h.id)
             FROM entities h JOIN entity_metadata hm ON hm.entity_id=h.id AND hm.match_state='ready'
             WHERE h.library_id=l.id AND h.kind='artist'
               AND lower(btrim(h.title))=lower(btrim(p.title))),'') AS hosts",
        "JOIN music_credits c ON c.artist_id=e.id
         JOIN entities t ON t.id=c.entity_id AND t.kind='track' AND t.available
         JOIN entities al ON al.id=t.parent_id
         JOIN entities p ON p.id=al.parent_id
         WHERE l.kind='music'
           AND NOT EXISTS (SELECT FROM entities own WHERE own.parent_id=e.id)
         ORDER BY e.id,al.id",
    );
    let guests: Vec<Guest> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    let started = Instant::now();
    // Those asked longest ago go first, so that all get a turn.
    let mut entries: Vec<_> = guests.chunk_by(|a, b| a.artist == b.artist).collect();
    entries.sort_by_key(|songs| state.tried.get(&songs[0].artist).copied());
    'guests: for songs in entries {
        let guest = &songs[0];
        let Some(mbid) = tag_mbid(&guest.bound) else {
            continue;
        };
        let seen = stamp(
            songs
                .iter()
                .map(|s| (&s.name, &s.bound, &s.title, &s.album_artist, &s.hosts))
                .collect::<Vec<_>>(),
        );
        if state.is_settled(Check::Guest, guest.artist, seen)
            || state
                .tried
                .get(&guest.artist)
                .is_some_and(|at| *at > started)
        {
            continue;
        }
        if Instant::now() > until {
            state.next = Some(Instant::now() + SOON);
            break;
        }
        state.tried.insert(guest.artist, Instant::now() + PAUSE);
        let mut reader = Reader {
            client,
            seen: &mut state.seen,
            until,
            unsure: false,
        };
        let Some(own) = reader.releases(guest.bound_record).await else {
            continue;
        };
        let titles: BTreeSet<String> = songs.iter().map(|song| title(&song.title)).collect();
        // The bound artist has one of these albums, so it can be right.
        if holds(&own, &titles) > 0 {
            state.settled.insert((Check::Guest, guest.artist), seen);
            continue;
        }
        let mut found: Option<BTreeMap<Uuid, Arc<Profile>>> = None;
        for song in songs {
            let hosts: Vec<(Uuid, String)> = sqlx::query_as(
                "SELECT m.provider_entity_key,d.value FROM entities e
                 JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
                 JOIN entities_details d ON d.entity_id=e.id AND d.key='musicbrainz'
                   AND d.ordinal>=$3
                 WHERE e.library_id=$1 AND e.kind='artist'
                   AND lower(btrim(e.title))=lower(btrim($2))",
            )
            .bind(song.library)
            .bind(&song.album_artist)
            .bind(PROVIDER_ORDINAL)
            .fetch_all(pool)
            .await?;
            let wanted = title(&song.title);
            let mut players = BTreeMap::new();
            for (record, host) in hosts {
                let (Some(releases), Some(host)) = (reader.releases(record).await, tag_mbid(&host))
                else {
                    continue 'guests;
                };
                let credited: BTreeSet<Uuid> = releases
                    .iter()
                    .filter(|r| r.titles.contains(&wanted) && r.credits.iter().any(|c| c.1 == host))
                    .flat_map(|r| r.credits.iter().map(|c| c.1))
                    .filter(|id| *id != host && *id != mbid)
                    .collect();
                for id in credited {
                    let Some(player) = reader.profile(id).await else {
                        continue 'guests;
                    };
                    if player.mbid.is_some() && player.names.contains(&fold(&guest.name)) {
                        players.insert(player.record, player);
                    }
                }
            }
            match &mut found {
                None => found = Some(players),
                Some(found) => found.retain(|record, _| players.contains_key(record)),
            }
            if found.as_ref().is_some_and(BTreeMap::is_empty) {
                if !reader.unsure {
                    state.settled.insert((Check::Guest, guest.artist), seen);
                }
                continue 'guests;
            }
        }
        let mut found = found.unwrap_or_default().into_values();
        let (Some(owner), None) = (found.next(), found.next()) else {
            if !reader.unsure {
                state.settled.insert((Check::Guest, guest.artist), seen);
            }
            continue;
        };
        if rebind(
            pool,
            client,
            state,
            cache,
            guest.artist,
            &guest.name,
            &owner,
        )
        .await?
        {
            break;
        }
    }
    Ok(())
}

pub(super) async fn pass(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    cache: &mut hierarchy::EditionCache,
    until: Instant,
) -> Result<()> {
    albums(pool, client, state, cache, until).await?;
    guests(pool, client, state, cache, until).await
}
