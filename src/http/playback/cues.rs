//! Text for hosts without a native text track. Use the same checked WebVTT
//! conversion as the native player, before applying a fragmented stream offset.
use super::*;
use plan::SubtitleDelivery;
use regex::Regex;
use std::sync::LazyLock;

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SubtitleCue")]
pub(super) struct Cue {
    start_ms: u64,
    end_ms: u64,
    text: String,
}

pub(super) async fn read(
    pool: &PgPool,
    id: Uuid,
    key: &Key,
    delivery: SubtitleDelivery,
) -> Result<(Vec<u8>, u64)> {
    let live = load(pool, id, key).await?;
    if key.rendition.is_some()
        || !tracks::needs_vtt(&live.plan)
        || live.plan.subtitle_delivery != delivery
    {
        return Err(hidden());
    }
    let input = files::input(pool, &live.file).await?;
    let bytes = tracks::vtt(
        pool,
        live.account_id,
        live.file_id,
        &live.file.stamp,
        &live.plan,
        input,
    )
    .await?;
    let current = load(pool, id, key).await?;
    if current.runtime.revision != live.runtime.revision {
        return Err(playback_changed());
    }
    Ok((bytes, live.plan.stream_start_ms))
}

pub(super) async fn serve(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let (bytes, _) = read(&pool, id, &key, SubtitleDelivery::Cues).await?;
    let cues = tokio::task::spawn_blocking(move || parse(&bytes))
        .await
        .map_err(ApiError::unavailable)??;
    load(&pool, id, &key).await?;
    Ok(([(header::CACHE_CONTROL, "private, no-store")], Json(cues)).into_response())
}

/// The lines of a WebVTT file without markup: start and end in milliseconds, text.
pub(in crate::http) fn lines(bytes: &[u8]) -> Result<Vec<(u64, u64, String)>> {
    let cues = parse(bytes)?.into_iter();
    Ok(cues
        .map(|cue| (cue.start_ms, cue.end_ms, cue.text))
        .collect())
}

fn plain(text: &str) -> String {
    static MARKUP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)</?(?:b|i|u|v|c|ruby|rt|lang|font)(?:[.\s][^<>\n]*)?>|<\d{2}:\d{2}(?::\d{2})?\.\d{3}>|\{\\[^}\n]*\}"
    ).expect("valid subtitle markup")
    });
    let stripped = MARKUP.replace_all(text, "");
    // Decode after removing formatting, so a literal &lt;i&gt; remains visible.
    stripped
        .trim()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", "\u{a0}")
        .replace("&lrm;", "\u{200e}")
        .replace("&rlm;", "\u{200f}")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn parse(bytes: &[u8]) -> Result<Vec<Cue>> {
    let src = std::str::from_utf8(bytes)
        .map_err(|_| bad("unsupported_subtitle"))?
        .replace("\r\n", "\n");
    let mut cues = Vec::new();
    for block in src.split("\n\n") {
        let mut lines = block.trim().lines();
        let Some(first) = lines.next() else { continue };
        if first.starts_with("WEBVTT")
            || first.starts_with("NOTE")
            || first == "STYLE"
            || first == "REGION"
        {
            continue;
        }
        let timing = if first.contains(" --> ") {
            first
        } else {
            lines.next().unwrap_or_default()
        };
        let Some((from, until)) = timing.split_once(" --> ") else {
            continue;
        };
        let until = until.split_whitespace().next().unwrap_or_default();
        let (Some(start_ms), Some(end_ms)) = (
            progressive::parse_time(from.trim()),
            progressive::parse_time(until),
        ) else {
            continue;
        };
        if start_ms >= end_ms {
            continue;
        }
        let text = plain(&lines.collect::<Vec<_>>().join("\n"));
        if text.is_empty() {
            continue;
        }
        if cues.len() >= 100_000 {
            return Err(bad("unsupported_subtitle"));
        }
        cues.push(Cue {
            start_ms,
            end_ms,
            text,
        });
    }
    cues.sort_by_key(|cue| cue.start_ms);
    Ok(cues)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strip_style_keep_literal_text_and_overlaps() {
        let src=b"WEBVTT\r\n\r\nNOTE test\r\n00:01.100 --> 00:01.200\r\nskip\r\n\r\nID\r\n00:02.000 --> 00:03.250 align:start\r\n<v Sam><i>A &amp; B</i>\r\n&lt;i&gt; 2 < 3</v>\r\n\r\n00:00:01.000 --> 00:00:02.500\r\n{\\an8}<c.red>First</c>\r\n";
        let Ok(rows) = parse(src) else {
            panic!("valid subtitles were rejected")
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "First");
        assert_eq!((rows[1].start_ms, rows[1].end_ms), (2000, 3250));
        assert_eq!(rows[1].text, "A & B\n<i> 2 < 3");
    }
}
