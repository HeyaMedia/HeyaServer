//! The subtitle files beside a film or an episode, and those that Heya
//! downloaded for it. Players read the tracks inside a file themselves.

use axum::{
    extract::State,
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};
use serde_json::Value;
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

/// The formats that an app reads from an address of their own.
fn accepted(profile: &Value) -> Vec<String> {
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
        .filter(|one| text(one, "Method").as_deref() == Some("external"))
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

/// Tell the app where each subtitle is. The ID of the file in the address is
/// signed, so the token does not have to be there.
pub(super) fn place(title: uuid::Uuid, source: &mut MediaSource, profile: &Value) {
    let accepted = accepted(profile);
    let (title, file) = (id(title), source.id.clone());
    for stream in source.subtitles() {
        if stream.stored.is_none() {
            stream.delivery_method = Some("Embed");
            continue;
        }
        let Some(own) = own_format(stream.codec.as_deref()) else {
            continue;
        };
        let format = format_for(own, &accepted);
        stream.delivery_method = Some("External");
        stream.is_external_url = Some(false);
        stream.delivery_url = Some(format!(
            "/Videos/{title}/{file}/Subtitles/{}/0/Stream.{format}",
            stream.index
        ));
    }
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
    let own = own_format(stream.codec.as_deref());
    let Some(stored) = stream
        .stored
        .filter(|_| wanted == "vtt" || own == Some(wanted))
    else {
        return Err(Refusal::Unsupported);
    };
    let account = opened.caller.rights.account;
    let bytes =
        playback::subtitle_file(&pool, account, opened.file, stored, wanted == "vtt").await?;
    let kind = match wanted {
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
    use serde_json::json;

    #[test]
    fn an_app_gets_a_format_that_it_reads() {
        let profile = json!({"SubtitleProfiles": [
            {"Format": "vtt", "Method": "External"},
            {"Format": "ASS", "Method": "External"},
            {"Format": "srt", "Method": "Embed"}]});
        let list = accepted(&profile);
        assert_eq!(list, ["vtt", "ass"]);
        assert_eq!(format_for("srt", &list), "vtt");
        assert_eq!(format_for("ass", &list), "ass");
        assert_eq!(format_for("srt", &accepted(&Value::Null)), "srt");
        assert_eq!(own_format(Some("hdmv_pgs_subtitle")), None);
    }
}
