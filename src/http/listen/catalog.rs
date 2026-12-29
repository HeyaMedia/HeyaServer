//! Reads the directory of radio-browser.info into `radio_catalog`, and asks stations
//! that somebody looks at whether they also have HTTPS.
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use reqwest::{StatusCode, Url, header};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use super::{directory, net};

/// Stations in one request. An answer of this size stays below the limit.
const PAGE: usize = 800;
/// The directory has about 71,000 stations.
const MOST: usize = 400_000;
/// Between two requests to the directory.
const PAUSE: Duration = Duration::from_secs(1);
/// Hosts that are asked for HTTPS at once, in one round and within a day.
const CHECKS: usize = 3;
const ROUND: i64 = 9;
const A_DAY: i64 = 1000;

/// One station of the directory.
struct Entry {
    id: Uuid,
    name: String,
    search: String,
    url: String,
    homepage: Option<String>,
    image: Option<String>,
    country: Option<String>,
    country_name: Option<String>,
    place: Option<String>,
    languages: Vec<String>,
    genres: Vec<&'static str>,
    codec: Option<String>,
    bitrate: Option<i32>,
    votes: i32,
    clicks: i32,
    working: bool,
}

/// What stations play, with the tags that say so. A tag counts when it holds
/// one of these as a whole word.
const GENRES: [(&str, &[&str]); 36] = [
    ("50s", &["50s", "1950s"]),
    ("60s", &["60s", "1960s"]),
    ("70s", &["70s", "1970s"]),
    ("80s", &["80s", "1980s"]),
    ("90s", &["90s", "1990s"]),
    ("2000s", &["2000s", "00s"]),
    ("Alternative", &["alternative", "indie"]),
    ("Ambient", &["ambient", "new age", "meditation"]),
    ("Blues", &["blues"]),
    ("Chillout", &["chillout", "chill", "lounge", "downtempo"]),
    (
        "Christian",
        &["christian", "gospel", "religious", "catholic"],
    ),
    ("Christmas", &["christmas", "xmas"]),
    ("Classical", &["classical", "opera", "klassik", "clásica"]),
    (
        "Community",
        &["community", "community radio", "local radio"],
    ),
    ("Country", &["country", "bluegrass"]),
    ("Dance", &["dance", "edm", "eurodance"]),
    ("Electronic", &["electronic", "electronica", "electro"]),
    ("Folk", &["folk", "traditional", "folklore"]),
    ("Funk", &["funk", "disco"]),
    ("Hip hop", &["hip hop", "hiphop", "hip-hop", "rap"]),
    ("Hits", &["hits", "top 40", "top40", "charts"]),
    ("House", &["house", "deep house"]),
    ("Jazz", &["jazz", "swing"]),
    ("Kids", &["kids", "children"]),
    (
        "Latin",
        &["latin", "salsa", "bachata", "cumbia", "reggaeton"],
    ),
    ("Metal", &["metal", "heavy metal"]),
    ("News", &["news", "noticias", "nachrichten"]),
    ("Oldies", &["oldies"]),
    ("Pop", &["pop"]),
    ("Public radio", &["public radio", "public service"]),
    ("Reggae", &["reggae", "dancehall", "ska"]),
    ("Rock", &["rock", "punk"]),
    ("Soul", &["soul", "rnb", "r&b", "motown"]),
    ("Sports", &["sports", "sport", "football"]),
    ("Talk", &["talk"]),
    ("Techno", &["techno", "trance", "minimal"]),
];

fn genres(tags: &str) -> Vec<&'static str> {
    let tags: Vec<String> = tags
        .to_lowercase()
        .split(',')
        .map(|tag| format!(" {} ", tag.trim()))
        .collect();
    GENRES
        .iter()
        .filter(|(_, words)| {
            words
                .iter()
                .any(|word| tags.iter().any(|tag| tag.contains(&format!(" {word} "))))
        })
        .map(|(name, _)| *name)
        .collect()
}

/// "american english" is English. Every other name keeps its words.
fn languages(value: &str) -> Vec<String> {
    const LARGE: [&str; 9] = [
        "arabic",
        "chinese",
        "dutch",
        "english",
        "french",
        "german",
        "norwegian",
        "portuguese",
        "spanish",
    ];
    let mut found = Vec::new();
    for language in value.split([',', '/', ';']) {
        let language = language.trim().to_lowercase();
        let language = LARGE
            .into_iter()
            .find(|large| language.ends_with(&format!(" {large}")))
            .map_or(language, str::to_owned);
        let mut letters = language.chars();
        let Some(first) = letters.next().filter(|c| c.is_alphabetic()) else {
            continue;
        };
        let name: String = first.to_uppercase().chain(letters).collect();
        if name.len() <= 40 && !found.contains(&name) && found.len() < 8 {
            found.push(name);
        }
    }
    found
}

/// Words without case, accents and punctuation. `long` writes å, ø, ä, ö and ü
/// with two letters, as people do who lack them.
fn folded(text: &str, long: bool) -> String {
    let mut words = String::with_capacity(text.len());
    for c in text.nfc().flat_map(char::to_lowercase) {
        match c {
            'æ' => words.push_str("ae"),
            'œ' => words.push_str("oe"),
            'ß' => words.push_str("ss"),
            'å' if long => words.push_str("aa"),
            'ä' if long => words.push_str("ae"),
            'ø' | 'ö' if long => words.push_str("oe"),
            'ü' if long => words.push_str("ue"),
            'ø' => words.push('o'),
            'ł' => words.push('l'),
            'đ' => words.push('d'),
            'ı' => words.push('i'),
            '\'' | '’' | '‘' | '`' => {}
            c => {
                for part in std::iter::once(c).nfkd() {
                    if part.is_alphanumeric() {
                        words.push(part);
                    } else if !('\u{300}'..='\u{36f}').contains(&part) {
                        words.push(' ');
                    }
                }
            }
        }
    }
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Both spellings of a text, for the column that a search looks in.
fn both(text: &str) -> String {
    let (short, long) = (folded(text, false), folded(text, true));
    if short == long {
        short
    } else {
        format!("{short} {long}")
    }
}

/// The spellings of each word of a query.
pub fn terms(query: &str) -> Vec<Vec<String>> {
    let words = |long| folded(query, long);
    let (short, long) = (words(false), words(true));
    short
        .split(' ')
        .zip(long.split(' '))
        .filter(|(word, _)| !word.is_empty())
        .take(8)
        .map(|(short, long)| {
            let mut spellings = vec![short.to_owned(), long.to_owned()];
            spellings.dedup();
            spellings
        })
        .collect()
}

fn text(value: &Value, max: usize) -> Option<String> {
    directory::words(value, max)
}

/// Pictures need HTTPS, which most hosts have.
fn picture(value: &Value) -> Option<String> {
    let raw = value.as_str()?.trim();
    let raw = match raw.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => raw.to_owned(),
    };
    net::url(&raw).ok().map(Into::into)
}

fn page_address(value: &Value) -> Option<String> {
    let url = Url::parse(value.as_str()?.trim()).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.as_str().len() <= 2048)
        .then(|| url.into())
}

fn host(address: &str) -> Option<String> {
    let url = Url::parse(address).ok()?;
    let host = url.host_str()?.to_lowercase();
    Some(host.strip_prefix("www.").unwrap_or(&host).to_owned())
}

fn entry(row: &Value, names: &HashMap<Uuid, Vec<String>>) -> Option<Entry> {
    let number = |value: &Value| {
        value
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or_default()
            .max(0)
    };
    let id: Uuid = row["stationuuid"].as_str()?.parse().ok()?;
    let name = text(&row["name"], 240)?;
    let stream = |value: &Value| net::stream(value.as_str()?.trim()).ok().map(String::from);
    let homepage = page_address(&row["homepage"]);
    let place = text(&row["state"], 120);
    let tags = text(&row["tags"], 2000).unwrap_or_default();
    let mut search = both(&name);
    for other in names.get(&id).into_iter().flatten() {
        search = format!("{search} {}", both(other));
    }
    let rest = [
        homepage.as_deref().and_then(host).as_deref(),
        place.as_deref(),
        Some(&tags),
    ]
    .into_iter()
    .flatten()
    .map(both)
    .collect::<Vec<_>>()
    .join(" ");
    Some(Entry {
        // The first line is the names, which count for more than the rest.
        search: format!("{search}\n{rest}"),
        url: stream(&row["url_resolved"]).or_else(|| stream(&row["url"]))?,
        image: picture(&row["favicon"]),
        country: text(&row["countrycode"], 2)
            .map(|code| code.to_uppercase())
            .filter(|code| code.len() == 2 && code.bytes().all(|b| b.is_ascii_uppercase())),
        country_name: directory::country(&row["country"]),
        languages: languages(&text(&row["language"], 400).unwrap_or_default()),
        genres: genres(&tags),
        codec: text(&row["codec"], 24).filter(|codec| codec != "UNKNOWN"),
        bitrate: Some(number(&row["bitrate"])).filter(|rate| (1..=9999).contains(rate)),
        votes: number(&row["votes"]),
        clicks: number(&row["clickcount"]),
        working: row["lastcheckok"].as_i64() == Some(1),
        id,
        name,
        homepage,
        place,
    })
}

/// Lists in one bound value, since an array of arrays must be rectangular.
fn joined<T: AsRef<str>>(values: &[T]) -> String {
    let values: Vec<&str> = values.iter().map(AsRef::as_ref).collect();
    values.join("|")
}

/// Write what is new. A station that did not change is not written again.
async fn save(pool: &PgPool, entries: &[Entry]) -> sqlx::Result<()> {
    macro_rules! column {
        ($value:expr) => {
            entries.iter().map($value).collect::<Vec<_>>()
        };
    }
    sqlx::query(
        "INSERT INTO radio_catalog AS r(id,name,search,listed_url,stream_url,homepage,image_url,
             country,country_name,place,languages,genres,codec,bitrate_kbps,votes,clicks,working)
         SELECT n.id,n.name,n.search,n.url,n.url,n.homepage,n.image,n.country,n.country_name,
             n.place,coalesce(string_to_array(nullif(n.languages,''),'|'),'{}'),
             coalesce(string_to_array(nullif(n.genres,''),'|'),'{}'),
             n.codec,n.bitrate,n.votes,n.clicks,n.working
         FROM unnest($1::uuid[],$2::text[],$3::text[],$4::text[],$5::text[],$6::text[],$7::text[],
             $8::text[],$9::text[],$10::text[],$11::text[],$12::text[],$13::int[],$14::int[],
             $15::int[],$16::bool[])
           AS n(id,name,search,url,homepage,image,country,country_name,place,languages,genres,
             codec,bitrate,votes,clicks,working)
         ON CONFLICT(id) DO UPDATE SET
             name=excluded.name,search=excluded.search,homepage=excluded.homepage,
             image_url=excluded.image_url,country=excluded.country,
             country_name=excluded.country_name,place=excluded.place,
             languages=excluded.languages,genres=excluded.genres,codec=excluded.codec,
             bitrate_kbps=excluded.bitrate_kbps,votes=excluded.votes,clicks=excluded.clicks,
             working=excluded.working,missed=0,listed_url=excluded.listed_url,
             stream_url=CASE WHEN r.listed_url=excluded.listed_url THEN r.stream_url
                 ELSE excluded.stream_url END,
             https_asked_at=CASE WHEN r.listed_url=excluded.listed_url THEN r.https_asked_at END
         WHERE r.missed>0 OR
             (r.name,r.search,r.homepage,r.image_url,r.country,r.country_name,r.place,r.languages,
              r.genres,r.codec,r.bitrate_kbps,r.votes,r.clicks,r.working,r.listed_url)
             IS DISTINCT FROM
             (excluded.name,excluded.search,excluded.homepage,excluded.image_url,excluded.country,
              excluded.country_name,excluded.place,excluded.languages,excluded.genres,
              excluded.codec,excluded.bitrate_kbps,excluded.votes,excluded.clicks,
              excluded.working,excluded.listed_url)",
    )
    .bind(column!(|e| e.id))
    .bind(column!(|e| e.name.as_str()))
    .bind(column!(|e| e.search.as_str()))
    .bind(column!(|e| e.url.as_str()))
    .bind(column!(|e| e.homepage.as_deref()))
    .bind(column!(|e| e.image.as_deref()))
    .bind(column!(|e| e.country.as_deref()))
    .bind(column!(|e| e.country_name.as_deref()))
    .bind(column!(|e| e.place.as_deref()))
    .bind(column!(|e| joined(&e.languages)))
    .bind(column!(|e| joined(&e.genres)))
    .bind(column!(|e| e.codec.as_deref()))
    .bind(column!(|e| e.bitrate))
    .bind(column!(|e| e.votes))
    .bind(column!(|e| e.clicks))
    .bind(column!(|e| e.working))
    .execute(pool)
    .await?;
    Ok(())
}

async fn other_names(pool: &PgPool) -> sqlx::Result<HashMap<Uuid, Vec<String>>> {
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT station_id,name FROM radio_names ORDER BY name")
            .fetch_all(pool)
            .await?;
    let mut names = HashMap::<_, Vec<_>>::new();
    for (id, name) in rows {
        names.entry(id).or_default().push(name);
    }
    Ok(names)
}

/// How a reading of the directory ended.
enum Reading {
    Complete,
    /// The directory does not want more questions now.
    Refused,
    /// No connection, or an answer that says nothing.
    Cut,
}

async fn answer(url: Url) -> std::result::Result<Vec<Value>, Reading> {
    for attempt in 0..3 {
        tokio::time::sleep(PAUSE * (1 + attempt * 10)).await;
        match net::fetch(url.clone()).await {
            Ok((_, bytes)) => return serde_json::from_slice(&bytes).map_err(|_| Reading::Cut),
            Err(net::Error::Refused) => return Err(Reading::Refused),
            Err(_) => {}
        }
    }
    Err(Reading::Cut)
}

async fn read(pool: &PgPool) -> Result<Reading> {
    let names = other_names(pool).await?;
    let start: i32 = sqlx::query_scalar("SELECT position FROM passes WHERE pass_type='radio'")
        .fetch_one(pool)
        .await?;
    let start = usize::try_from(start)?;
    // Names that came in between move the rest on by a few places.
    let mut offset = start.saturating_sub(PAGE);
    let mut seen = HashSet::new();
    loop {
        let (from, size) = (offset.to_string(), PAGE.to_string());
        // The name stays while others are read, unlike votes and clicks.
        let fields = [
            ("order", "name"),
            ("limit", size.as_str()),
            ("offset", from.as_str()),
        ];
        let url = directory::address(directory::RADIO, "stations", &fields)
            .ok()
            .context("address of the radio directory")?;
        let rows = match answer(url).await {
            Ok(rows) => rows,
            Err(end) => return Ok(end),
        };
        let entries: Vec<_> = rows
            .iter()
            .filter_map(|row| entry(row, &names))
            .filter(|entry| seen.insert(entry.id))
            .collect();
        save(pool, &entries).await?;
        sqlx::query("UPDATE passes SET due_at=now()+interval '2 minutes',position=$1 WHERE pass_type='radio'")
            .bind(i32::try_from(offset + PAGE)?)
            .execute(pool)
            .await?;
        if rows.len() < PAGE {
            break;
        }
        offset += PAGE;
        if offset > MOST {
            return Ok(Reading::Cut);
        }
    }
    sqlx::query("UPDATE passes SET position=0 WHERE pass_type='radio'")
        .execute(pool)
        .await?;
    // Only a reading in one piece knows which stations are gone. One that went
    // on behind the end of the directory missed some, and starts anew.
    if start > 0 {
        let end = if seen.is_empty() {
            Reading::Cut
        } else {
            Reading::Complete
        };
        return Ok(end);
    }
    let known: i64 = sqlx::query_scalar("SELECT count(*) FROM radio_catalog WHERE missed=0")
        .fetch_one(pool)
        .await?;
    // A directory that lost a tenth of its stations is not whole.
    if (seen.len() as i64) < known * 9 / 10 {
        return Ok(Reading::Cut);
    }
    forget(pool, seen.into_iter().collect()).await?;
    Ok(Reading::Complete)
}

/// Count a miss for each station that a complete reading did not have. The
/// second in a row removes it, unless an account keeps it.
async fn forget(pool: &PgPool, seen: Vec<Uuid>) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE radio_catalog SET missed=least(missed+1,2)
         WHERE missed<2 AND id NOT IN (SELECT unnest($1::uuid[]))",
    )
    .bind(seen)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM radio_catalog r WHERE missed=2 AND NOT EXISTS (
             SELECT FROM radio_stations s WHERE s.stream_url IN (r.stream_url,r.listed_url))",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE radio_catalog SET working=false WHERE missed=2 AND working")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM radio_icons WHERE homepage NOT IN (
             SELECT homepage FROM radio_catalog WHERE homepage IS NOT NULL)",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[derive(sqlx::FromRow)]
struct Known {
    id: Uuid,
    name: String,
    listed_url: String,
    stream_url: String,
    homepage: Option<String>,
    country: Option<String>,
    votes: i32,
    clicks: i32,
    working: bool,
    same_as: Option<Uuid>,
}

/// The name without a note about the sound, such as "(AAC)" or "128 kbps".
fn plain_name(name: &str) -> String {
    const SOUND: [&str; 10] = [
        "aac", "aacp", "mp3", "hls", "ogg", "opus", "flac", "kbps", "kbit", "hq",
    ];
    let folded = folded(name, false);
    let words: Vec<_> = folded.split(' ').collect();
    let kept: Vec<_> = words
        .iter()
        .enumerate()
        .filter(|(at, word)| {
            let number = word.trim_end_matches("kbps").trim_end_matches('k');
            let rate = !number.is_empty()
                && number.bytes().all(|b| b.is_ascii_digit())
                && (number.len() < word.len()
                    || words
                        .get(at + 1)
                        .is_some_and(|next| matches!(*next, "kbps" | "kbit" | "k")));
            !SOUND.contains(word) && !rate
        })
        .map(|(_, word)| *word)
        .collect();
    if kept.is_empty() {
        folded
    } else {
        kept.join(" ")
    }
}

/// The part of a host that its owner has: `dr.dk` of `live-icy.dr.dk`.
fn owner(address: &str) -> Option<String> {
    let host = host(address)?;
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Some(host);
    }
    let labels: Vec<_> = host.split('.').collect();
    // `co.uk` and such end in two short labels.
    let short = labels.len() > 2
        && labels[labels.len() - 2].len() <= 3
        && labels[labels.len() - 1].len() == 2;
    Some(labels[labels.len().saturating_sub(if short { 3 } else { 2 })..].join("."))
}

/// Entries of one station: the same stream, or the same name in the same
/// country with nothing that speaks against it. Answers which entry stands for
/// each other one.
fn copies(stations: &[Known]) -> HashMap<Uuid, Uuid> {
    fn root(parents: &mut [usize], mut at: usize) -> usize {
        while parents[at] != at {
            parents[at] = parents[parents[at]];
            at = parents[at];
        }
        at
    }
    let mut parents: Vec<usize> = (0..stations.len()).collect();
    let mut streams = HashMap::<String, usize>::new();
    let mut names = HashMap::<(Option<&str>, String), Vec<usize>>::new();
    for (at, station) in stations.iter().enumerate() {
        let address = station
            .listed_url
            .split_once("://")
            .map_or("", |(_, rest)| rest);
        let address = address.trim_end_matches(['/', ';']).to_owned();
        if let Some(&first) = streams.get(&address) {
            let (a, b) = (root(&mut parents, first), root(&mut parents, at));
            parents[b] = a;
        } else {
            streams.insert(address, at);
        }
        names
            .entry((station.country.as_deref(), plain_name(&station.name)))
            .or_default()
            .push(at);
    }
    for same in names.into_values() {
        let sites: Vec<_> = same
            .iter()
            .map(|&at| {
                let station = &stations[at];
                (
                    station.homepage.as_deref().and_then(owner),
                    owner(&station.listed_url),
                )
            })
            .collect();
        // Two stations called "Radio One" have other home pages.
        let known: HashSet<_> = sites.iter().filter_map(|(site, _)| site.as_ref()).collect();
        for (i, &first) in same.iter().enumerate() {
            for (j, &second) in same.iter().enumerate().skip(i + 1) {
                let ((site_a, stream_a), (site_b, stream_b)) = (&sites[i], &sites[j]);
                let one = match (site_a, site_b) {
                    (Some(a), Some(b)) => a == b,
                    _ => known.len() <= 1,
                };
                if one || (stream_a.is_some() && stream_a == stream_b) {
                    let (a, b) = (root(&mut parents, first), root(&mut parents, second));
                    parents[b] = a;
                }
            }
        }
    }
    let rank = |at: usize| {
        let station = &stations[at];
        (
            station.working,
            station.stream_url.starts_with("https:"),
            station.clicks,
            station.votes,
            std::cmp::Reverse(station.id),
        )
    };
    let mut best = HashMap::<usize, usize>::new();
    for at in 0..stations.len() {
        let group = root(&mut parents, at);
        let current = best.entry(group).or_insert(at);
        if rank(at) > rank(*current) {
            *current = at;
        }
    }
    (0..stations.len())
        .filter_map(|at| {
            let best = best[&root(&mut parents, at)];
            (best != at).then(|| (stations[at].id, stations[best].id))
        })
        .collect()
}

/// Show each station once. Answers how many are shown.
async fn merge(pool: &PgPool) -> Result<i64> {
    let stations: Vec<Known> = sqlx::query_as(
        "SELECT id,name,listed_url,stream_url,homepage,country,votes,clicks,working,same_as
         FROM radio_catalog ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    let changes: Vec<(Uuid, Option<Uuid>)> = tokio::task::spawn_blocking(move || {
        let copies = copies(&stations);
        stations
            .into_iter()
            .map(|station| {
                (
                    station.id,
                    station.same_as,
                    copies.get(&station.id).copied(),
                )
            })
            .filter(|(_, old, new)| old != new)
            .map(|(id, _, new)| (id, new))
            .collect()
    })
    .await?;
    let (ids, targets): (Vec<_>, Vec<_>) = changes.into_iter().unzip();
    sqlx::query(
        "UPDATE radio_catalog r SET same_as=n.same_as
         FROM unnest($1::uuid[],$2::uuid[]) AS n(id,same_as) WHERE r.id=n.id",
    )
    .bind(ids)
    .bind(targets)
    .execute(pool)
    .await?;
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM radio_catalog WHERE working AND same_as IS NULL")
            .fetch_one(pool)
            .await?,
    )
}

/// Whether the address answers with sound or a playlist.
async fn plays(url: Url) -> bool {
    let asked = tokio::time::timeout(Duration::from_secs(6), net::open(url, &[])).await;
    let Ok(Ok((_, response))) = asked else {
        return false;
    };
    let kind = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    response.status() == StatusCode::OK
        && (kind.starts_with("audio/") || kind.contains("mpegurl") || kind.contains("ogg"))
}

/// The same address over HTTPS, when Heya accepts that one.
fn secure(listed: &str) -> Option<Url> {
    let rest = listed.strip_prefix("http://")?;
    net::url(&format!("https://{rest}")).ok()
}

/// Note that somebody looks at these stations. Those without HTTPS are asked
/// for it soon, and again after a month.
pub async fn want_https(pool: &PgPool, stations: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE radio_catalog SET https_wanted=true
         WHERE id=ANY($1) AND listed_url LIKE 'http:%' AND NOT https_wanted
           AND (https_asked_at IS NULL OR https_asked_at<now()-interval '30 days')",
    )
    .bind(stations)
    .execute(pool)
    .await?;
    Ok(())
}

/// Ask a few of the stations that somebody looked at for HTTPS. Answers
/// whether more may wait.
async fn check(pool: &PgPool) -> Result<bool> {
    let due: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id,listed_url FROM radio_catalog WHERE https_wanted
         ORDER BY clicks DESC,id LIMIT greatest(0,least($1,$2-(
             SELECT count(*) FROM radio_catalog WHERE https_asked_at>now()-interval '1 day')))",
    )
    .bind(ROUND)
    .bind(A_DAY)
    .fetch_all(pool)
    .await?;
    let more = due.len() as i64 == ROUND;
    let checked: Vec<(Uuid, Option<String>)> = stream::iter(due)
        .map(|(id, listed)| async move {
            let found = match secure(&listed) {
                Some(url) if plays(url.clone()).await => Some(url.into()),
                _ => None,
            };
            (id, found)
        })
        .buffer_unordered(CHECKS)
        .collect()
        .await;
    let (ids, found): (Vec<_>, Vec<_>) = checked.into_iter().unzip();
    sqlx::query(
        "UPDATE radio_catalog r SET stream_url=coalesce(n.url,r.listed_url),
             https_wanted=false,https_asked_at=now()
         FROM unnest($1::uuid[],$2::text[]) AS n(id,url) WHERE r.id=n.id",
    )
    .bind(ids)
    .bind(found)
    .execute(pool)
    .await?;
    Ok(more)
}

/// Keep the stations up to date until the server stops.
pub(crate) async fn follow(pool: PgPool, stop: CancellationToken) -> Result<()> {
    // A server that runs for a moment only asks nobody.
    let mut wait = Duration::from_secs(60);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = tokio::time::sleep(wait) => {}
        }
        let work = async {
            // One of several servers reads, and each page renews its claim. A
            // reading that a restart ends starts anew soon after.
            let due: Option<bool> = sqlx::query_scalar(
                "UPDATE passes SET due_at=now()+interval '2 minutes'
             WHERE pass_type='radio' AND due_at<=now() RETURNING single",
            )
            .fetch_optional(&pool)
            .await?;
            if due.is_some() {
                let end = read(&pool).await?;
                let shown = merge(&pool).await?;
                sqlx::query(
                    "UPDATE passes SET
                         due_at=now()+CASE WHEN $2 THEN interval '1 hour' ELSE interval '1 day' END,
                         read_at=CASE WHEN $1 THEN now() ELSE read_at END WHERE pass_type='radio'",
                )
                .bind(matches!(end, Reading::Complete))
                .bind(matches!(end, Reading::Cut))
                .execute(&pool)
                .await?;
                let state = match end {
                    Reading::Complete => "complete",
                    Reading::Refused => "refused",
                    Reading::Cut => "cut off",
                };
                tracing::info!(state, shown, "read the radio directory");
            }
            check(&pool).await
        };
        let more = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            result = work => result,
        };
        wait = match more {
            Ok(true) => Duration::from_secs(3),
            Ok(false) => Duration::from_secs(15),
            Err(error) => {
                tracing::warn!(%error, "could not read the radio stations");
                Duration::from_secs(60)
            }
        };
    }
}

/// The names that people gave a station. None when there is no such station.
pub async fn names(db: &mut PgConnection, station: Uuid) -> sqlx::Result<Option<Vec<String>>> {
    sqlx::query_scalar(
        "SELECT ARRAY(SELECT name FROM radio_names WHERE station_id=r.id ORDER BY name)
         FROM radio_catalog r WHERE id=$1",
    )
    .bind(station)
    .fetch_optional(db)
    .await
}

/// Give a station another name that a search finds, or take one away. Answers
/// whether the station exists.
pub async fn set_name(
    pool: &PgPool,
    station: Uuid,
    name: &str,
    wanted: bool,
) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let own: Option<String> =
        sqlx::query_scalar("SELECT name FROM radio_catalog WHERE id=$1 FOR UPDATE")
            .bind(station)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(own) = own else {
        return Ok(false);
    };
    let change = if wanted {
        "INSERT INTO radio_names(station_id,name) VALUES ($1,$2) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM radio_names WHERE station_id=$1 AND name=$2"
    };
    sqlx::query(change)
        .bind(station)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    // The first line of the text, as a reading of the directory writes it.
    let others = names(&mut tx, station).await?.unwrap_or_default();
    let line: Vec<_> = std::iter::once(&own)
        .chain(&others)
        .map(|n| both(n))
        .collect();
    sqlx::query(
        "UPDATE radio_catalog SET search=$2||substr(search,strpos(search,E'\n')) WHERE id=$1",
    )
    .bind(station)
    .bind(line.join(" "))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn known(number: u128, name: &str, url: &str, homepage: &str) -> Known {
        Known {
            id: Uuid::from_u128(number),
            name: name.into(),
            listed_url: url.into(),
            stream_url: url.into(),
            homepage: (!homepage.is_empty()).then(|| homepage.into()),
            country: Some("DK".into()),
            votes: 0,
            clicks: number as i32,
            working: true,
            same_as: None,
        }
    }

    #[test]
    fn finds_a_station_in_both_spellings() {
        let key: Uuid = "961b92e3-0601-11e8-ae97-52543be04c81".parse().unwrap();
        let names = HashMap::from([(key, vec!["Aalborg Nærradio".to_owned()])]);
        let row = json!({"stationuuid": key, "name": "ANR", "url": "http://stream.anr.dk/anr",
            "url_resolved": "http://stream.anr.dk/anr", "homepage": "http://anr.dk/",
            "favicon": "http://anr.dk/img/favicon.png", "country": "Denmark", "countrycode": "DK",
            "state": "Nordjylland", "tags": "", "language": "danish", "bitrate": 256,
            "codec": "AAC+", "votes": 3, "clickcount": 15, "lastcheckok": 1});
        let station = entry(&row, &names).unwrap();
        assert_eq!(station.url, "http://stream.anr.dk/anr");
        assert_eq!(
            station.image.as_deref(),
            Some("https://anr.dk/img/favicon.png")
        );
        assert_eq!(station.languages, ["Danish"]);
        for query in [
            "anr",
            "Aalborg",
            "Ålborg",
            "Nærradio",
            "naerradio",
            "anr.dk",
        ] {
            let found = terms(query)
                .iter()
                .all(|word| word.iter().any(|word| station.search.contains(word)));
            assert!(found, "{query}");
        }
    }

    #[test]
    fn a_strange_row_is_cut_to_fit() {
        let long = "x\u{0}é".repeat(10_000);
        let row = json!({"stationuuid": "961b92e3-0601-11e8-ae97-52543be04c81", "name": long,
            "url": "https://radio.example.com/live", "url_resolved": "https://radio.example.com/\u{0}",
            "homepage": long, "favicon": long, "country": long, "countrycode": "dk", "state": long,
            "tags": long, "language": long, "codec": long, "bitrate": 9_999_999_999_i64,
            "votes": -4, "clickcount": 9_999_999_999_i64, "lastcheckok": 1});
        let station = entry(&row, &HashMap::new()).unwrap();
        assert_eq!(station.url, "https://radio.example.com/live");
        assert_eq!(station.country.as_deref(), Some("DK"));
        assert_eq!(
            (station.bitrate, station.votes, station.clicks),
            (None, 0, 0)
        );
        assert!(station.name.len() <= 240 && station.search.len() < 20_000);
        assert!(!station.name.contains('\0') && !station.search.contains('\0'));
        assert!(station.homepage.is_none() && station.image.is_none());
        let without = json!({"stationuuid": "961b92e3-0601-11e8-ae97-52543be04c81",
            "name": "A", "url": "https://radio.example.com/live", "countrycode": ""});
        assert_eq!(entry(&without, &HashMap::new()).unwrap().country, None);
        assert!(entry(&json!({"name": "No ID"}), &HashMap::new()).is_none());
    }

    #[test]
    fn tags_and_languages_become_few_names() {
        assert_eq!(
            genres("1980s,classic rock,hits radio"),
            ["80s", "Hits", "Rock"]
        );
        assert!(genres("rockabilly,norteamérica").is_empty());
        assert_eq!(
            languages("american english,english,danish,#x"),
            ["English", "Danish"]
        );
    }

    #[test]
    fn one_station_is_shown_once() {
        let stations = [
            known(
                1,
                "DR P2",
                "http://live-icy.dr.dk/A/A04H.mp3",
                "https://dr.dk/p2",
            ),
            known(
                2,
                "DR P2 (AAC)",
                "https://other.example.com/p2",
                "http://www.dr.dk/",
            ),
            known(3, "Radio One", "https://a.example.com/1", "https://one.dk"),
            known(4, "Radio One", "https://b.example.net/1", "https://two.dk"),
            known(5, "Same stream", "https://a.example.com/1/", ""),
        ];
        let copies = copies(&stations);
        assert_eq!(copies.get(&Uuid::from_u128(1)), Some(&Uuid::from_u128(2)));
        assert_eq!(copies.get(&Uuid::from_u128(3)), Some(&Uuid::from_u128(5)));
        assert_eq!(copies.len(), 2);
        assert_eq!(plain_name("Jazz 128 kbps MP3"), "jazz");
        assert_eq!(plain_name("Radio 100"), "radio 100");
    }
}
