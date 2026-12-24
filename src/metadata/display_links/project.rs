use super::urls;
use heya_metadata_client::{
    Uuid,
    api::{Detail, Link, Record},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

const SCREEN: &[(&str, u8)] = &[
    ("cast", 2),
    ("guest_stars", 1),
    ("crew", 2),
    ("creator", 1),
    ("studio", 1),
    ("collection", 1),
    ("video", 1),
    ("recommendation", 1),
    ("similar", 1),
    ("url", 1),
];
const ARTIST: &[(&str, u8)] = &[
    ("similar", 1),
    ("artist", 1),
    ("top_track", 1),
    ("release_group", 2),
    ("store_release", 1),
    ("url", 1),
];

pub(super) fn relations(detail: &Detail) -> &'static [(&'static str, u8)] {
    match detail {
        Detail::Movie(_)
        | Detail::Tv(_)
        | Detail::Anime(_)
        | Detail::Episode(_)
        | Detail::AnimeEpisode(_) => SCREEN,
        Detail::Artist(_) => ARTIST,
        Detail::Release(_) | Detail::ReleaseGroup(_) => &[("url", 1)],
        _ => &[],
    }
}

#[derive(Serialize)]
struct Credit<'a> {
    person: String,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    photo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    character: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job: Option<&'a str>,
}

#[derive(Serialize)]
struct Clip<'a> {
    id: &'a str,
    title: &'a str,
    kind: &'static str,
    thumb: String,
}

#[derive(Serialize)]
struct Suggestion<'a> {
    id: String,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    year: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    poster: Option<String>,
    /// The other IDs of the title, for the age limit. Clients never see them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    refs: Vec<String>,
}

/// Every ID of a linked film or show, as `source:kind:number`.
fn references(link: &Link) -> Vec<String> {
    let Some(target) = &link.target else {
        return Vec::new();
    };
    std::iter::once((&target.scheme, &target.value))
        .chain(&link.external_ids)
        .filter(|(scheme, value)| {
            matches!(
                scheme.as_str(),
                "tmdb" | "imdb" | "tvdb" | "tvmaze" | "anidb" | "anilist" | "mal"
            ) && value.len() <= 32
                && value.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .map(|(scheme, value)| format!("{scheme}:{}:{value}", target.kind))
        .collect()
}

#[derive(Serialize)]
struct ArtistRef<'a> {
    id: String,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    photo: Option<String>,
}

#[derive(Serialize)]
struct Release<'a> {
    id: String,
    title: &'a str,
    date: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cover: Option<String>,
}

#[derive(Serialize)]
struct ReleaseType<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    total: usize,
    items: Vec<Release<'a>>,
}

fn text(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= 240 && !value.contains(char::is_control)).then_some(value)
}

fn identity(link: &Link, kinds: &[&str]) -> Option<String> {
    let target = link.target.as_ref();
    if target.is_some_and(|t| !kinds.contains(&t.kind.as_str())) {
        return None;
    }
    if let Some(id) = link.entity_id.filter(|id| !id.is_nil()) {
        return Some(id.to_string());
    }
    let target = target?;
    let value = match target.scheme.as_str() {
        "musicbrainz" => Uuid::parse_str(&target.value).ok()?.to_string(),
        "lastfm_url" if target.kind == "artist" => urls::lastfm_artist(&target.value)?,
        "tmdb" | "tvdb" | "tvmaze" | "anidb" | "anilist" | "mal" | "apple" | "deezer"
            if urls::numeric(&target.value) =>
        {
            target.value.clone()
        }
        _ => return None,
    };
    Some(format!("{}:{}:{value}", target.scheme, target.kind))
}

fn date(value: &str) -> Option<&str> {
    if !matches!(value.len(), 4 | 7 | 10)
        || !value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        return None;
    }
    let year: i32 = value.get(..4)?.parse().ok()?;
    let month = value
        .get(5..7)
        .map(str::parse::<u32>)
        .transpose()
        .ok()?
        .unwrap_or(1);
    let day = value
        .get(8..10)
        .map(str::parse::<u32>)
        .transpose()
        .ok()?
        .unwrap_or(1);
    ((1000..=2999).contains(&year) && chrono::NaiveDate::from_ymd_opt(year, month, day).is_some())
        .then_some(value)
}

fn related<'a>(
    links: &'a [Link],
    relations: &'static [&'static str],
) -> impl Iterator<Item = &'a Link> {
    relations
        .iter()
        .flat_map(move |&relation| links.iter().filter(move |link| link.relation == relation))
}

fn credits<'a>(links: &'a [Link], crew: bool) -> Vec<Credit<'a>> {
    let relations: &[_] = if crew {
        &["crew", "creator"]
    } else {
        &["cast", "guest_stars"]
    };
    let mut seen = HashSet::new();
    let mut credits: Vec<_> = related(links, relations).collect();
    if !crew {
        // Guest appearances follow the regular cast and each group retains its billing.
        credits.sort_by_key(|link| {
            (
                link.relation == "guest_stars",
                link.position.unwrap_or(i32::MAX),
            )
        });
    }
    credits
        .into_iter()
        .filter_map(|link| {
            let person = identity(link, &["person"])?;
            let name = text(&link.title)?;
            let job = if crew && link.relation == "creator" {
                Some("Creator")
            } else if crew {
                link.role.as_deref().and_then(text)
            } else {
                None
            };
            if !seen.insert((person.clone(), job)) {
                return None;
            }
            Some(Credit {
                person,
                name,
                job,
                photo: urls::image(link),
                character: (!crew)
                    .then_some(link.character.as_deref().and_then(text))
                    .flatten(),
            })
        })
        .take(if crew { 40 } else { 60 })
        .collect()
}

fn clips(links: &[Link]) -> Vec<Clip<'_>> {
    let mut seen = HashSet::new();
    let mut clips: Vec<_> = related(links, &["video"])
        .filter_map(|link| {
            let id = urls::youtube(link)?;
            let title = text(&link.title)?;
            let kind = match link.role.as_deref()?.to_ascii_lowercase().as_str() {
                "trailer" => "Trailer",
                "teaser" => "Teaser",
                "clip" => "Clip",
                "featurette" => "Featurette",
                "behind the scenes" => "Behind the Scenes",
                "bloopers" => "Bloopers",
                _ => return None,
            };
            seen.insert(id).then(|| Clip {
                id,
                title,
                kind,
                thumb: format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
            })
        })
        .collect();
    clips.sort_by_key(|clip| match clip.kind {
        "Trailer" => 0,
        "Teaser" => 1,
        _ => 2,
    });
    clips.truncate(16);
    clips
}

fn suggestions(owner: Uuid, links: &[Link]) -> Vec<Suggestion<'_>> {
    let mut seen = HashSet::new();
    related(links, &["recommendation", "similar"])
        .filter_map(|link| {
            let id = identity(link, &["movie", "tv", "anime"])?;
            let title = text(&link.title)?;
            if link.entity_id == Some(owner) || !seen.insert(id.clone()) {
                return None;
            }
            let year = link
                .date
                .as_deref()
                .and_then(date)
                .and_then(|d| d.get(..4)?.parse().ok());
            Some(Suggestion {
                id,
                title,
                year,
                poster: urls::image(link),
                refs: references(link),
            })
        })
        .take(24)
        .collect()
}

fn artists(owner: Uuid, links: &[Link]) -> Vec<ArtistRef<'_>> {
    let mut seen = HashSet::new();
    related(links, &["similar", "artist"])
        .filter_map(|link| {
            let id = identity(link, &["artist"])?;
            let name = text(&link.title)?;
            if link.entity_id == Some(owner) || !seen.insert(id.clone()) {
                return None;
            }
            Some(ArtistRef {
                id,
                name,
                photo: urls::image(link),
            })
        })
        .take(24)
        .collect()
}

fn releases(links: &[Link]) -> Vec<ReleaseType<'_>> {
    let mut seen = HashSet::new();
    let mut by_type = BTreeMap::<_, Vec<Release>>::new();
    for link in related(links, &["release_group", "store_release"]) {
        let kind = link
            .release_type
            .as_deref()
            .or(link.role.as_deref())
            .unwrap_or_default();
        let kind = match kind.to_ascii_lowercase().as_str() {
            "album" => "Album",
            "ep" => "EP",
            "single" => "Single",
            _ => continue,
        };
        let (Some(id), Some(title), Some(date)) = (
            identity(link, &["release_group", "release"]),
            text(&link.title),
            link.date.as_deref().and_then(date),
        ) else {
            continue;
        };
        if seen.insert(id.clone()) {
            by_type.entry(kind).or_default().push(Release {
                id,
                title,
                date,
                cover: urls::image(link),
            });
        }
    }
    by_type
        .into_iter()
        .map(|(kind, mut items)| {
            items.sort_by(|a, b| {
                b.date
                    .cmp(a.date)
                    .then_with(|| a.title.cmp(b.title))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let total = items.len();
            items.truncate(12);
            ReleaseType { kind, total, items }
        })
        .collect()
}

fn sites(record: &Record, links: &[Link]) -> Vec<Value> {
    let mut seen = HashSet::new();
    urls::record_sites(record)
        .chain(related(links, &["url"]).filter_map(|link| {
            urls::site(
                link.target
                    .as_ref()
                    .filter(|target| target.kind == "url")
                    .map_or(link.title.as_str(), |target| target.value.as_str()),
            )
        }))
        .filter(|(name, _)| seen.insert(*name))
        .take(12)
        .map(|(name, url)| json!({ "name": name, "url": url }))
        .collect()
}

fn strings<'a>(links: &'a [Link], relation: &str, limit: usize) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    links
        .iter()
        .filter(|link| link.relation == relation)
        .filter_map(|link| text(&link.title))
        .filter(|title| seen.insert(title.to_lowercase()))
        .take(limit)
        .collect()
}

fn add(value: &mut Value, key: &str, rows: Vec<impl Serialize>) {
    if !rows.is_empty() {
        value[key] = json!(rows);
    }
}

pub(super) fn details(record: &Record, links: &[Link]) -> Value {
    let mut value = json!({});
    add(&mut value, "sites", sites(record, links));
    match record.detail {
        Detail::Movie(_)
        | Detail::Tv(_)
        | Detail::Anime(_)
        | Detail::Episode(_)
        | Detail::AnimeEpisode(_) => {
            add(&mut value, "cast", credits(links, false));
            add(&mut value, "crew", credits(links, true));
            add(&mut value, "studios", strings(links, "studio", 24));
            add(&mut value, "clips", clips(links));
            add(&mut value, "related", suggestions(record.id, links));
            if let Some((id, label)) = related(links, &["collection"]).find_map(|link| {
                let key = link
                    .target
                    .as_ref()
                    .filter(|target| {
                        target.kind == "collection"
                            && target.scheme == "tmdb"
                            && urls::numeric(&target.value)
                    })
                    .map(|target| format!("tmdb:collection:{}", target.value))
                    .or_else(|| identity(link, &["collection"]))?;
                Some((key, text(&link.title)?))
            }) {
                value["collection"] = json!({ "id": id, "label": label });
            }
        }
        Detail::Artist(_) => {
            add(&mut value, "similar", artists(record.id, links));
            add(&mut value, "popular", strings(links, "top_track", 20));
            add(&mut value, "discography", releases(links));
        }
        _ => {}
    }
    value
}
