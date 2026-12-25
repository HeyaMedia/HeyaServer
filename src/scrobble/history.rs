//! Import of the account's past listens from ListenBrainz and Last.fm. An
//! imported play names the service in `source`, has no playback ticket, and
//! counts as already sent. Running the import again adds only what is new.
use super::*;
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

mod pages;
pub(super) use pages::Entry;
use pages::{Pages, Song as Told, Taken};

/// How an imported play names its source in `play_events`.
pub(super) const LISTENBRAINZ: &str = "ListenBrainz";
pub(super) const LASTFM: &str = "Last.fm";
const PAGE: usize = 500;
const MAX_PAGE: usize = 8 << 20;
/// A listen without a length is taken to be this long.
const USUAL_MS: i64 = 240_000;
/// How far the lengths of a listen and a song with the same name may differ.
const SAME_LENGTH_MS: i64 = 5_000;

#[derive(Clone, Copy, Default, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    #[default]
    Running,
    Done,
    Failed,
}

/// Counts of the last import since the server started.
#[derive(Clone, Default, Serialize, JsonSchema)]
#[schemars(rename = "ListenBrainzImport")]
pub(crate) struct Import {
    state: State,
    /// Listens that ListenBrainz reports for the user. Null until it answers.
    total: Option<u64>,
    /// Each is counted once below. While the import runs, the oldest of them
    /// wait for the next page.
    read: u64,
    /// Plays added to this server.
    added: u64,
    /// Listens of songs here whose play this server already had.
    already_here: u64,
    /// Listens of songs that are not in the account's libraries.
    unmatched: u64,
    /// Reports of a listen that another report told of already.
    repeated: u64,
    /// Listens without an artist, a title or a time that can be read.
    unreadable: u64,
    /// `token_refused`, `not_connected` or `service_unavailable`.
    error: Option<&'static str>,
}

/// One import per account and source.
type Key = (Uuid, &'static str);

static IMPORTS: LazyLock<Mutex<HashMap<Key, Import>>> = LazyLock::new(Default::default);

fn update(key: Key, change: impl FnOnce(&mut Import)) {
    change(
        IMPORTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key)
            .or_default(),
    );
}

fn read_progress(key: Key) -> Option<Import> {
    IMPORTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
}

pub(crate) fn progress(account: Uuid) -> Option<Import> {
    read_progress((account, LISTENBRAINZ))
}

pub(crate) fn lastfm_progress(account: Uuid) -> Option<Import> {
    read_progress((account, LASTFM))
}

/// Start an import, or report the one that runs. `None` without a connection.
pub(crate) async fn start(pool: &PgPool, account: Uuid) -> Result<Option<Import>> {
    let Some((token, user)) = connection(pool, account).await? else {
        return Ok(None);
    };
    let pool = pool.clone();
    Ok(Some(spawn((account, LISTENBRAINZ), async move {
        run(&pool, account, &token, &user).await
    })))
}

/// Start the Last.fm import, or report the one that runs.
pub(crate) async fn start_lastfm(pool: &PgPool, account: Uuid) -> Result<Option<Import>> {
    let Some(user) = lastfm::user(pool, account).await? else {
        return Ok(None);
    };
    let pool = pool.clone();
    Ok(Some(spawn((account, LASTFM), async move {
        run_lastfm(&pool, account, &user).await
    })))
}

fn spawn(key: Key, work: impl Future<Output = Result<()>> + Send + 'static) -> Import {
    {
        let mut imports = IMPORTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(import) = imports.get(&key)
            && matches!(import.state, State::Running)
        {
            return import.clone();
        }
        imports.insert(key, Import::default());
    }
    tokio::spawn(async move {
        // A task of its own, so that a panic still ends the import.
        let run = tokio::spawn(work);
        let error = match run.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => {
                tracing::warn!(%error, source = key.1, "history import stopped");
                Some(match error.downcast_ref::<Stop>() {
                    Some(stop) => stop.0,
                    None => "service_unavailable",
                })
            }
            Err(_) => Some("service_unavailable"),
        };
        update(key, |import| {
            import.state = if error.is_some() {
                State::Failed
            } else {
                State::Done
            };
            import.error = error;
        });
    });
    read_progress(key).unwrap_or_default()
}

async fn run_lastfm(pool: &PgPool, account: Uuid, user: &str) -> Result<()> {
    let catalog = Catalog::read(pool, account).await?;
    let mut pages = Pages::new();
    loop {
        if lastfm::user(pool, account).await?.is_none() {
            return Err(Stop("not_connected").into());
        }
        let page = lastfm::recent(pool, user, pages.before).await?;
        update((account, LASTFM), |import| {
            if import.total.is_none() {
                import.total = page.total;
            }
        });
        let (taken, more) = pages.take(page.listens, |listen| catalog.told(listen));
        store(pool, (account, LASTFM), &catalog, taken).await?;
        if !more {
            return Ok(());
        }
    }
}

/// Why an import ended early, as the client reads it.
#[derive(Debug)]
pub(super) struct Stop(pub(super) &'static str);

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Stop {}

pub(super) async fn connection(pool: &PgPool, account: Uuid) -> Result<Option<(Token, String)>> {
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT key,value FROM config WHERE account_id=$1 AND key=ANY($2)")
            .bind(account)
            .bind([TOKEN, USER])
            .fetch_all(pool)
            .await?;
    let value = |name| {
        stored
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let (Some(sealed), Some(user)) = (value(TOKEN), value(USER)) else {
        return Ok(None);
    };
    let plain = smb::open(&scope(account), sealed, "ListenBrainz token")?;
    let token = Token(Zeroizing::new(String::from_utf8(plain.to_vec())?));
    Ok(Some((token, user.to_owned())))
}

/// One read of the service, repeated while it asks for a pause.
async fn get(token: &Token, path: &str) -> Result<Value> {
    for _ in 0..5 {
        let mut response = request(reqwest::Method::GET, path, token)
            .map_err(|_| Stop("service_unavailable"))?
            .send()
            .await?;
        let pause = reset_in(&response);
        match response.status().as_u16() {
            200 => {}
            401 => return Err(Stop("token_refused").into()),
            429 => {
                tokio::time::sleep(pause.unwrap_or(Duration::from_secs(10))).await;
                continue;
            }
            _ => return Err(Stop("service_unavailable").into()),
        }
        let used_up = response
            .headers()
            .get("x-ratelimit-remaining")
            .is_some_and(|left| left.as_bytes() == b"0");
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > MAX_PAGE {
                return Err(Stop("service_unavailable").into());
            }
            body.extend_from_slice(&chunk);
        }
        if used_up && let Some(pause) = pause {
            tokio::time::sleep(pause).await;
        }
        return Ok(serde_json::from_slice(&body)?);
    }
    Err(Stop("service_unavailable").into())
}

/// A name as it is compared: letters and digits only, without a guest credit.
pub(crate) fn plain(name: &str) -> String {
    let lower = name.to_lowercase();
    let end = [
        " feat. ",
        " feat ",
        " ft. ",
        " featuring ",
        " (feat",
        " [feat",
    ]
    .iter()
    .filter_map(|mark| lower.find(mark))
    .min()
    .unwrap_or(lower.len());
    let kept: String = lower[..end]
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    if kept.is_empty() {
        lower.trim().to_owned()
    } else {
        kept
    }
}

/// A name as it is kept and compared for a listen without a song. The index
/// takes it however long the name is.
pub(crate) fn key_of(name: &str) -> String {
    plain(name)
        .chars()
        .filter(|&c| c != '\0')
        .take(200)
        .collect()
}

/// A name as it is kept for reading, or none when the service sent nothing.
fn kept_name(name: &str) -> Option<String> {
    // Postgres takes no NUL character, and would refuse the whole page.
    let name = name.replace('\0', "");
    let name = name.trim();
    let mut end = name.len().min(2000);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    (end > 0).then(|| name[..end].to_owned())
}

/// The listens of one page that no song here has, column by column.
#[derive(Default)]
struct Outside {
    artist: Vec<String>,
    album: Vec<Option<String>>,
    title: Vec<String>,
    artist_key: Vec<String>,
    title_key: Vec<String>,
    at: Vec<DateTime<Utc>>,
    played_ms: Vec<i64>,
    recording: Vec<Option<Uuid>>,
    /// The songs here that have a listen's names, whatever their length: the
    /// number of the listen, from 1, and the song.
    named: (Vec<i64>, Vec<Uuid>),
}

impl Outside {
    fn add(&mut self, listen: Heard, named: &[(Uuid, Option<i64>)]) {
        let (Some(artist), Some(title)) = (kept_name(&listen.artist), kept_name(&listen.title))
        else {
            return;
        };
        self.artist_key.push(key_of(&artist));
        self.title_key.push(key_of(&title));
        self.artist.push(artist);
        self.title.push(title);
        self.album.push(listen.album.as_deref().and_then(kept_name));
        self.at.push(listen.at);
        let length = listen.duration_ms;
        self.played_ms.push(
            length
                .filter(|ms| (1..86_400_000).contains(ms))
                .unwrap_or(0),
        );
        self.recording.push(listen.recording);
        for &(song, _) in named.iter().take(20) {
            self.named.0.push(self.at.len() as i64);
            self.named.1.push(song);
        }
    }

    /// Keep them. A listen that another service already told of is left out, as
    /// is one that is kept from an earlier run, and one that a play of a song
    /// with these names already stands for. Says how many a play stands for.
    async fn store(self, pool: &PgPool, account: Uuid, source: &str) -> sqlx::Result<u64> {
        if self.at.is_empty() {
            return Ok(0);
        }
        let played: i64 = sqlx::query_scalar(
            "WITH told AS (
             SELECT i.*,EXISTS (SELECT FROM unnest($12::bigint[],$13::uuid[]) AS c(n,song)
                JOIN play_events p ON p.account_id=$1 AND p.entity_id=c.song
                WHERE c.n=i.n AND (p.playback_id IS NOT NULL OR p.source<>$2)
                  AND p.started_at BETWEEN
                      i.at-(coalesce(nullif(i.played,0),$11)+60000)*interval '1 millisecond'
                      AND i.at+(coalesce(nullif(i.played,0),$11)+60000)*interval '1 millisecond')
                AS known
             FROM unnest($3::text[],$4::text[],$5::text[],$6::text[],$7::text[],
                    $8::timestamptz[],$9::bigint[],$10::uuid[]) WITH ORDINALITY
                AS i(artist,album,title,artist_key,title_key,at,played,recording,n)
             ), kept AS (
             INSERT INTO outside_listens(account_id,source,artist,album,title,artist_key,
                title_key,started_at,played_ms,recording)
             SELECT $1,$2,i.artist,i.album,i.title,i.artist_key,i.title_key,i.at,i.played,
                    i.recording
             FROM told i
             WHERE NOT i.known AND NOT EXISTS (SELECT FROM outside_listens o
                WHERE o.account_id=$1 AND o.source<>$2
                  AND o.artist_key=i.artist_key AND o.title_key=i.title_key
                  AND o.started_at BETWEEN
                      i.at-(coalesce(nullif(i.played,0),$11)+60000)*interval '1 millisecond'
                      AND i.at+(coalesce(nullif(i.played,0),$11)+60000)*interval '1 millisecond')
             ON CONFLICT(account_id,started_at,artist_key,title_key) DO NOTHING
             ) SELECT count(*) FROM told WHERE known",
        )
        .bind(account)
        .bind(source)
        .bind(self.artist)
        .bind(self.album)
        .bind(self.title)
        .bind(self.artist_key)
        .bind(self.title_key)
        .bind(self.at)
        .bind(self.played_ms)
        .bind(self.recording)
        .bind(USUAL_MS)
        .bind(self.named.0)
        .bind(self.named.1)
        .fetch_one(pool)
        .await?;
        Ok(played as u64)
    }
}

#[derive(sqlx::FromRow)]
struct Song {
    id: Uuid,
    title: String,
    artists: Vec<String>,
    recording: Option<String>,
    duration_ms: Option<i64>,
}

/// The songs under each plain artist and title, with their lengths.
type Names = HashMap<(String, String), Vec<(Uuid, Option<i64>)>>;

/// The songs of the account's libraries, ready to look up.
#[derive(Default)]
pub(crate) struct Catalog {
    recordings: HashMap<Uuid, Vec<(Uuid, Option<i64>)>>,
    names: Names,
}

impl Catalog {
    pub(crate) async fn read(pool: &PgPool, account: Uuid) -> sqlx::Result<Self> {
        Self::read_between(pool, account, Uuid::nil(), Uuid::max(), Duration::ZERO).await
    }

    /// The songs with an ID in the range. A song that the account's age limit
    /// hides is not one of them: a play of it would show that it is there.
    /// `pause` is a wait between pages, for a read that nobody waits for.
    pub(crate) async fn read_between(
        pool: &PgPool,
        account: Uuid,
        mut after: Uuid,
        upto: Uuid,
        pause: Duration,
    ) -> sqlx::Result<Self> {
        let mut catalog = Self::default();
        loop {
            let songs: Vec<Song> = sqlx::query_as(concat!(
                "SELECT t.id,t.display_title AS title,t.duration_ms,
                    array_remove(ARRAY[ar.display_title]||ARRAY(SELECT a.display_title
                        FROM music_credits c JOIN entities a ON a.id=c.artist_id
                        WHERE c.entity_id=t.id AND c.role='performer'),NULL) AS artists,
                    (SELECT value FROM entities_details WHERE entity_id=t.id AND key='musicbrainz'
                     ORDER BY ordinal LIMIT 1) AS recording
                 FROM entities t
                 JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
                 JOIN libraries l ON l.id=t.library_id AND l.kind='music' AND l.removed_at IS NULL
                 LEFT JOIN entities al ON al.id=t.parent_id
                 LEFT JOIN entities ar ON ar.id=al.parent_id
                 WHERE t.kind='track' AND t.available AND t.id>$2 AND t.id<=$3",
                crate::rights::age_open!("t", "$1"),
                " ORDER BY t.id LIMIT 5000"
            ))
            .bind(account)
            .bind(after)
            .bind(upto)
            .fetch_all(pool)
            .await?;
            let Some(last) = songs.last() else {
                return Ok(catalog);
            };
            after = last.id;
            tokio::time::sleep(pause).await;
            for song in songs {
                let entry = (song.id, song.duration_ms);
                if let Some(id) = song.recording.as_deref().and_then(tag_mbid) {
                    catalog.recordings.entry(id).or_default().push(entry);
                }
                let title = plain(&song.title);
                let mut seen = HashSet::new();
                for artist in &song.artists {
                    let artist = plain(artist);
                    if seen.insert(artist.clone()) {
                        catalog
                            .names
                            .entry((artist, title.clone()))
                            .or_default()
                            .push(entry);
                    }
                }
            }
        }
    }

    /// The songs that have the listen's artist and title, of any length.
    fn named(&self, listen: &Heard) -> &[(Uuid, Option<i64>)] {
        let names = (plain(&listen.artist), plain(&listen.title));
        self.names.get(&names).map_or(&[], Vec::as_slice)
    }

    /// The song of a report and its length, to know it in another report.
    fn told(&self, listen: &Heard) -> (Told, Option<i64>) {
        match self.find(listen).first() {
            Some(&(id, length)) => (Told::Here(id), listen.duration_ms.or(length)),
            None => (Told::outside(listen), listen.duration_ms),
        }
    }

    /// Every copy of the listened song, the closest in length first.
    pub(crate) fn find(&self, listen: &Heard) -> Vec<(Uuid, Option<i64>)> {
        let mut found = listen
            .recording
            .and_then(|id| self.recordings.get(&id))
            .cloned()
            .unwrap_or_default();
        if found.is_empty()
            && let Some(songs) = self
                .names
                .get(&(plain(&listen.artist), plain(&listen.title)))
        {
            found = songs
                .iter()
                .filter(|(_, length)| match (listen.duration_ms, length) {
                    (Some(heard), Some(length)) => (heard - length).abs() <= SAME_LENGTH_MS,
                    _ => true,
                })
                .copied()
                .collect();
        }
        found.sort_by_key(|(id, length)| {
            let apart = match (listen.duration_ms, length) {
                (Some(heard), Some(length)) => (heard - length).abs(),
                _ => i64::MAX,
            };
            (apart, *id)
        });
        found
    }
}

pub(crate) struct Heard {
    pub(crate) at: DateTime<Utc>,
    pub(crate) artist: String,
    pub(crate) album: Option<String>,
    pub(crate) title: String,
    pub(crate) recording: Option<Uuid>,
    pub(crate) duration_ms: Option<i64>,
}

fn heard(listen: &Value) -> Option<Heard> {
    let track = &listen["track_metadata"];
    let info = &track["additional_info"];
    let number = |value: &Value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    };
    Some(Heard {
        at: DateTime::from_timestamp(listen["listened_at"].as_i64()?, 0)?,
        artist: track["artist_name"].as_str()?.to_owned(),
        title: track["track_name"].as_str()?.to_owned(),
        album: track["release_name"].as_str().map(str::to_owned),
        recording: info["recording_mbid"]
            .as_str()
            .or_else(|| track["mbid_mapping"]["recording_mbid"].as_str())
            .and_then(tag_mbid),
        duration_ms: number(&info["duration_ms"])
            .or_else(|| number(&info["duration"]).map(|s| s.saturating_mul(1000)))
            .filter(|ms| (1..86_400_000).contains(ms)),
    })
}

async fn run(pool: &PgPool, account: Uuid, token: &Token, user: &str) -> Result<()> {
    let mut address = reqwest::Url::parse(&BASE)?;
    address
        .path_segments_mut()
        .map_err(|_| Stop("service_unavailable"))?
        .extend(["1", "user", user]);
    let base = address.path()[reqwest::Url::parse(&BASE)?
        .path()
        .trim_end_matches('/')
        .len()..]
        .to_owned();
    let count = get(token, &format!("{base}/listen-count")).await?;
    update((account, LISTENBRAINZ), |import| {
        import.total = count["payload"]["count"].as_u64();
    });
    let catalog = Catalog::read(pool, account).await?;
    let mut pages = Pages::new();
    loop {
        if connection(pool, account).await?.is_none() {
            return Err(Stop("not_connected").into());
        }
        let page = get(
            token,
            &format!("{base}/listens?count={PAGE}&max_ts={}", pages.before),
        )
        .await?;
        let listens = page["payload"]["listens"]
            .as_array()
            .context("no listens in the answer")?;
        let entries = listens
            .iter()
            .map(|listen| Entry {
                at: listen["listened_at"].as_i64(),
                key: listen.to_string(),
                heard: heard(listen),
            })
            .collect();
        let (taken, more) = pages.take(entries, |listen| catalog.told(listen));
        store(pool, (account, LISTENBRAINZ), &catalog, taken).await?;
        if !more {
            return Ok(());
        }
    }
}

/// Add the plays of one page and count what happened to each listen.
async fn store(pool: &PgPool, key: Key, catalog: &Catalog, taken: Taken) -> Result<()> {
    let (account, device) = key;
    let counts = add(pool, account, device, catalog, taken.listens).await?;
    update(key, |import| {
        import.read += taken.read as u64;
        import.repeated += taken.repeated;
        import.unreadable += taken.unreadable;
        import.added += counts.added;
        import.already_here += counts.matched.saturating_sub(counts.added);
        import.unmatched += counts.unmatched;
    });
    Ok(())
}

struct Counts {
    added: u64,
    matched: u64,
    unmatched: u64,
}

/// The device name of an imported play, and its source.
const SERVICES: [(&str, &str); 3] = [
    (LISTENBRAINZ, "listenbrainz"),
    (LASTFM, "lastfm"),
    ("Plex", "plex"),
];

async fn add(
    pool: &PgPool,
    account: Uuid,
    device: &str,
    catalog: &Catalog,
    listens: Vec<Heard>,
) -> sqlx::Result<Counts> {
    let source = SERVICES
        .iter()
        .find(|(name, _)| *name == device)
        .map_or("listenbrainz", |(_, source)| source);
    let (mut number, mut song, mut at, mut length, mut chosen) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut artists, mut titles) = (Vec::new(), Vec::new());
    let mut outside = Outside::default();
    // The plays that this service told of at the same times. A song can have
    // another copy by now, so the title tells too.
    let times: Vec<DateTime<Utc>> = listens.iter().map(|listen| listen.at).collect();
    let mut there: HashMap<DateTime<Utc>, Vec<(Uuid, String)>> = HashMap::new();
    let plays: Vec<(DateTime<Utc>, Uuid, String)> = sqlx::query_as(
        "SELECT p.started_at,p.entity_id,e.display_title FROM play_events p
         JOIN entities e ON e.id=p.entity_id
         WHERE p.account_id=$1 AND p.source=$2 AND p.started_at=ANY($3)",
    )
    .bind(account)
    .bind(source)
    .bind(times)
    .fetch_all(pool)
    .await?;
    for (at, song, title) in plays {
        there.entry(at).or_default().push((song, key_of(&title)));
    }
    let mut had = Vec::new();
    let mut taken = HashSet::new();
    let (mut unmatched, mut matched) = (0u64, 0u64);
    for (index, listen) in listens.into_iter().enumerate() {
        let found = catalog.find(&listen);
        if found.is_empty() {
            unmatched += 1;
            let named = catalog.named(&listen);
            outside.add(listen, named);
            continue;
        }
        matched += 1;
        if !taken.insert((listen.at, found[0].0)) {
            continue;
        }
        let title = key_of(&listen.title);
        let known = there.get(&listen.at).is_some_and(|plays| {
            plays
                .iter()
                .any(|(song, name)| *name == title || found.iter().any(|(copy, _)| copy == song))
        });
        for (copy, (id, duration)) in found.into_iter().take(20).enumerate() {
            number.push(index as i32);
            song.push(id);
            at.push(listen.at);
            length.push(listen.duration_ms.or(duration).unwrap_or(USUAL_MS));
            chosen.push(copy == 0);
            artists.push(key_of(&listen.artist));
            titles.push(title.clone());
            had.push(known);
        }
    }
    // A song here with another length: the play is there, so it is not unmatched.
    let played = outside.store(pool, account, source).await?;
    matched += played;
    unmatched -= played;
    // A play of this server within a song's length of the listen is that listen.
    // A listen that was kept before its song arrived becomes the play, with the
    // ID of the nearest kept row. Another service's row may be some seconds off,
    // the same service's is at the very same time: a song played twice stays two.
    let added: i64 = sqlx::query_scalar(
        "WITH input AS (
            SELECT * FROM unnest($2::int[],$3::uuid[],$4::timestamptz[],$5::bigint[],$6::bool[],
                    $9::text[],$10::text[],$11::bool[])
                AS i(n,song,at,length,chosen,artist_key,title_key,had)
         ), kept AS (
            DELETE FROM outside_listens o USING input i
            WHERE i.chosen AND o.account_id=$1
              AND o.artist_key=i.artist_key AND o.title_key=i.title_key
              AND (o.started_at=i.at OR o.source<>$8 AND o.started_at BETWEEN
                  i.at-(i.length+60000)*interval '1 millisecond'
                  AND i.at+(i.length+60000)*interval '1 millisecond')
            RETURNING o.id,o.started_at,i.artist_key,i.title_key
         ), passed AS (
            -- Each kept row to one listen, then each listen to one row.
            SELECT DISTINCT ON (n) n,id FROM (
                SELECT DISTINCT ON (k.id) i.n,k.id,abs(extract(epoch FROM i.at-k.started_at)) AS apart
                FROM kept k JOIN input i ON i.chosen
                    AND i.artist_key=k.artist_key AND i.title_key=k.title_key
                ORDER BY k.id,apart,i.n
            ) nearest ORDER BY n,apart,id
         ), fresh AS (
            SELECT i.* FROM input i WHERE i.chosen AND NOT i.had
              AND NOT EXISTS (SELECT FROM input c JOIN play_events p
                    ON p.entity_id=c.song AND p.account_id=$1
                    AND p.started_at BETWEEN c.at-(c.length+60000)*interval '1 millisecond'
                        AND c.at+(c.length+60000)*interval '1 millisecond'
                  WHERE c.n=i.n AND (p.playback_id IS NOT NULL OR p.source<>$8))
         ), inserted AS (
            INSERT INTO play_events(id,account_id,entity_id,started_at,last_at,played_ms,
                last_position_ms,completed,device_name,source,scrobbled_at,lastfm_sent_at)
            SELECT coalesce((SELECT id FROM passed WHERE passed.n=fresh.n),uuidv7()),
                $1,song,at,at+length*interval '1 millisecond',length,length,true,$7,$8,
                clock_timestamp(),clock_timestamp() FROM fresh
            RETURNING entity_id,started_at
         ), counted AS (
            INSERT INTO entity_progress AS p(account_id,entity_id,position_unit,play_count,
                last_played_at,finished)
            SELECT $1,entity_id,'ms',count(*),max(started_at),true FROM inserted GROUP BY entity_id
            ON CONFLICT(account_id,entity_id) DO UPDATE SET
                play_count=p.play_count+excluded.play_count,
                last_played_at=greatest(p.last_played_at,excluded.last_played_at)
         ) SELECT count(*) FROM inserted",
    )
    .bind(account)
    .bind(number)
    .bind(song)
    .bind(at)
    .bind(length)
    .bind(chosen)
    .bind(device)
    .bind(source)
    .bind(artists)
    .bind(titles)
    .bind(had)
    .fetch_one(pool)
    .await?;
    Ok(Counts {
        added: added as u64,
        matched,
        unmatched,
    })
}

/// A song has its names within this time after it is added.
static SETTLE: LazyLock<i64> = LazyLock::new(|| {
    std::env::var("HEYA_ARRIVAL_SETTLE_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3600)
});

/// Make plays of the kept listens whose songs arrived. It compares the songs
/// added since the last time with them, and all songs only when more of them are
/// open to the account than before.
pub(crate) async fn arrivals(pool: &PgPool) -> Result<()> {
    // An ID of a song begins with the time it was made.
    let settled = Utc::now() - chrono::Duration::seconds(*SETTLE);
    let settled = Uuid::from_u128((settled.timestamp_millis() as u128) << 80 | (u128::MAX >> 48));
    let accounts: Vec<(Uuid, String, Option<Uuid>, Option<String>)> = sqlx::query_as(
        "SELECT q.id,q.open,s.song,s.open FROM (
            SELECT a.id,md5(concat_ws('|',(SELECT string_agg(l.id::text,',' ORDER BY l.id)
                    FROM library_access g JOIN libraries l ON l.id=g.library_id
                        AND l.removed_at IS NULL
                    WHERE g.account_id=a.id),a.max_age,a.show_unrated)) AS open
            FROM accounts a
            WHERE EXISTS (SELECT FROM outside_listens o WHERE o.account_id=a.id)
         ) q LEFT JOIN outside_seen s ON s.account_id=q.id",
    )
    .fetch_all(pool)
    .await?;
    for (account, open, song, was) in accounts {
        // The first time there is nothing to do: an import has just compared
        // every song, and what is added from now on comes later.
        if let (Some(song), Some(was)) = (song, was) {
            let after = if was == open { song } else { Uuid::nil() };
            let pause = Duration::from_millis(100);
            let catalog = Catalog::read_between(pool, account, after, settled, pause).await?;
            arrived(pool, account, &catalog).await?;
        }
        sqlx::query(
            "INSERT INTO outside_seen(account_id,song,open) VALUES($1,$2,$3)
             ON CONFLICT(account_id) DO UPDATE SET song=excluded.song,open=excluded.open",
        )
        .bind(account)
        .bind(settled)
        .bind(open)
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Kept {
    source: String,
    artist: String,
    album: Option<String>,
    title: String,
    started_at: DateTime<Utc>,
    played_ms: i64,
    recording: Option<Uuid>,
}

/// Add the kept listens that are among these songs, as their service's plays.
async fn arrived(pool: &PgPool, account: Uuid, catalog: &Catalog) -> sqlx::Result<()> {
    if catalog.names.is_empty() && catalog.recordings.is_empty() {
        return Ok(());
    }
    let titles: HashSet<String> = catalog
        .names
        .keys()
        .map(|(_, title)| title.chars().take(200).collect())
        .collect();
    let kept: Vec<Kept> = sqlx::query_as(
        "SELECT source,artist,album,title,started_at,played_ms,recording FROM (
            SELECT * FROM outside_listens WHERE account_id=$1 AND title_key=ANY($2)
            UNION
            SELECT * FROM outside_listens WHERE account_id=$1 AND recording=ANY($3)
         ) o ORDER BY started_at,id",
    )
    .bind(account)
    .bind(titles.into_iter().collect::<Vec<_>>())
    .bind(catalog.recordings.keys().copied().collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    for (device, source) in SERVICES {
        let listens: Vec<Heard> = kept
            .iter()
            .filter(|kept| kept.source == source)
            .map(|kept| Heard {
                at: kept.started_at,
                artist: kept.artist.clone(),
                album: kept.album.clone(),
                title: kept.title.clone(),
                recording: kept.recording,
                duration_ms: (kept.played_ms > 0).then_some(kept.played_ms),
            })
            .filter(|listen| !catalog.find(listen).is_empty())
            .collect();
        let mut listens = listens.into_iter();
        loop {
            let page: Vec<Heard> = listens.by_ref().take(500).collect();
            if page.is_empty() {
                break;
            }
            add(pool, account, device, catalog, page).await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    Ok(())
}
