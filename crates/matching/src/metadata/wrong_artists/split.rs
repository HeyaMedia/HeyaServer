//! One entry that holds the work of two artists of one name. The artist that
//! stays must be on MusicBrainz, and so must the other one, under another ID.
//! Which artist an album belongs to then takes:
//!
//! - an album record that credits one main artist of this name, and
//! - unless MusicBrainz itself credits the record, at least two such albums in
//!   what MusicBrainz lists for one namesake and none in the discography of the
//!   bound one. A store can hold two pages for one artist, or two artists on
//!   one page, so a store ID alone says nothing.
//!
//! Albums with several main artists and unmatched albums stay.

use super::{Check, Credit, Fill, PATIENCE, PAUSE, RETRY, fold, stamp};
use crate::Timestamp;
use crate::metadata::{
    PROVIDER_ORDINAL, album_editions, hierarchy,
    kept::{self, Kept},
    snapshots::{self, Proof},
    tag_mbid,
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use futures_util::future::join_all;
use heya_metadata_client::{
    Client, Error, Read, Uuid,
    api::{EditionSong, Search},
};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

pub(super) const SOON: Duration = Duration::from_secs(5);
const AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Albums without a MusicBrainz ID needed to name their artist.
const PROOF: usize = 2;
const HITS: i64 = 50;
/// Entries whose artists and names are asked for together, ahead of their turn.
const AHEAD: usize = 25;
/// An entry after the first one of a pass starts with this much time left, so
/// that few are cut off halfway.
const ROOM: Duration = Duration::from_secs(2);

/// An artist record.
pub(in crate::metadata) struct Profile {
    record: Uuid,
    pub(in crate::metadata) mbid: Option<Uuid>,
    ids: BTreeMap<String, String>,
    names: HashSet<String>,
}

/// The words of a name, without case, accents and punctuation.
pub(super) fn words(name: &str) -> Vec<String> {
    name.nfkd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
        .replace('&', " and ")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The name has Latin letters.
fn latin(words: &[String]) -> bool {
    words
        .iter()
        .flat_map(|word| word.chars())
        .any(|c| c.is_alphabetic() && c < '\u{250}')
}

/// The words that compare a whole name: without "the" in front, and "and".
pub(in crate::metadata) fn plain(name: &str) -> String {
    let mut words = words(name);
    if words.first().is_some_and(|word| word == "the") {
        words.remove(0);
    }
    words.retain(|word| word != "and");
    words.concat()
}

/// What stands between the artists of a credit, and between the two of a pair.
const JOINS: [&str; 14] = [
    " & ",
    " + ",
    ", ",
    " / ",
    " and ",
    " with ",
    " x ",
    " vs ",
    " vs. ",
    " feat ",
    " feat. ",
    " ft ",
    " ft. ",
    " featuring ",
];
const PAIRS: [&str; 4] = [" & ", " + ", " and ", " x "];

/// The names that a name joins, compared as `plain` does. One name gives none.
fn joined(name: &str, joins: &[&str]) -> Vec<String> {
    let mut text = name.to_lowercase();
    for join in joins {
        text = text.replace(join, "\n");
    }
    if !text.contains('\n') {
        return Vec::new();
    }
    text.split('\n')
        .map(plain)
        .filter(|part| !part.is_empty())
        .collect()
}

/// A name of five letters has 27 other artists one letter apart, and one of
/// ten has fewer than one.
const ALONE: usize = 10;
/// Shorter than [`ALONE`], a letter counts only with a second proof.
const PROVEN: usize = 5;

/// At most one letter apart, as "Travellers" and "Travelers", or two letters
/// that changed places, in names of at least `least` letters.
fn near(a: &str, b: &str, least: usize) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    if long == short {
        return true;
    }
    if short.len() < least || long.len() - short.len() > 1 {
        return false;
    }
    let at = long.iter().zip(&short).take_while(|(a, b)| a == b).count();
    if long.len() == short.len()
        && at + 1 < long.len()
        && long[at] == short[at + 1]
        && long[at + 1] == short[at]
        && long[at + 2..] == short[at + 2..]
    {
        return true;
    }
    let rest = if long.len() == short.len() {
        at + 1
    } else {
        at
    };
    long.get(at + 1..) == short.get(rest..)
}

impl Profile {
    /// Its title or an alias spells this name.
    pub(in crate::metadata) fn spells(&self, name: &str) -> bool {
        let ours = words(name).concat();
        !ours.is_empty() && self.names.iter().any(|n| words(n).concat() == ours)
    }

    /// The record is of one artist of a joint name, as "A" for "A & B", or of
    /// a pair that this name is one half of. Its ID then came from a tag that
    /// lists several artists.
    pub(super) fn member(&self, name: &str) -> bool {
        let ours = plain(name);
        if ours.is_empty() || self.names.iter().any(|n| plain(n) == ours) {
            return false;
        }
        let parts = joined(name, &JOINS);
        self.names
            .iter()
            .any(|theirs| parts.contains(&plain(theirs)) || joined(theirs, &PAIRS).contains(&ours))
    }

    /// Its title or an alias is this name, but for one letter. A name in
    /// another script says nothing.
    pub(super) fn close(&self, name: &str) -> bool {
        let ours = words(name);
        let mut compared = false;
        for theirs in self.names.iter().map(|name| words(name)) {
            if ours.is_empty() || theirs.is_empty() || latin(&theirs) != latin(&ours) {
                continue;
            }
            compared = true;
            if near(&ours.concat(), &theirs.concat(), ALONE) {
                return true;
            }
        }
        !compared
    }

    /// The record can be of the artist of this name. Only names that are all
    /// unlike it say otherwise. A name that holds all words of the other is
    /// like it, as "A feat. B" and "A". A name in another script says nothing.
    pub(in crate::metadata) fn fits(&self, name: &str) -> bool {
        let ours = words(name);
        let within = |a: &[String], b: &[String]| a.iter().all(|word| b.contains(word));
        let mut compared = false;
        for theirs in self.names.iter().map(|name| words(name)) {
            if ours.is_empty() || theirs.is_empty() || latin(&theirs) != latin(&ours) {
                continue;
            }
            compared = true;
            if within(&ours, &theirs)
                || within(&theirs, &ours)
                || near(&ours.concat(), &theirs.concat(), PROVEN)
            {
                return true;
            }
        }
        !compared
    }
}

/// Read an artist record, by its ID here or at MusicBrainz. None means that
/// the service has no answer yet. An unknown ID gives a record without names.
pub(in crate::metadata) async fn profile(client: &Client, id: Uuid) -> Option<Profile> {
    let read = tokio::time::timeout(PATIENCE, async {
        match client.record(id, None, None).await {
            Ok(Read::Redirect(to)) => client.record(to, None, None).await,
            found => found,
        }
    });
    Some(match read.await {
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
    })
}

/// One entry of a discography.
pub(super) struct Release {
    titles: Vec<String>,
    /// MusicBrainz lists it, not only a store.
    listed: bool,
}

#[derive(Default)]
pub(super) struct Seen {
    profiles: HashMap<Uuid, (Instant, Arc<Profile>)>,
    releases: HashMap<Uuid, (Instant, Arc<Vec<Release>>)>,
    namesakes: HashMap<String, (Instant, Vec<(String, Uuid)>)>,
    partners: HashMap<Uuid, (Instant, Arc<BTreeSet<Uuid>>)>,
    /// Albums moved since the last daily line.
    moved: usize,
    summed: Option<Instant>,
}

/// A title without the edition notes that stores add.
pub(super) fn title(text: &str) -> String {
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

/// The main artist of this name among several, as on a release of two artists.
fn namesake<'a>(credits: &'a [Credit], name: &str) -> Option<(Uuid, &'a Credit)> {
    let name = fold(name);
    let mut found: Option<(Uuid, &Credit)> = None;
    for credit in credits.iter().filter(|c| !c.featured && c.name == name) {
        let record = credit.record?;
        if found.is_some_and(|(other, _)| other != record) {
            return None;
        }
        found = Some((record, credit));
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

/// The MusicBrainz artists that a search for this name finds.
async fn search(client: &Client, name: &str) -> Option<Vec<(String, Uuid)>> {
    let query = Search {
        q: name.to_owned(),
        kind: Some("artist".into()),
        limit: Some(HITS),
        saved: Some(true),
        ..Default::default()
    };
    let read = tokio::time::timeout(PATIENCE, client.search(&query));
    let hits = read.await.ok()?.ok()?;
    Some(
        hits.into_iter()
            .filter_map(|hit| Some((fold(&hit.title), hit.musicbrainz?)))
            .collect(),
    )
}

/// Ask for the artists and names of the next entries at once. The service
/// takes them in one request, where each alone waits for others to join it.
async fn read_ahead(
    client: &Client,
    seen: &mut Seen,
    credits: &HashMap<Uuid, Vec<Credit>>,
    entries: &[&[Held]],
) {
    let now = Instant::now();
    let (mut records, mut names) = (BTreeSet::new(), BTreeSet::new());
    for entry in entries {
        let Some(mbid) = tag_mbid(&entry[0].bound) else {
            continue;
        };
        let other = others(credits, entry, mbid);
        records.insert(entry[0].bound_record);
        records.extend(other.iter().map(|(_, record, ..)| *record));
        if other.iter().any(|(.., printed)| printed.is_none()) {
            names.insert(fold(&entry[0].name));
        }
    }
    records.retain(|id| seen.profiles.get(id).is_none_or(|(until, _)| *until <= now));
    names.retain(|name| {
        seen.namesakes
            .get(name)
            .is_none_or(|(until, _)| *until <= now)
    });
    let profiles = join_all(
        records
            .into_iter()
            .map(async |id| (id, profile(client, id).await)),
    );
    let searches = join_all(names.into_iter().map(async |name| {
        let found = search(client, &name).await;
        (name, found)
    }));
    let (profiles, searches) = tokio::join!(profiles, searches);
    let until = Instant::now() + AGE;
    for (id, found) in profiles {
        if let Some(found) = found {
            seen.profiles.insert(id, (until, Arc::new(found)));
        }
    }
    for (name, found) in searches {
        if let Some(found) = found {
            seen.namesakes.insert(name, (until, found));
        }
    }
}

/// The longest untried entry first. An entry that is new to the queue, or whose
/// records changed, has no time and goes before all others.
fn in_turn(entries: &mut [&[Held]], tried: &HashMap<Uuid, Timestamp>) {
    entries.sort_by_key(|entry| (tried.get(&entry[0].artist).copied(), entry[0].artist));
}

/// Reads of the service. `None` means that it has no answer yet, so the caller
/// decides nothing now.
struct Reader<'a> {
    client: &'a Client,
    seen: &'a mut Seen,
    until: Instant,
    /// A read gave no answer.
    unsure: bool,
    /// A read was left for later because the time of the pass was up.
    cut: bool,
}

impl Reader<'_> {
    fn late(&mut self) -> bool {
        let late = Instant::now() > self.until;
        self.cut |= late;
        late
    }

    async fn profile(&mut self, id: Uuid) -> Option<Arc<Profile>> {
        let found = self.read_profile(id).await;
        if found.is_none() {
            self.unsure = true;
            tracing::info!(target: "heya::metadata::wrong_artists::split", id = %id, "no answer about a record; the entry waits");
        }
        found
    }

    async fn releases(&mut self, artist: Uuid) -> Option<Arc<Vec<Release>>> {
        let found = self.read_releases(artist).await;
        if found.is_none() {
            self.unsure = true;
            tracing::info!(target: "heya::metadata::wrong_artists::split", artist = %artist, "no answer about a discography; the entry waits");
        }
        found
    }

    /// The MusicBrainz artists that a search for this name finds.
    async fn namesakes(&mut self, name: &str) -> Option<Vec<(String, Uuid)>> {
        let found = self.read_namesakes(name).await;
        if found.is_none() {
            self.unsure = true;
            tracing::info!(target: "heya::metadata::wrong_artists::split", name = %name, "no answer about a search; the entry waits");
        }
        found
    }

    /// Whether releases that MusicBrainz holds say that this record is the
    /// artist's. `None` means that the service has no answer yet.
    async fn proven(&mut self, artist: Uuid, record: Uuid) -> Option<bool> {
        if self.late() {
            return None;
        }
        let read = tokio::time::timeout(PATIENCE, self.client.move_proof(artist, record));
        let proof = read.await.ok().and_then(Result::ok);
        self.unsure |= proof.is_none();
        proof.map(|proof| proof.holds())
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
        let profile = Arc::new(profile(self.client, id).await?);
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
        let found = search(self.client, name).await?;
        self.seen
            .namesakes
            .insert(name.to_owned(), (Instant::now() + AGE, found.clone()));
        Some(found)
    }

    /// The artists that an artist plays with, as a member or in its band.
    async fn partners(&mut self, artist: Uuid) -> Option<Arc<BTreeSet<Uuid>>> {
        if let Some((until, found)) = self.seen.partners.get(&artist)
            && *until > Instant::now()
        {
            return Some(found.clone());
        }
        if self.late() {
            return None;
        }
        let read = tokio::time::timeout(PATIENCE, self.client.memberships(artist)).await;
        let found = match read {
            Ok(Ok(found)) => found
                .members
                .iter()
                .chain(&found.groups)
                .filter_map(|other| other.musicbrainz)
                .collect(),
            Ok(Err(Error::Service {
                status: 404 | 410, ..
            })) => BTreeSet::new(),
            _ => {
                self.unsure = true;
                return None;
            }
        };
        let found = Arc::new(found);
        self.seen
            .partners
            .insert(artist, (Instant::now() + AGE, found.clone()));
        Some(found)
    }

    /// Whether two artists are one for the listener: one plays in the other, or
    /// they share members, as a singer and the band of that name.
    async fn linked(&mut self, a: &Profile, b: &Profile) -> Option<bool> {
        let (ours, theirs) = (
            self.partners(a.record).await?,
            self.partners(b.record).await?,
        );
        Some(
            a.mbid.is_some_and(|id| theirs.contains(&id))
                || b.mbid.is_some_and(|id| ours.contains(&id))
                || !ours.is_disjoint(&theirs),
        )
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
    ) -> Option<std::result::Result<Arc<Profile>, &'static str>> {
        if holds(&self.releases(bound.record).await?, titles) > 0 {
            return Some(Err("the entry's artist lists a title of this record"));
        }
        if let Some(mbid) = printed {
            let found = self.profile(credited.record).await?;
            let is_other =
                found.mbid == Some(mbid) && bound.mbid.is_some_and(|other| other != mbid);
            return Some(if is_other {
                Ok(found)
            } else {
                Err("the credited ID is not that of another MusicBrainz artist")
            });
        }
        if titles.len() < PROOF {
            return Some(Err("one title does not name an artist"));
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
        Some(match (first, owners.next()) {
            (Some(found), None) => Ok(found),
            (None, _) => Err("no artist of this name lists these titles"),
            _ => Err("several artists of this name list these titles"),
        })
    }
}

/// Whether every file has its own song: of its title and at its length within a
/// tenth, or, where one title is in Latin letters and the other is not, closer
/// still, as the titles then say nothing. One song alone proves nothing so: it
/// can stand on an album of the other artist, whose songs are not listed here.
fn sung(files: &[(String, Option<i64>)], songs: &[EditionSong]) -> bool {
    let mut used = HashSet::new();
    files.len() >= 2
        && !songs.is_empty()
        && files.iter().all(|(title, length)| {
            let Some(length) = *length else {
                return false;
            };
            let close = (length * 3 / 100).max(3_000);
            let latin_title = latin(&words(title));
            let closest = songs
                .iter()
                .enumerate()
                .filter(|(at, _)| !used.contains(at))
                .filter_map(|(at, song)| {
                    let off = (song.duration_ms? - length).abs();
                    let fits = if album_editions::same_title(title, &song.title) {
                        off <= length / 10
                    } else {
                        latin(&words(&song.title)) != latin_title && off <= close
                    };
                    fits.then_some((off, at))
                })
                .min();
            closest.is_some_and(|(_, at)| used.insert(at))
        })
}

/// A title as these signs compare it. A title that says nothing gives none.
fn telling(text: &str) -> Option<String> {
    let text = fold(text)
        .replace("(original mix)", "")
        .replace('&', " and ");
    let words = words(&text);
    let general = words.iter().all(|word| {
        matches!(
            word.as_str(),
            "intro" | "outro" | "interlude" | "untitled" | "track" | "skit"
        ) || word.chars().all(|c| c.is_ascii_digit())
    });
    (!general).then(|| words.concat())
}

/// Signs that hold for a release that the artist of the tag does not have:
/// four songs or more that all agree in title, whatever their lengths, as with
/// hidden tracks and long versions; or two or more, half of the album at least,
/// that agree in title and within two seconds, of the same year where both say
/// one.
fn titled(
    files: &[(String, Option<i64>)],
    songs: &[EditionSong],
    years: (Option<&str>, Option<&str>),
) -> bool {
    let mut used = HashSet::new();
    let (mut agree, mut exact) = (0, 0);
    for (title, length) in files {
        let Some(title) = telling(title) else {
            continue;
        };
        // The one closest in length, as versions share a title.
        let found = songs
            .iter()
            .enumerate()
            .filter(|(at, song)| {
                !used.contains(at) && telling(&song.title).as_ref() == Some(&title)
            })
            .map(|(at, song)| {
                let off = song.duration_ms.zip(*length).map(|(a, b)| (a - b).abs());
                (off.unwrap_or(i64::MAX), at)
            })
            .min();
        if let Some((off, at)) = found {
            used.insert(at);
            agree += 1;
            exact += usize::from(off <= 2_000);
        }
    }
    let year = !matches!(years, (Some(a), Some(b)) if a != b);
    files.len() >= 4 && agree == files.len() || exact >= 2 && exact * 2 >= files.len() && year
}

/// Whether the files of an album bear out the record that it is matched to:
/// their tags name it or its barcode, or they are the songs of one of its
/// editions. `None` means that the service has no answer yet.
pub(super) async fn borne_out(
    pool: &PgPool,
    client: &Client,
    album: Uuid,
    record: Uuid,
) -> Result<Option<bool>> {
    let tagged: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entities t
             JOIN entity_files x ON x.entity_id=t.id
             JOIN file_details d ON d.file_id=x.file_id
                 AND d.key IN ('probe_music_tag_musicbrainz_albumid',
                     'probe_music_tag_musicbrainz_releasegroupid')
             WHERE t.parent_id=$1 AND tag_mbid(d.value)=$2)",
    )
    .bind(album)
    .bind(record)
    .fetch_one(pool)
    .await?;
    if tagged {
        return Ok(Some(true));
    }
    let files: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT title,duration_ms FROM entities WHERE parent_id=$1 AND kind='track' AND available",
    )
    .bind(album)
    .fetch_all(pool)
    .await?;
    if files.is_empty() {
        return Ok(Some(false));
    }
    let codes: Vec<String> = sqlx::query_scalar(
        "SELECT ltrim(d.value,'0') FROM entities t
         JOIN entity_files x ON x.entity_id=t.id
         JOIN file_details d ON d.file_id=x.file_id
             AND d.key='probe_music_tag_barcode'
         WHERE t.parent_id=$1 AND ltrim(d.value,'0')<>''",
    )
    .bind(album)
    .fetch_all(pool)
    .await?;
    let coded = |code: &Option<String>| {
        code.as_deref().is_some_and(|code| {
            codes
                .iter()
                .any(|ours| ours == code.trim_start_matches('0'))
        })
    };
    let year: Option<String> = sqlx::query_scalar(
        "SELECT min(left(d.value,4)) FROM entities t
         JOIN entity_files x ON x.entity_id=t.id
         JOIN file_details d ON d.file_id=x.file_id
             AND d.key='probe_music_tag_date'
         WHERE t.parent_id=$1",
    )
    .bind(album)
    .fetch_one(pool)
    .await?;
    let read = tokio::time::timeout(PATIENCE, client.editions(record, files.len()));
    Ok(match read.await {
        Ok(Ok(found)) => Some(found.editions.iter().any(|e| {
            let theirs = e.date.as_deref().and_then(|date| date.get(..4));
            coded(&e.barcode)
                        || sung(&files, &e.songs)
                        // The caller asks only for releases that the artist of
                        // the tag does not have.
                        || titled(&files, &e.songs, (year.as_deref(), theirs))
        })),
        Ok(Err(Error::Service {
            status: 404 | 410, ..
        })) => Some(false),
        _ => None,
    })
}

/// The albums of matched artists, kept between rounds.
pub(super) type Rows = Kept<Held>;

#[derive(Clone, sqlx::FromRow)]
pub(super) struct Held {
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

fn artists(columns: &str, joins: &str) -> String {
    format!(
        "SELECT l.id AS library,e.id AS artist,e.title AS name,b.value AS bound,
                m.provider_entity_key AS bound_record,{columns}
         FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='artist' AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
           AND m.provider_entity_key IS NOT NULL
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=e.id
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
            tracing::info!(target: "heya::metadata::wrong_artists::split", artist=%name, to=%mbid, "its work is by another artist of this name");
            return Ok(true);
        }
        Proof::Waiting => {}
        Proof::No => {
            state.tried.insert(artist, Instant::now() + RETRY);
        }
    }
    Ok(false)
}

/// The matched albums of matched artists, of all or of the `only` artists.
async fn matched(pool: &PgPool, only: Option<&[Uuid]>) -> sqlx::Result<Vec<Held>> {
    let narrow = only.map_or("", |_| " AND e.id=ANY($1)");
    let sql = artists(
        "a.id AS album,a.title,a.display_title AS shown,am.provider_entity_key AS record,
         a.id IN (SELECT t.parent_id FROM file_details d
             JOIN entity_files x ON x.file_id=d.file_id JOIN entities t ON t.id=x.entity_id
             WHERE d.key='assigned' AND t.parent_id IS NOT NULL) AS chosen",
        &format!(
            "JOIN entities a ON a.parent_id=e.id AND a.kind='album' AND a.available
             JOIN entity_metadata am ON am.entity_id=a.id AND am.match_state='ready'
               AND am.provider_entity_key IS NOT NULL
             WHERE l.kind='music'{narrow} ORDER BY e.id,a.id"
        ),
    );
    let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql));
    if let Some(only) = only {
        query = query.bind(only);
    }
    query.fetch_all(pool).await
}

/// What the check of an entry's albums reads of them.
fn entry_stamp(entry: &[Held]) -> u64 {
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
}

/// The records of matched albums whose credits are not read, with their
/// libraries.
async fn without_credits(pool: &PgPool) -> sqlx::Result<Vec<(Uuid, Uuid)>> {
    // The unread records are few, so find them first. They are of albums that
    // [`matched`] returns.
    sqlx::query_as(
        "WITH unread AS MATERIALIZED (
             SELECT entity_id,provider_entity_key AS record FROM entity_metadata
             WHERE kind='album' AND match_state='ready' AND provider_entity_key IS NOT NULL
               AND provider_entity_key NOT IN (SELECT record FROM artist_credit_reads))
         SELECT DISTINCT a.library_id,u.record FROM unread u
         CROSS JOIN LATERAL (
             SELECT a.library_id FROM entities a
             JOIN libraries l ON l.id=a.library_id AND l.kind='music' AND l.removed_at IS NULL
             JOIN entities e ON e.id=a.parent_id AND e.kind='artist' AND e.available
             JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
                 AND m.provider_entity_key IS NOT NULL AND m.review_choice_key IS NULL
                 AND m.dismissed_fingerprint IS NULL
             WHERE a.id=u.entity_id AND a.available AND EXISTS (SELECT FROM entity_fields b
                 WHERE b.field_type='detail' AND b.entity_id=e.id AND b.key='musicbrainz' AND b.ordinal>=$1)
             OFFSET 0) a",
    )
    .bind(PROVIDER_ORDINAL)
    .fetch_all(pool)
    .await
}

/// Every title of the matched albums in a library that credit this artist, as
/// they are now.
async fn titles_held(pool: &PgPool, library: Uuid, artist: Uuid) -> sqlx::Result<BTreeSet<String>> {
    let titles: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT al.title FROM artist_credits c
         JOIN entity_metadata m ON m.provider_entity_key=c.record AND m.match_state='ready'
         JOIN entities al ON al.id=m.entity_id AND al.kind='album' AND al.available
             AND al.library_id=$1
         JOIN entities a ON a.id=al.parent_id AND a.kind='artist' AND a.available
         JOIN entity_metadata am ON am.entity_id=a.id AND am.match_state='ready'
             AND am.provider_entity_key IS NOT NULL AND am.review_choice_key IS NULL
             AND am.dismissed_fingerprint IS NULL
         WHERE c.artist_record=$2 AND NOT c.featured AND EXISTS (SELECT FROM entity_fields b
             WHERE b.field_type='detail' AND b.entity_id=a.id AND b.key='musicbrainz' AND b.ordinal>=$3)",
    )
    .bind(library)
    .bind(artist)
    .bind(PROVIDER_ORDINAL)
    .fetch_all(pool)
    .await?;
    Ok(titles.iter().map(|held| title(held)).collect())
}

/// Albums whose only main artist has another record than the entry, with that
/// record and the name and ID that they print.
fn others<'a>(
    credits: &HashMap<Uuid, Vec<Credit>>,
    entry: &'a [Held],
    mbid: Uuid,
) -> Vec<(&'a Held, Uuid, String, Option<Uuid>)> {
    entry
        .iter()
        .filter(|album| !album.chosen)
        .filter_map(|album| {
            let credits = &credits[&album.record];
            if credits
                .iter()
                .any(|c| c.record == Some(album.bound_record) || c.mbid == Some(mbid))
            {
                return None;
            }
            let (record, credit) = sole(credits).or_else(|| namesake(credits, &album.name))?;
            Some((album, record, credit.name.clone(), credit.mbid))
        })
        .collect()
}

/// Say why an album of another record stays, so that a check that moves nothing
/// shows its reason.
fn stays(entry: &Held, album: &Held, why: &str) {
    tracing::info!(target: "heya::metadata::wrong_artists::split", artist=%entry.name, title=%album.title, album=%album.album,
        record=%album.record, why, "the album stays");
}

/// Give the albums of a second artist their own entry. One entry in a pass.
async fn albums(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    cache: &mut hierarchy::EditionCache,
    until: Instant,
) -> Result<()> {
    let scope = state
        .albums
        .scope(pool, "kept_split", kept::ARTISTS)
        .await?;
    let rows = matched(pool, scope.only.as_deref()).await?;
    let held = state.albums.update(scope, rows, |album| album.artist);
    // An album whose move was taken back is no part of what the check reads.
    // Left out before the stamps: an entry with nothing else is not in line,
    // and the others are compared with what they were settled as.
    let taken_back = taken_back(pool).await?;
    let held: Vec<Held> = held
        .into_iter()
        .filter(|album| !taken_back.contains(&(album.album, album.record.to_string())))
        .collect();
    let changed: HashSet<Uuid> = held
        .chunk_by(|a, b| a.artist == b.artist)
        .filter(|entry| !state.is_settled(Check::Albums, entry[0].artist, entry_stamp(entry)))
        .map(|entry| entry[0].artist)
        .collect();
    let open: Vec<Uuid> = changed.iter().copied().collect();
    state.albums.keep(pool, "kept_split", &open).await?;
    if changed.is_empty() {
        return Ok(());
    }
    // A library whose credits are all read is checked; the others wait.
    let mut unread: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for (library, record) in without_credits(pool).await? {
        unread.entry(library).or_default().push(record);
    }
    let mut waiting = HashSet::new();
    for (library, records) in unread {
        if !state.read_credits(pool, client, &records, until).await? {
            waiting.insert(library);
            // The first read of a library is long. Go on soon.
            state.next = Some(Instant::now() + SOON);
        }
    }
    let held: Vec<Held> = held
        .into_iter()
        .filter(|album| changed.contains(&album.artist) && !waiting.contains(&album.library))
        .collect();
    let records: Vec<Uuid> = held.iter().map(|album| album.record).collect();
    if !state.read_credits(pool, client, &records, until).await? {
        state.next = Some(Instant::now() + SOON);
        return Ok(());
    }
    let started = Instant::now();
    let mut entries: Vec<_> = held.chunk_by(|a, b| a.artist == b.artist).collect();
    // Most entries have no album of another artist. That needs no read, so say
    // so for all of them before the time goes to the others.
    let clear: Vec<(Uuid, u64)> = entries
        .iter()
        .filter(|entry| {
            tag_mbid(&entry[0].bound)
                .is_some_and(|mbid| others(&state.credits, entry, mbid).is_empty())
        })
        .map(|entry| (entry[0].artist, entry_stamp(entry)))
        .collect();
    for &(artist, seen) in &clear {
        state.settle(Check::Albums, artist, seen);
    }
    let clear: HashSet<Uuid> = clear.into_iter().map(|(artist, _)| artist).collect();
    entries.retain(|entry| !clear.contains(&entry[0].artist));
    // Kept in the database: a restart goes on where it was.
    let tried: HashMap<Uuid, Timestamp> = sqlx::query_as(
        "SELECT entity_id,due_at FROM steps WHERE family='check' AND step='kept_split'",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    entries.retain(|entry| {
        state
            .tried
            .get(&entry[0].artist)
            .is_none_or(|at| *at <= started)
    });
    in_turn(&mut entries, &tried);
    let mut read = 0;
    for (turn, entry) in entries.iter().copied().enumerate() {
        let artist = &entry[0];
        let Some(mbid) = tag_mbid(&artist.bound) else {
            continue;
        };
        if !changed.contains(&artist.artist) {
            continue;
        }
        let seen = entry_stamp(entry);
        if turn > 0 && Instant::now() + ROOM > until {
            state.next = Some(Instant::now() + SOON);
            break;
        }
        if turn == read {
            read = (turn + AHEAD).min(entries.len());
            read_ahead(
                client,
                &mut state.seen,
                &state.credits,
                &entries[turn..read],
            )
            .await;
        }
        let other = others(&state.credits, entry, mbid);
        if other.is_empty() {
            state.settle(Check::Albums, artist.artist, seen);
            continue;
        }
        // An entry without an answer yet does not hold up the others.
        state.tried.insert(artist.artist, Instant::now() + PAUSE);
        // Last in line, whether it ends with an answer or without one.
        sqlx::query(
            "UPDATE steps SET due_at=now() WHERE family='check' AND step='kept_split' AND entity_id=$1",
        )
        .bind(artist.artist)
        .execute(pool)
        .await?;
        let mut reader = Reader {
            client,
            seen: &mut state.seen,
            until,
            unsure: false,
            cut: false,
        };
        let Some(bound) = reader.profile(artist.bound_record).await else {
            continue;
        };
        if bound.mbid != Some(mbid) {
            continue;
        }
        let mut owners: BTreeMap<Uuid, (Arc<Profile>, Vec<&Held>)> = BTreeMap::new();
        let mut asked: HashMap<Uuid, std::result::Result<Arc<Profile>, &'static str>> =
            HashMap::new();
        for (album, record, printed, printed_id) in other {
            let Some(credited) = reader.profile(record).await else {
                continue;
            };
            let same_name =
                |name: &String| *name == fold(&artist.name) || bound.names.contains(name);
            if share(&bound, &credited) {
                stays(
                    artist,
                    album,
                    "the credited record is the entry's own artist",
                );
                continue;
            }
            if !same_name(&printed) && !credited.names.iter().any(same_name) {
                stays(artist, album, "the record credits another name");
                continue;
            }
            let owner = match asked.get(&record) {
                Some(owner) => owner.clone(),
                None => {
                    let titles = &titles_held(pool, album.library, record).await?;
                    let found = reader.owner(&artist.name, &bound, &credited, printed_id, titles);
                    let Some(owner) = found.await else {
                        continue;
                    };
                    asked.insert(record, owner.clone());
                    owner
                }
            };
            let owner = match owner {
                Ok(owner) => owner,
                Err(why) => {
                    stays(artist, album, why);
                    continue;
                }
            };
            // The name in the tags must be a name of the artist that gets it.
            let spelled = plain(&artist.name);
            if !owner.names.iter().any(|name| plain(name) == spelled) {
                stays(artist, album, "the other artist does not spell the name so");
                continue;
            }
            // A singer and the band of that name keep one page.
            match reader.linked(&bound, &owner).await {
                Some(false) => {}
                Some(true) => {
                    stays(artist, album, "the two artists are one for the listener");
                    continue;
                }
                None => {
                    stays(artist, album, "no answer about the artist's members");
                    continue;
                }
            }
            let Some(own) = reader.releases(bound.record).await else {
                continue;
            };
            let names = BTreeSet::from([title(&album.title), title(&album.shown)]);
            if holds(&own, &names) > 0 {
                stays(artist, album, "the entry's artist lists the album");
                continue;
            }
            // A shop names the artist of an album only by name, and its page
            // can hang on another of that name. So no album moves without
            // the word of releases that MusicBrainz itself holds.
            match reader.proven(owner.record, album.record).await {
                Some(true) => {}
                Some(false) => {
                    stays(
                        artist,
                        album,
                        "no release of MusicBrainz bears out this move",
                    );
                    continue;
                }
                None => {
                    stays(artist, album, "no answer about the proof of this move");
                    continue;
                }
            }
            match borne_out(pool, client, album.album, album.record).await? {
                Some(true) => {}
                Some(false) => {
                    // Its own match is in doubt: listed, not changed.
                    stays(
                        artist,
                        album,
                        "the files do not bear out this album's record",
                    );
                    continue;
                }
                None => {
                    reader.unsure = true;
                    stays(artist, album, "no answer about the editions of the record");
                    continue;
                }
            }
            owners
                .entry(owner.record)
                .or_insert_with(|| (owner, Vec::new()))
                .1
                .push(album);
        }
        if reader.cut {
            // It goes on where it stopped, with what it read, and so it stays
            // first in line.
            sqlx::query(
                "UPDATE steps SET due_at='epoch'
                 WHERE family='check' AND step='kept_split' AND entity_id=$1",
            )
            .bind(artist.artist)
            .execute(pool)
            .await?;
        }
        if owners.is_empty() {
            // A read that was left for later decides nothing either.
            if !reader.unsure && !reader.cut {
                state.settle(Check::Albums, artist.artist, seen);
            }
            continue;
        }
        let current = matched(pool, Some(&[artist.artist])).await?;
        let read: Vec<Held> = current
            .iter()
            .filter(|album| !taken_back.contains(&(album.album, album.record.to_string())))
            .cloned()
            .collect();
        if entry_stamp(&read) != seen {
            state.albums.replace(artist.artist, current);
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
            && !holds_albums(pool, artist.artist).await?
        {
            let albums: Vec<Uuid> = moving.iter().map(|album| album.album).collect();
            let Some(to) = owner.mbid else {
                continue;
            };
            // Marked first: a stop in between must not leave a move without
            // its way back.
            let former = format!("{} {mbid}", artist.bound_record);
            mark(pool, &albums, to, Some(&former)).await?;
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
                tracing::info!(target: "heya::metadata::wrong_artists::split", artist=%artist.name, entry=%artist.artist, ?albums,
                    from=%mbid, from_record=%artist.bound_record, %to,
                    "moved a whole entry to another artist of this name");
                state.seen.moved += albums.len();
                return Ok(());
            }
            unmark(pool, &albums).await?;
            continue;
        }
        let from = mbid;
        for (owner, moving) in owners.into_values() {
            let Some(mbid) = owner.mbid else {
                continue;
            };
            let ids: Vec<Uuid> = moving.iter().map(|album| album.album).collect();
            mark(pool, &ids, mbid, None).await?;
            let titles: Vec<&str> = moving.iter().map(|album| album.title.as_str()).collect();
            // The way back is a row of `UNDO` for each.
            tracing::info!(target: "heya::metadata::wrong_artists::split", artist=%artist.name, entry=%artist.artist, %from, to=%mbid,
                albums=?ids, ?titles, "moving albums of another artist of this name");
            crate::library::republish_albums(pool, artist.library, &ids).await?;
            state.seen.moved += ids.len();
        }
        // An album that could not move now is tried again later.
        state.tried.insert(artist.artist, Instant::now() + RETRY);
        return Ok(());
    }
    Ok(())
}

/// A row of this job names a moved album that goes back to the artist that its
/// tags name. Its state then holds the album's record, and while the album
/// keeps that record, no check moves it again.
const UNDO: &str = "namesake_undo:1";
/// On the albums of an entry that moved whole: the record and the MusicBrainz ID
/// that the entry had.
const FROM: &str = "namesake_from";

/// The albums that no check moves again, each with the record that it keeps.
async fn taken_back(pool: &PgPool) -> sqlx::Result<HashSet<(Uuid, String)>> {
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT entity_id,input_state FROM steps WHERE family='check' AND step=$1")
            .bind(UNDO)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

/// Whether an album of the entry is held in `UNDO`, whatever its row says. Then
/// no check changes the entry itself, its name or its record: at most single
/// albums of it move.
pub(super) async fn holds_albums(pool: &PgPool, artist: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entities a
             JOIN steps c ON c.family='check' AND c.step=$2 AND c.entity_id=a.id
             WHERE a.parent_id=$1 AND a.kind='album')",
    )
    .bind(artist)
    .bind(UNDO)
    .fetch_one(pool)
    .await
}

/// Name the artist that moved albums belong to.
async fn mark(pool: &PgPool, albums: &[Uuid], to: Uuid, from: Option<&str>) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',a.id,m.key,0,m.value FROM entities a
         CROSS JOIN (VALUES ('namesake_artist',$2),($4,$3)) m(key,value)
         WHERE a.id=ANY($1) AND m.value IS NOT NULL
         ON CONFLICT(entity_id,key,ordinal) WHERE field_type='detail' DO UPDATE SET value=excluded.value",
    )
    .bind(albums)
    .bind(to.to_string())
    .bind(from)
    .bind(FROM)
    .execute(pool)
    .await?;
    Ok(())
}

async fn unmark(pool: &PgPool, albums: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM entity_fields WHERE field_type='detail' AND entity_id=ANY($1) AND key IN ('namesake_artist',$2)",
    )
    .bind(albums)
    .bind(FROM)
    .execute(pool)
    .await?;
    Ok(())
}

/// Say how the taking back of a move ended: with the record that the album
/// keeps, or why nothing was done.
async fn answered(pool: &PgPool, album: Uuid, state: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO steps(family,step,entity_id,input_state,due_at,waited)
         VALUES ('check',$1,$2,$3,now(),0)
         ON CONFLICT(step,entity_id) WHERE family='check' DO UPDATE SET input_state=excluded.input_state",
    )
    .bind(UNDO)
    .bind(album)
    .bind(state)
    .execute(pool)
    .await?;
    Ok(())
}

/// An entry that moved whole goes back whole, with all that moved with it.
async fn give_back(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    artist: Uuid,
    record: Uuid,
    mbid: Uuid,
) -> Result<()> {
    let albums: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT a.id,m.provider_entity_key FROM entities a
         JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=a.id AND d.key=$2
         LEFT JOIN entity_metadata m ON m.entity_id=a.id
         WHERE a.parent_id=$1",
    )
    .bind(artist)
    .bind(FROM)
    .fetch_all(pool)
    .await?;
    let job = match work::Job::find(pool, artist).await {
        Ok(job) => Some(job),
        Err(sqlx::Error::RowNotFound) => None,
        Err(error) => return Err(error.into()),
    };
    // A match that an administrator chose since stays.
    let job = job.filter(|job| job.match_state == "ready" && job.review_choice_key.is_none());
    let back = match job {
        Some(job) => {
            // The entry set this ID aside when it left it.
            sqlx::query(
                "DELETE FROM entity_fields
                 WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz_rejected' AND lower(value)=$2",
            )
            .bind(artist)
            .bind(mbid.to_string())
            .execute(pool)
            .await?;
            snapshots::rebind_artist(pool, client, &job, record, mbid, cache).await?
        }
        None => Proof::No,
    };
    match back {
        // Asked again in the next pass.
        Proof::Waiting => return Ok(()),
        Proof::No => {
            tracing::warn!(target: "heya::metadata::wrong_artists::split", entry=%artist, to=%mbid, "a whole entry could not be taken back");
            for (album, _) in albums {
                answered(pool, album, "failed").await?;
            }
        }
        Proof::Bound => {
            let ids: Vec<Uuid> = albums.iter().map(|album| album.0).collect();
            unmark(pool, &ids).await?;
            for (album, record) in albums {
                let state = record.map_or_else(|| "none".into(), |id| id.to_string());
                answered(pool, album, &state).await?;
            }
            tracing::info!(target: "heya::metadata::wrong_artists::split", entry=%artist, to=%mbid, "took back the move of a whole entry");
        }
    }
    Ok(())
}

async fn take_back(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    type Asked = (Uuid, Uuid, Uuid, Option<Uuid>, Option<String>);
    let asked: Vec<Asked> = sqlx::query_as(
        "SELECT a.id,a.library_id,a.parent_id,m.provider_entity_key,
           (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=a.id AND key=$2 AND ordinal=0)
         FROM steps c
         JOIN entities a ON c.family='check' AND a.id=c.entity_id AND a.kind='album' AND a.available
         LEFT JOIN entity_metadata m ON m.entity_id=a.id
         WHERE c.step=$1 AND c.input_state=''",
    )
    .bind(UNDO)
    .bind(FROM)
    .fetch_all(pool)
    .await?;
    let mut entries = HashSet::new();
    for (album, library, artist, record, from) in asked {
        let former = from
            .as_deref()
            .and_then(|from| from.split_once(' '))
            .and_then(|(record, mbid)| Some((record.parse().ok()?, tag_mbid(mbid)?)));
        if let Some((former, mbid)) = former {
            if entries.insert(artist) {
                give_back(pool, client, cache, artist, former, mbid).await?;
            }
            continue;
        }
        unmark(pool, &[album]).await?;
        crate::library::republish_albums(pool, library, &[album]).await?;
        let state = record.map_or_else(|| "none".into(), |id| id.to_string());
        answered(pool, album, &state).await?;
        tracing::info!(target: "heya::metadata::wrong_artists::split", %album, "took back the move of an album");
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
    let summed = state.seen.summed.get_or_insert_with(Instant::now);
    if summed.elapsed() >= AGE {
        *summed = Instant::now();
        let albums = std::mem::take(&mut state.seen.moved);
        tracing::info!(target: "heya::metadata::wrong_artists::split",
            albums,
            "albums moved to other artists of their name in a day"
        );
    }
    take_back(pool, client, cache).await?;
    albums(pool, client, state, cache, until).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn songs_bear_out_an_edition_by_their_lengths() {
        let song = |title: &str, duration_ms| EditionSong {
            title: title.into(),
            disc: 1,
            position: 1,
            duration_ms,
        };
        let file = |title: &str, length| (title.to_owned(), Some(length));
        // One song alone proves nothing so.
        assert!(!sung(
            &[file("One", 200_000)],
            &[song("One", Some(200_000))]
        ));
        let both = [file("One", 200_000), file("Two", 100_000)];
        assert!(sung(
            &both,
            &[song("One", Some(215_000)), song("Two", Some(100_000))]
        ));
        assert!(!sung(&both, &[song("One", Some(200_000))]));
        // A romanised title and the original one: the length decides.
        let romanised = [file("Nomad", 232_000), file("Kaze", 100_000)];
        let kaze = song("風", Some(100_000));
        assert!(sung(
            &romanised,
            &[song("ノマド", Some(233_000)), kaze.clone()]
        ));
        assert!(!sung(
            &romanised,
            &[song("ノマド", Some(240_000)), kaze.clone()]
        ));
        assert!(!sung(&romanised, &[song("Other", Some(232_000)), kaze]));
    }

    #[test]
    fn titles_bear_out_a_release_that_the_other_artist_lacks() {
        let song = |title: &str, seconds: i64| EditionSong {
            title: title.into(),
            disc: 1,
            position: 1,
            duration_ms: Some(seconds * 1000),
        };
        let file = |title: &str, seconds: i64| (title.to_owned(), Some(seconds * 1000));
        // All titles, one long version among them.
        let files = [
            file("Straws", 100),
            file("Gleam", 200),
            file("Art", 300),
            file("Hop", 400),
        ];
        let songs = [
            song("Straws", 100),
            song("Gleam", 200),
            song("Art", 900),
            song("Hop", 400),
        ];
        assert!(titled(&files, &songs, (Some("2010"), Some("2010"))));
        // Three of four to the second; the fourth is spelled otherwise.
        let other = [
            song("Straws", 100),
            song("Gleam", 200),
            song("Art", 300),
            song("Hopp", 400),
        ];
        assert!(titled(&files, &other, (Some("2024"), None)));
        assert!(!titled(&files, &other, (Some("2024"), Some("2001"))));
        // Nothing in common, and titles that say nothing.
        let apart = [
            song("Sol", 100),
            song("Mar", 200),
            song("Lua", 300),
            song("Ceu", 400),
        ];
        assert!(!titled(&files, &apart, (None, None)));
        let general = [file("Intro", 100), file("Track 2", 200)];
        assert!(!titled(
            &general,
            &[song("Intro", 100), song("Track 2", 200)],
            (None, None)
        ));
        assert!(titled(
            &[file("Arcade (Original Mix)", 337), file("Me & You", 200)],
            &[song("Arcade", 337), song("Me and You", 200)],
            (None, None)
        ));
    }

    #[test]
    fn a_release_of_several_artists_names_the_one_of_this_name() {
        let credit = |name: &str, record: u128, featured: bool| Credit {
            name: name.into(),
            mbid: Some(Uuid::from_u128(record)),
            record: Some(Uuid::from_u128(record)),
            featured,
        };
        let pair = [credit("anyma", 1, false), credit("lisa", 2, false)];
        assert!(sole(&pair).is_none());
        assert_eq!(
            namesake(&pair, "LiSA").map(|found| found.0),
            Some(Uuid::from_u128(2))
        );
        assert!(namesake(&pair, "other").is_none());
        // Two of that name, or only a guest of it.
        let two = [credit("lisa", 1, false), credit("lisa", 2, false)];
        assert!(namesake(&two, "lisa").is_none());
        assert!(namesake(&[credit("lisa", 1, true)], "lisa").is_none());
    }

    #[test]
    fn the_longest_untried_entry_is_next() {
        let held = |artist| Held {
            library: Uuid::nil(),
            artist,
            name: String::new(),
            bound: String::new(),
            bound_record: Uuid::nil(),
            album: Uuid::nil(),
            title: String::new(),
            shown: String::new(),
            record: Uuid::nil(),
            chosen: false,
        };
        let id = |n| Uuid::from_u128(n);
        let rows = [held(id(1)), held(id(2)), held(id(3)), held(id(4))];
        let at = |seconds| Timestamp::from_timestamp(seconds, 0).unwrap();
        // The first was just tried, the third long ago, the fourth is new.
        let tried = HashMap::from([(id(1), at(200)), (id(2), at(0)), (id(3), at(100))]);
        let mut entries: Vec<&[Held]> = rows.chunks(1).collect();
        in_turn(&mut entries, &tried);
        let order: Vec<Uuid> = entries.iter().map(|entry| entry[0].artist).collect();
        assert_eq!(order, [id(4), id(2), id(3), id(1)]);
    }
}
