//! The subtitles of a film or an episode: the files beside it, those that Heya
//! downloaded for it, and the text tracks inside it for an app that does not
//! read them itself, such as one that gets a converted stream.

use axum::{
    extract::State,
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    answer::{Answer, Refusal, id},
    lists::Names,
    media::{MediaSource, sources},
    stream::Opened,
};
use crate::http::playback;

/// The format that a file of this kind has in an address.
fn own_format(codec: Option<&str>) -> Option<&'static str> {
    Some(match codec? {
        "subrip" => "srt",
        "ass" | "ssa" => "ass",
        "webvtt" => "vtt",
        _ => return None,
    })
}

/// The formats that an app reads in this way: `external` from an address of
/// their own, `embed` from inside the file.
fn accepted(profile: &Value, way: &str) -> Vec<String> {
    let field = |value: &Value, name: &str| {
        let (_, found) = value
            .as_object()?
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))?;
        Some(found.clone())
    };
    let Some(Value::Array(profiles)) = field(profile, "SubtitleProfiles") else {
        return Vec::new();
    };
    let text = |value: &Value, name: &str| {
        let text = field(value, name)?.as_str()?.to_ascii_lowercase();
        Some(text)
    };
    profiles
        .iter()
        .filter(|one| text(one, "Method").as_deref() == Some(way))
        .filter_map(|one| text(one, "Format"))
        .collect()
}

/// The own format when the app takes it or says nothing, else WebVTT.
fn format_for(own: &'static str, accepted: &[String]) -> &'static str {
    let names: &[&str] = match own {
        "srt" => &["srt", "subrip"],
        "ass" => &["ass", "ssa"],
        _ => &["vtt", "webvtt"],
    };
    let takes = accepted.is_empty() || accepted.iter().any(|name| names.contains(&name.as_str()));
    if takes { own } else { "vtt" }
}

/// Whether the app shows a text track from inside a file that it plays itself.
/// One that says nothing about subtitles does.
fn reads_inside(own: Option<&str>, inside: &[String], outside: &[String]) -> bool {
    let names: &[&str] = match own {
        Some("srt") => &["srt", "subrip"],
        Some("ass") => &["ass", "ssa"],
        Some("vtt") => &["vtt", "webvtt"],
        _ => &["mov_text", "text"],
    };
    let vtt = outside.iter().any(|name| name == "vtt" || name == "webvtt");
    inside.iter().any(|name| names.contains(&name.as_str())) || !vtt
}

/// Tell the app where each subtitle is. The ID of the file in the address is
/// signed, so the token does not have to be there.
pub(super) fn place(title: uuid::Uuid, source: &mut MediaSource, profile: &Value) {
    let (outside, inside) = (accepted(profile, "external"), accepted(profile, "embed"));
    let (title, file) = (id(title), source.id.clone());
    let converted = source.transcoding_url.is_some();
    for stream in source.subtitles() {
        let own = own_format(stream.codec.as_deref());
        let format = if stream.stored.is_some() {
            let Some(own) = own else {
                continue;
            };
            format_for(own, &outside)
        } else if !stream.is_text_subtitle_stream {
            // Heya draws it into the picture when the app asks for it.
            stream.delivery_method = Some(if converted { "Encode" } else { "Embed" });
            continue;
        } else if !converted && reads_inside(own, &inside, &outside) {
            stream.delivery_method = Some("Embed");
            continue;
        } else {
            "vtt"
        };
        stream.delivery_method = Some("External");
        stream.is_external_url = Some(false);
        stream.delivery_url = Some(format!(
            "/Videos/{title}/{file}/Subtitles/{}/0/Stream.{format}",
            stream.index
        ));
    }
}

/// Jellyfin's own form of a subtitle.
fn lines(vtt: &[u8]) -> Answer<axum::body::Bytes> {
    let ticks = |ms: u64| ms.saturating_mul(10_000);
    let events: Vec<Value> = playback::subtitle_lines(vtt)?
        .into_iter()
        .enumerate()
        .map(|(n, (start, end, text))| {
            json!({"Id": (n + 1).to_string(), "Text": text,
                "StartPositionTicks": ticks(start), "EndPositionTicks": ticks(end)})
        })
        .collect();
    Ok(json!({"TrackEvents": events}).to_string().into())
}

/// `.../subtitles/{index}/stream.{format}`, with or without a start in between.
pub(super) async fn read(
    opened: Opened,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Response> {
    let part = |name: &str| names.get(name).map(String::as_str);
    let index: usize = part("index")
        .and_then(|text| text.parse().ok())
        .ok_or(Refusal::Invalid("index"))?;
    // Heya does not cut subtitles for a stream that starts later.
    if part("start").is_some_and(|start| start.parse::<u64>().ok() != Some(0)) {
        return Err(Refusal::Unsupported);
    }
    let wanted = match part("name").and_then(|name| name.strip_prefix("stream.")) {
        Some("srt" | "subrip") => "srt",
        Some("ass" | "ssa") => "ass",
        Some("vtt" | "webvtt") => "vtt",
        // The web app asks for this in place of any other.
        Some("js" | "json") => "json",
        _ => return Err(Refusal::Unsupported),
    };
    let mut found = sources(&pool, &opened.caller, &[opened.title]).await?;
    let mut found = found.remove(&opened.title).unwrap_or_default();
    // The limits of the account hide a file, and with it its subtitles.
    let source = found
        .iter_mut()
        .find(|source| source.file == opened.file)
        .ok_or(Refusal::Missing)?;
    let stream = source
        .subtitles()
        .find(|stream| stream.index == index)
        .ok_or(Refusal::Missing)?;
    let vtt = matches!(wanted, "vtt" | "json");
    let own = own_format(stream.codec.as_deref());
    let bytes: axum::body::Bytes = match (stream.stored, stream.probed) {
        (Some(stored), _) if vtt || own == Some(wanted) => {
            let account = opened.caller.rights.account;
            playback::subtitle_file(&pool, account, opened.file, stored, vtt)
                .await?
                .into()
        }
        (None, Some(track)) if vtt && stream.is_text_subtitle_stream => {
            let session = opened.caller.heya();
            playback::embedded_subtitle(&pool, &session, opened.file, track).await?
        }
        _ => return Err(Refusal::Unsupported),
    };
    let bytes = match wanted {
        "json" => lines(&bytes)?,
        _ => bytes,
    };
    let kind = match wanted {
        "json" => "application/json",
        "srt" => "application/x-subrip; charset=utf-8",
        "ass" => "text/x-ssa; charset=utf-8",
        _ => "text/vtt; charset=utf-8",
    };
    let mut answer = bytes.into_response();
    let headers = answer.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    for (name, value) in [
        (header::CACHE_CONTROL, "private, no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_gets_a_format_that_it_reads() {
        let profile = json!({"SubtitleProfiles": [
            {"Format": "vtt", "Method": "External"},
            {"Format": "ASS", "Method": "External"},
            {"Format": "srt", "Method": "Embed"}]});
        let list = accepted(&profile, "external");
        assert_eq!(list, ["vtt", "ass"]);
        assert_eq!(format_for("srt", &list), "vtt");
        assert_eq!(format_for("ass", &list), "ass");
        assert_eq!(
            format_for("srt", &accepted(&Value::Null, "external")),
            "srt"
        );
        assert_eq!(own_format(Some("hdmv_pgs_subtitle")), None);
    }

    #[test]
    fn an_app_that_cannot_look_inside_gets_an_address() {
        let list = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        };
        let (none, vtt) = (list(&[]), list(&["vtt"]));
        assert!(reads_inside(Some("srt"), &none, &none));
        assert!(!reads_inside(Some("srt"), &none, &vtt));
        assert!(reads_inside(Some("srt"), &list(&["subrip"]), &vtt));
        assert!(!reads_inside(Some("ass"), &list(&["subrip"]), &vtt));
        assert!(reads_inside(None, &list(&["mov_text"]), &vtt));
    }
}
