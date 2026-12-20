//! Prefer a scanned LRC sidecar. Read embedded lyrics only when requested.
use super::*;
use crate::library::probe::{MAX_LYRICS as MAX_BYTES, embedded_lyrics};
use tokio::io::AsyncReadExt;

const MAX_LINES: usize = 4096;

// Keep the stem case-sensitive, even on a case-insensitive share. The folded
// path is indexed. Checking the original stem avoids matching a sibling track.
macro_rules! matched {
    ($prefix:literal, $suffix:literal) => {
        concat!(
            $prefix,
            r"
    FROM media_item i JOIN media_source s ON s.item_id=i.id
    JOIN library_file audio ON audio.id=s.file_id AND audio.library_id=i.library_id
    LEFT JOIN library_file f ON f.library_id=i.library_id AND f.class='lyrics'
      AND NOT f.retired AND f.missing_since IS NULL
      AND lower(f.path)=lower(regexp_replace(audio.path,'\.[^./]+$','.lrc'))
      AND left(f.path,-4)=regexp_replace(audio.path,'\.[^./]+$','')
      AND f.size_bytes BETWEEN 1 AND 262144
    WHERE i.available AND i.kind='track' AND NOT audio.retired
      AND audio.missing_since IS NULL AND audio.class='primary'
      AND (f.id IS NOT NULL OR audio.probe#>>'{music,has_lyrics}'='true')",
            $suffix
        )
    };
}

pub(super) async fn available(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(matched!("SELECT DISTINCT i.id", " AND i.id=ANY($1)"))
        .bind(ids)
        .fetch_all(pool)
        .await
}

#[derive(Serialize, JsonSchema, Debug, PartialEq)]
pub(super) struct LyricLine {
    /// Milliseconds from the beginning of the track. Null for plain text.
    at_ms: Option<i64>,
    text: String,
}

#[derive(sqlx::FromRow)]
struct Source {
    #[sqlx(flatten)]
    file: files::LocalFile,
    embedded: bool,
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Vec<LyricLine>>, ApiError> {
    let source = sqlx::query_as::<_, Source>(matched!(
        "SELECT l.root_path,l.link_root,f.path,f.stamp,NULL::text AS container,f.embedded
         FROM library l JOIN library_access a ON a.library_id=l.id
         JOIN LATERAL (SELECT i.library_id,coalesce(f.path,audio.path) AS path,coalesce(f.stamp,audio.stamp) AS stamp,
              f.id IS NULL AS embedded",
        "
              AND i.id=$1 AND i.library_id=l.id ORDER BY embedded,s.position,path,audio.id LIMIT 1) f ON true
         WHERE a.account_id=$2"
    ))
    .bind(id)
    .bind(session.user)
    .fetch_one(&pool)
    .await?;
    let (reader, path, len) = files::open(&source.file).await?;
    let invalid = || ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_lyrics");
    if source.embedded {
        let file = reader.into_std().await;
        let text = tokio::task::spawn_blocking(move || embedded_lyrics(file, &path))
            .await
            .map_err(ApiError::unavailable)?
            .ok_or_else(invalid)?;
        return parse(&text).map(Json).ok_or_else(invalid);
    }
    let mut data = String::new();
    reader
        .take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut data)
        .await
        .map_err(|_| invalid())?;
    if data.len() as u64 != len || data.len() > MAX_BYTES || data.contains('\0') {
        return Err(invalid());
    }
    parse(&data).map(Json).ok_or_else(invalid)
}

fn timestamp(tag: &str) -> Option<i64> {
    let (minutes, rest) = tag.split_once(':')?;
    let (seconds, fraction) = rest.split_once(['.', ':']).unwrap_or((rest, ""));
    if minutes.len() > 4
        || seconds.len() != 2
        || fraction.len() > 3
        || ![minutes, seconds, fraction]
            .iter()
            .all(|s| s.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let seconds = seconds.parse::<i64>().ok()?;
    if seconds >= 60 {
        return None;
    }
    let ms = fraction
        .bytes()
        .zip([100, 10, 1])
        .map(|(b, m)| i64::from(b - b'0') * m)
        .sum::<i64>();
    Some(minutes.parse::<i64>().ok()? * 60_000 + seconds * 1000 + ms)
}

fn parse(data: &str) -> Option<Vec<LyricLine>> {
    let mut lines = Vec::new();
    let mut offset = 0i64;
    let mut remaining = MAX_BYTES;
    let mut timed = false;
    for raw in data.trim_start_matches('\u{feff}').lines() {
        let mut line = raw.trim();
        let mut stamps = Vec::new();
        while let Some((tag, rest)) = line.strip_prefix('[').and_then(|s| s.split_once(']')) {
            if let Some(at) = timestamp(tag) {
                stamps.push(Some(at));
            } else if let Some((key, value)) = tag.split_once(':') {
                if key.eq_ignore_ascii_case("offset") {
                    offset = i64::from(value.trim().parse::<i32>().ok()?);
                }
            } else {
                break;
            }
            line = rest.trim_start();
        }
        if line.is_empty() {
            continue;
        }
        if stamps.is_empty() {
            stamps.push(None);
        } else {
            timed = true;
        }
        for at_ms in stamps {
            if lines.len() == MAX_LINES {
                return None;
            }
            remaining = remaining.checked_sub(line.len())?;
            lines.push(LyricLine {
                at_ms,
                text: line.to_string(),
            });
        }
    }
    if timed {
        lines.retain(|line| line.at_ms.is_some());
        for line in &mut lines {
            line.at_ms = line.at_ms.map(|t| (t - offset).max(0));
        }
        lines.sort_by_key(|line| line.at_ms);
    }
    (!lines.is_empty()).then_some(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lrc_handles_repeats_offsets_and_plain_text() {
        let parsed = parse(
            "\u{feff}[ar:Artist]\r\n[00:02.30][00:00.010] Repeat\n[00:01.1]Middle\n[offset:+20]",
        )
        .unwrap();
        assert_eq!(
            parsed
                .iter()
                .map(|l| (l.at_ms, l.text.as_str()))
                .collect::<Vec<_>>(),
            [
                (Some(0), "Repeat"),
                (Some(1080), "Middle"),
                (Some(2280), "Repeat")
            ]
        );
        assert_eq!(
            parse("[ti:Name]\nLine one\nLine two").unwrap()[1].at_ms,
            None
        );
        assert_eq!(
            parse("[offset:-20]\n[01:03]歌").unwrap()[0].at_ms,
            Some(63020)
        );
        assert!(parse("[ti:Name]").is_none());
        assert!(parse(&format!("{}{}", "[00:01]".repeat(900), "a".repeat(1000))).is_none());
        assert!(parse(&"Line\n".repeat(MAX_LINES + 1)).is_none());
        assert_eq!(timestamp("01:89.0"), None);
    }
}
