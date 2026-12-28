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
    }
}

/// The kinds of picture that only an artist has.
pub(in crate::http) const FURTHER: [&str; 4] = ["cutout", "clearart", "banner", "wide"];

/// Which of these kinds a picture of the record is, with its address. The page
/// and the editor both ask this.
pub(in crate::http) fn further(record: &Value, image: &Value) -> Option<(&'static str, String)> {
    if record["detail"]["kind"] != "artist" {
        return None;
    }
    let slot = match image["category"].as_str()? {
        "cutout" => "cutout",
        "clearart" | "hdclearart" => "clearart",
        "banner" | "musicbanner" => "banner",
        "wide" => "wide",
        _ => return None,
    };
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

/// Add them to the page of an artist, after its own choices are made.
pub(in crate::http::client) fn add(item: &mut Item, record: &Value, edits: &Value) {
    if item.kind != "artist" {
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
        display.overview_source = (from["source"] == "audiodb").then(|| audiodb(record));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
