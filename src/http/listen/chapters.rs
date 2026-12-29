//! Chapters of a podcast episode: from the file that the feed names, from the
//! head of the audio file, or from the times in the notes. They are read when
//! somebody asks for them, and kept.
use std::{process::Stdio, time::Duration};

use reqwest::{Response, header};
use serde::Deserialize;
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use super::{Chapter, Result, feed, net};

const MOST: usize = 500;
/// Chapters stand before the sound, after the cover.
const HEAD: usize = 4 * 1024 * 1024;

#[derive(sqlx::FromRow)]
struct Source {
    chapters_url: Option<String>,
    audio_url: String,
    summary: String,
    duration_seconds: Option<i32>,
    kept: bool,
}

pub async fn of(pool: &PgPool, episode: Uuid) -> Result<Vec<Chapter>> {
    let source: Option<Source> = sqlx::query_as(
        "SELECT chapters_url,audio_url,summary,duration_seconds,chapters_at IS NOT NULL AS kept
         FROM podcast_episodes WHERE id=$1",
    )
    .bind(episode)
    .fetch_optional(pool)
    .await?;
    let Some(source) = source else {
        return Ok(Vec::new());
    };
    if source.kept {
        return Ok(sqlx::query_as(
            "SELECT episode_start_ms AS start_ms,title FROM segments WHERE owner='podcast' AND episode_id=$1 ORDER BY start_ms",
        )
        .bind(episode)
        .fetch_all(pool)
        .await?);
    }
    let named = match &source.chapters_url {
        Some(url) => file(url).await,
        None => Some(Vec::new()),
    };
    let mut answered = named.is_some();
    let mut chapters = tidy(named.unwrap_or_default(), source.duration_seconds);
    if chapters.is_empty() {
        let inside = audio(&source.audio_url).await;
        answered &= inside.is_some();
        chapters = tidy(inside.unwrap_or_default(), source.duration_seconds);
    }
    if chapters.is_empty() {
        chapters = tidy(noted(&source.summary), source.duration_seconds);
    }
    if answered {
        keep(pool, episode, &source, &chapters).await?;
    }
    Ok(chapters)
}

async fn keep(pool: &PgPool, episode: Uuid, source: &Source, chapters: &[Chapter]) -> Result<()> {
    let mut tx = pool.begin().await?;
    // The feed may have changed the episode in the meantime.
    let same = sqlx::query(
        "UPDATE podcast_episodes SET chapters_at=now()
         WHERE id=$1 AND audio_url=$2 AND summary=$3 AND chapters_url IS NOT DISTINCT FROM $4",
    )
    .bind(episode)
    .bind(&source.audio_url)
    .bind(&source.summary)
    .bind(&source.chapters_url)
    .execute(&mut *tx)
    .await?;
    if same.rows_affected() == 0 {
        return Ok(());
    }
    sqlx::query("DELETE FROM segments WHERE owner='podcast' AND episode_id=$1")
        .bind(episode)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO segments(owner,episode_id,episode_start_ms,title)
         SELECT 'podcast',$1,start,title FROM unnest($2::int[],$3::text[]) AS n(start,title)",
    )
    .bind(episode)
    .bind(chapters.iter().map(|c| c.start_ms).collect::<Vec<_>>())
    .bind(chapters.iter().map(|c| &*c.title).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// In order, each start once and within the episode. One chapter is none.
fn tidy(mut chapters: Vec<Chapter>, seconds: Option<i32>) -> Vec<Chapter> {
    let end = seconds.map_or(i32::MAX, |s| s.saturating_mul(1000));
    chapters.retain(|c| (0..end).contains(&c.start_ms) && !c.title.is_empty());
    chapters.sort_by_key(|c| c.start_ms);
    chapters.dedup_by_key(|c| c.start_ms);
    chapters.truncate(MOST);
    if chapters.len() < 2 {
        chapters.clear();
    }
    chapters
}

fn chapter(seconds: f64, title: &str) -> Option<Chapter> {
    Some(Chapter {
        start_ms: (seconds * 1000.).round() as i32,
        title: feed::plain(title, 240)?,
    })
}

async fn body(mut response: Response, most: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    while bytes.len() < most {
        let Some(chunk) = response.chunk().await.ok()? else {
            break;
        };
        bytes.extend_from_slice(&chunk);
    }
    bytes.truncate(most);
    Some(bytes)
}

/// The JSON file of the podcast namespace. None when it does not answer.
async fn file(url: &str) -> Option<Vec<Chapter>> {
    let headers = [(header::ACCEPT_ENCODING, "identity")];
    let (_, response) = net::open(net::url(url).ok()?, &headers).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    Some(read_file(&body(response, 2 * 1024 * 1024).await?))
}

fn read_file(bytes: &[u8]) -> Vec<Chapter> {
    #[derive(Deserialize)]
    struct File {
        chapters: Vec<Item>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item {
        start_time: f64,
        title: Option<String>,
        /// False for a change of the picture, which no list shows.
        toc: Option<bool>,
    }
    let Ok(file) = serde_json::from_slice::<File>(bytes) else {
        return Vec::new();
    };
    file.chapters
        .into_iter()
        .filter(|item| item.toc != Some(false))
        .filter_map(|item| chapter(item.start_time, &item.title?))
        .collect()
}

/// What the head of the audio file says. None when it does not answer.
async fn audio(url: &str) -> Option<Vec<Chapter>> {
    let range = format!("bytes=0-{}", HEAD - 1);
    let headers = [
        (header::RANGE, range.as_str()),
        (header::ACCEPT_ENCODING, "identity"),
    ];
    let (_, response) = net::open(net::url(url).ok()?, &headers).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let head = body(response, HEAD).await?;
    Some(probe(&head).await.unwrap_or_default())
}

async fn probe(head: &[u8]) -> Option<Vec<Chapter>> {
    #[derive(Deserialize)]
    struct Probe {
        chapters: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        start_time: String,
        tags: Option<Tags>,
    }
    #[derive(Deserialize)]
    struct Tags {
        title: Option<String>,
    }
    let mut command = crate::background::tool("ffprobe");
    command
        .args(["-v", "error", "-protocol_whitelist", "pipe"])
        .args(["-format_whitelist", "mp3,mov,ogg,flac,wav,aac"])
        .args(["-show_chapters", "-of", "json", "-i", "pipe:0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().ok()?;
    let mut input = child.stdin.take()?;
    let send = async move {
        // It stops reading when it knows enough.
        let _ = input.write_all(head).await;
    };
    let run = async { tokio::join!(send, child.wait_with_output()).1 };
    let output = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .ok()?
        .ok()?;
    let found: Probe = serde_json::from_slice(&output.stdout).ok()?;
    let chapters = found
        .chapters
        .into_iter()
        .filter_map(|item| chapter(item.start_time.parse().ok()?, &item.tags?.title?));
    Some(chapters.collect())
}

/// Chapters from notes such as "0:00 Intro 2:15 The news". Only a list that
/// begins at zero is one, as on other players. Other times in a text are not.
fn noted(notes: &str) -> Vec<Chapter> {
    let mut found: Vec<(i32, Vec<&str>)> = Vec::new();
    for word in notes.split(' ') {
        let bare = word.trim_matches(|c: char| !c.is_ascii_digit());
        // "(0:00)" and "0:00 -", but not "at10:30pm".
        let alone = !word.chars().any(char::is_alphabetic);
        match clock(bare).filter(|_| alone) {
            Some(at) if found.last().is_none_or(|(last, _)| at > *last) => {
                if found.is_empty() && at != 0 {
                    return Vec::new();
                }
                found.push((at, Vec::new()));
            }
            _ => {
                if let Some((_, title)) = found.last_mut() {
                    title.push(word);
                }
            }
        }
    }
    let last = found.len().saturating_sub(1);
    let mut chapters = Vec::new();
    for (index, (at, words)) in found.iter().enumerate() {
        let mut title = String::new();
        for word in words {
            // The notes go on after the last chapter.
            if index == last && (word.contains("://") || title.len() + word.len() > 80) {
                break;
            }
            title.push_str(word);
            title.push(' ');
            if index == last && word.ends_with(['.', '!', '?']) {
                break;
            }
        }
        let title = title.trim_matches(|c: char| c.is_whitespace() || "-–—:|•·,;".contains(c));
        // Between two chapters stands a name, not a story.
        if title.is_empty() || title.len() > 200 {
            return Vec::new();
        }
        chapters.extend(chapter(f64::from(*at), title));
    }
    chapters
}

/// Seconds of "1:02:03" or "62:03".
fn clock(value: &str) -> Option<i32> {
    let parts: Vec<&str> = value.split(':').collect();
    if !(2..=3).contains(&parts.len()) || parts[1..].iter().any(|part| part.len() != 2) {
        return None;
    }
    let mut seconds = 0;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let number: i32 = part.parse().ok()?;
        if index > 0 && number > 59 {
            return None;
        }
        seconds = seconds * 60 + number;
    }
    Some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(chapters: Vec<Chapter>) -> Vec<(i32, String)> {
        let chapters = tidy(chapters, Some(4000));
        chapters
            .into_iter()
            .map(|c| (c.start_ms, c.title))
            .collect()
    }

    fn expected(rows: &[(i32, &str)]) -> Vec<(i32, String)> {
        rows.iter()
            .map(|(at, name)| (*at, (*name).into()))
            .collect()
    }

    #[test]
    fn chapters_come_from_a_file_and_from_notes() {
        let file = br#"{"version":"1.2.0","chapters":[
            {"startTime":90.5,"title":"The &amp; news"},{"startTime":0,"title":"Intro"},
            {"startTime":95,"toc":false,"title":"Picture"},{"startTime":99},
            {"startTime":9999,"title":"After the end"}]}"#;
        let found = expected(&[(0, "Intro"), (90_500, "The & news")]);
        assert_eq!(list(read_file(file)), found);
        assert!(list(read_file(b"<html>")).is_empty());

        let notes = "We talk. Chapters: (0:00) Intro 02:15 - News at 10 [1:02:03] Mail. Follow us.";
        let found = expected(&[(0, "Intro"), (135_000, "News at 10"), (3_723_000, "Mail.")]);
        assert_eq!(list(noted(notes)), found);
        for none in [
            "Live at 10:30 and 11:45 today",
            "0:00 Only one",
            "0:00 1:00 2:00",
            "",
        ] {
            assert!(list(noted(none)).is_empty(), "{none}");
        }
    }

    #[tokio::test]
    async fn chapters_come_from_the_head_of_an_audio_file() {
        fn frame(id: &[u8], body: &[u8]) -> Vec<u8> {
            [id, &(body.len() as u32).to_be_bytes(), &[0, 0], body].concat()
        }
        let mut tag = Vec::new();
        for (index, title) in ["Intro", "News"].iter().enumerate() {
            let at = |ms: usize| (ms as u32).to_be_bytes();
            let name = frame(b"TIT2", &[&[0], title.as_bytes()].concat());
            let id = format!("c{index}\0");
            let (start, end) = (at(index * 60_000), at((index + 1) * 60_000));
            let body = [id.as_bytes(), &start, &end, &[0xff; 8], &name].concat();
            tag.extend(frame(b"CHAP", &body));
        }
        let size = tag.len() as u32;
        let size = [21, 14, 7, 0].map(|shift| (size >> shift) as u8 & 0x7f);
        let mut sound = [b"ID3\x03\0\0".as_slice(), &size, &tag].concat();
        for _ in 0..20 {
            sound.extend([0xff, 0xfb, 0x90, 0x00]);
            sound.extend([0; 413]);
        }
        let found = probe(&sound).await.expect("ffprobe");
        assert_eq!(list(found), expected(&[(0, "Intro"), (60_000, "News")]));
    }
}
