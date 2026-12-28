//! What only the page of an artist shows beside its portrait: a cutout,
//! clearart and a banner, its moods, and where a picture or text is from.
use serde::Serialize;
use serde_json::{Value, json};

use super::{Item, JsonSchema, image_url, text};

/// Who gave a picture. Its terms ask for the name and a link.
#[derive(Serialize, JsonSchema, Clone, Debug, PartialEq)]
#[schemars(rename = "PictureSource")]
pub(in crate::http::client) struct Credit {
    name: String,
    url: String,
    /// The license to name beside it, when its terms ask for that.
    #[serde(skip_serializing_if = "Option::is_none")]
    license: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    license_url: Option<String>,
}

/// The source to name for the text of a record.
pub(in crate::http::client) fn text_credit(record: &Value) -> Option<Credit> {
    match record["evidence"]["overview"]["source"].as_str()? {
        "audiodb" => Some(audiodb(record)),
        "wikipedia" => {
            let (language, title) = record["ids"]["wikipedia"].as_str()?.split_once(':')?;
            if language.is_empty() || !language.bytes().all(|c| c.is_ascii_lowercase()) {
                return None;
            }
            let base = format!("https://{language}.wikipedia.org/wiki/");
            let mut url = reqwest::Url::parse(&base).ok()?;
            let mut path = url.path_segments_mut().ok()?;
            path.pop_if_empty().push(&title.replace(' ', "_"));
            drop(path);
            Some(Credit {
                name: "Wikipedia".into(),
                url: url.into(),
                license: Some("CC BY-SA 4.0".into()),
                license_url: Some("https://creativecommons.org/licenses/by-sa/4.0/".into()),
            })
        }
        _ => None,
    }
}

/// The source to name for a picture. Other sources ask for no name beside it.
pub(in crate::http::client) fn credit(picture: &str, record: &Value) -> Option<Credit> {
    let url = reqwest::Url::parse(picture).ok()?;
    super::is_audiodb(url.host_str()?).then(|| audiodb(record))
}

fn audiodb(record: &Value) -> Credit {
    let id = record["ids"]["audiodb"]
        .as_str()
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
    Credit {
        name: "TheAudioDB".into(),
        url: match id {
            Some(id) => format!("https://www.theaudiodb.com/artist/{id}"),
            None => "https://www.theaudiodb.com".into(),
        },
        license: None,
        license_url: None,
    }
}

/// The kinds of picture that only an artist has.
pub(in crate::http) const FURTHER: [&str; 4] = ["cutout", "clearart", "banner", "wide"];

/// Which of these kinds a file of the item's folder is, by its name without the
/// ending. The page, the picture's address and the editor all ask this.
pub(in crate::http::client) fn own_kind(
    kind: &str,
    asset: &str,
    name: &str,
) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    let slot = match asset {
        "cutout" => "cutout",
        "art" => "clearart",
        "banner" => "banner",
        "thumb" if name == "landscape" || name.ends_with("-landscape") => "wide",
        _ => return None,
    };
    has(kind, slot).then_some(slot)
}

/// Whether items of a kind have such a picture at all.
fn has(kind: &str, slot: &str) -> bool {
    match kind {
        "artist" => FURTHER.contains(&slot),
        "movie" | "series" | "tv" | "anime" => matches!(slot, "clearart" | "banner"),
        _ => false,
    }
}

/// Which of these kinds a picture of the record is, with its address. The page
/// and the editor both ask this.
pub(in crate::http) fn further(record: &Value, image: &Value) -> Option<(&'static str, String)> {
    let slot = match image["category"].as_str()? {
        "cutout" => "cutout",
        "clearart" | "hdclearart" | "movieart" | "hdmovieclearart" => "clearart",
        "banner" | "musicbanner" | "moviebanner" | "tvbanner" => "banner",
        "wide" => "wide",
        _ => return None,
    };
    if !has(record["detail"]["kind"].as_str()?, slot) {
        return None;
    }
    Some((slot, image_url(image, "logo")?))
}

/// The picture of such a kind that shows without a choice: most likes first.
pub(in crate::http) fn automatic(record: &Value, slot: &str) -> Option<String> {
    record["artwork"]
        .as_array()?
        .iter()
        .filter_map(|image| {
            let (_, url) = further(record, image).filter(|found| found.0 == slot)?;
            Some((image["likes"].as_u64().unwrap_or(0), url))
        })
        .reduce(|best, next| if next.0 > best.0 { next } else { best })
        .map(|(_, url)| url)
}

/// Add them to the page of an item, after its own choices are made. A file of
/// the item's folder goes before the pictures of others.
pub(in crate::http::client) fn add(item: &mut Item, record: &Value, edits: &Value) {
    if !has(&item.kind, "banner") {
        return;
    }
    let display = &mut item.display;
    for (role, shown) in [
        ("portrait", &display.poster),
        ("backdrop", &display.backdrop),
        ("logo", &display.logo),
    ] {
        if let Some(credit) = shown.as_deref().and_then(|url| credit(url, record)) {
            display.artwork_sources.insert(role.into(), credit);
        }
    }
    for role in FURTHER {
        let (url, address) = match edits[format!("artwork_{role}")].as_str() {
            Some(chosen) => {
                let address = crate::http::client::preview_url(item.id, role, 960, chosen);
                (chosen.to_owned(), Some(address))
            }
            None if let Some(file) = display.own.get(role) => {
                let address = crate::http::client::preview_url(item.id, role, 960, file);
                (file.clone(), Some(address))
            }
            None => {
                let Some(url) = automatic(record, role) else {
                    continue;
                };
                let address = crate::http::client::artwork::further(item.id, role, &url);
                (url, address)
            }
        };
        let Some(address) = address else {
            continue;
        };
        display.artwork.insert(role.into(), address);
        if let Some(credit) = credit(&url, record) {
            display.artwork_sources.insert(role.into(), credit);
        }
    }
    let moods = record["moods"].as_array().into_iter().flatten();
    let moods: Vec<_> = moods.filter_map(text).collect();
    if !moods.is_empty() {
        display.details["moods"] = json!(moods);
    }
    // Only for the text of the record. Nobody knows the language of an edit.
    if display.overview.is_some() && display.overview == text(&record["overview"]) {
        let from = &record["evidence"]["overview"];
        display.overview_language = text(&from["language"]);
        display.overview_source = text_credit(record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_of_a_kind_that_the_item_has() {
        assert_eq!(own_kind("artist", "cutout", "cutout"), Some("cutout"));
        assert_eq!(own_kind("artist", "thumb", "Landscape"), Some("wide"));
        assert_eq!(own_kind("artist", "thumb", "thumb"), None);
        assert_eq!(own_kind("movie", "art", "Film-clearart"), Some("clearart"));
        assert_eq!(own_kind("tv", "banner", "banner"), Some("banner"));
        assert_eq!(own_kind("movie", "cutout", "cutout"), None);
        assert_eq!(own_kind("album", "banner", "banner"), None);
        let film = json!({"detail": {"kind": "movie"}, "artwork": [
            {"category":"hdmovieclearart","path":"https://assets.fanart.tv/fanart/a.png","likes":1}]});
        assert!(automatic(&film, "clearart").is_some());
    }

    #[test]
    fn takes_the_best_of_a_kind_and_names_its_source() {
        let cdn = "https://r2.theaudiodb.com/images/media/artist/cutout/paper.png";
        let record = json!({
            "ids": {"audiodb": "112233"},
            "detail": {"kind": "artist"},
            "artwork": [
                {"category":"banner","path":"https://assets.fanart.tv/fanart/a.jpg","likes":2},
                {"category":"musicbanner","path":"https://assets.fanart.tv/fanart/b.jpg","likes":5},
                {"category":"cutout","path":cdn},
                {"category":"clearart","path":"https://elsewhere.example/c.png"}
            ]
        });
        assert_eq!(automatic(&record, "cutout").as_deref(), Some(cdn));
        let banner = automatic(&record, "banner").unwrap();
        assert!(banner.ends_with("/b.jpg"));
        assert_eq!(automatic(&record, "clearart"), None, "an unknown host");
        let named = credit(cdn, &record).unwrap();
        assert_eq!(named.name, "TheAudioDB");
        assert_eq!(named.url, "https://www.theaudiodb.com/artist/112233");
        assert_eq!(credit(&banner, &record), None);
        let odd = json!({"ids": {"audiodb": "1/../2"}});
        assert_eq!(credit(cdn, &odd).unwrap().url, "https://www.theaudiodb.com");
        assert_eq!(credit("file:1:2:3", &record), None);
    }

    #[test]
    fn a_new_source_only_fills_a_gap() {
        let new = "https://r2.theaudiodb.com/images/media/artist/fanart/new.jpg";
        let old = "https://assets.fanart.tv/fanart/old.jpg";
        let new = json!({"category":"background","source":"audiodb","path":new,"width":3840});
        let old = json!({"category":"artistbackground","source":"fanart","path":old});
        let both = json!([new, old]);
        let shown = super::super::choose(&both, "backdrop").unwrap();
        assert!(shown.ends_with("/old.jpg"));
        let shown = super::super::choose(&json!([new]), "backdrop").unwrap();
        assert!(shown.ends_with("/new.jpg"));
    }
}
