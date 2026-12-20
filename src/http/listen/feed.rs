use super::net;
use chrono::{DateTime, NaiveDate, Utc};
use futures_util::{StreamExt, stream};
use reqwest::Url;
use roxmltree::{Document, Node, ParsingOptions};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

const MAX_ENTRIES: usize = 200;
const MAX_MEDIA_HOSTS: usize = 12;

#[derive(Debug)]
pub(super) enum Error {
    Fetch(net::Error),
    Invalid,
}

pub(super) struct Feed {
    pub title: String,
    pub publisher: String,
    pub summary: String,
    pub image_url: Option<Url>,
    pub language: Option<String>,
    pub episodes: Vec<Entry>,
}

#[derive(Serialize)]
pub(super) struct Entry {
    pub source_key: String,
    title: String,
    summary: String,
    published_at: Option<DateTime<Utc>>,
    duration_seconds: Option<i32>,
    audio_url: String,
    ordinal: usize,
}

pub(super) async fn import(url: Url) -> Result<Feed, Error> {
    let (base, bytes) = net::fetch(url).await.map_err(Error::Fetch)?;
    let mut feed = parse(&base, &bytes)?;
    feed.check_media().await;
    Ok(feed)
}

impl Feed {
    async fn check_media(&mut self) {
        let mut hosts = BTreeMap::new();
        for url in self
            .episodes
            .iter()
            .filter_map(|e| Url::parse(&e.audio_url).ok())
            .chain(self.image_url.iter().cloned())
        {
            if let Some(host) = url.host_str()
                && hosts.len() < MAX_MEDIA_HOSTS
            {
                hosts.entry(host.to_owned()).or_insert(url);
            }
        }
        let public: HashSet<_> = stream::iter(
            hosts
                .into_iter()
                .map(|(host, url)| async move { net::public(&url).await.ok().map(|()| host) }),
        )
        .buffer_unordered(4)
        .filter_map(std::future::ready)
        .collect()
        .await;
        let is_public = |url: &Url| url.host_str().is_some_and(|host| public.contains(host));
        self.episodes
            .retain(|entry| Url::parse(&entry.audio_url).is_ok_and(|url| is_public(&url)));
        self.image_url = self.image_url.take().filter(is_public);
    }
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|n| n.has_tag_name(name))
}

fn field<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    child(node, name)?
        .text()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn plain(value: &str, limit: usize) -> Option<String> {
    let mut result = String::new();
    let mut tag = false;
    let mut space = false;
    for c in value.chars() {
        match c {
            '<' => {
                tag = true;
                space = !result.is_empty();
            }
            '>' if tag => tag = false,
            _ if tag => (),
            _ if c.is_whitespace() => space = !result.is_empty(),
            _ if c.is_control() => (),
            _ => {
                if result.len() + c.len_utf8() + usize::from(space) > limit {
                    break;
                }
                if space {
                    result.push(' ');
                    space = false;
                }
                result.push(c);
            }
        }
    }
    (!result.is_empty()).then_some(result)
}

fn display(node: Node<'_, '_>, fields: &[&str], limit: usize) -> Option<String> {
    fields
        .iter()
        .find_map(|name| field(node, name).and_then(|value| plain(value, limit)))
}

fn media(base: &Url, raw: &str) -> Option<Url> {
    if raw.len() > 2048 || raw.contains(|c: char| c == '\\' || c.is_control() || c.is_whitespace())
    {
        return None;
    }
    net::url(base.join(raw).ok()?.as_str()).ok()
}

fn audio(base: &Url, item: Node<'_, '_>) -> Option<Url> {
    item.children().find_map(|n| {
        let raw = if n.has_tag_name("enclosure") {
            n.attribute("url")?
        } else if n.has_tag_name("link") && n.attribute("rel") == Some("enclosure") {
            n.attribute("href")?
        } else {
            return None;
        };
        let url = media(base, raw)?;
        let supported = match n.attribute("type").map(str::to_ascii_lowercase).as_deref() {
            Some(kind) => kind.starts_with("audio/") || matches!(kind, "application/ogg"),
            None => url.path().rsplit_once('.').is_some_and(|(_, ext)| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "mp3" | "m4a" | "aac" | "ogg" | "opus" | "flac" | "wav"
                )
            }),
        };
        supported.then_some(url)
    })
}

fn image(base: &Url, node: Node<'_, '_>) -> Option<Url> {
    node.children()
        .filter(|n| n.has_tag_name("image"))
        .find_map(|n| media(base, n.attribute("href").or_else(|| field(n, "url"))?))
        .or_else(|| media(base, field(node, "logo")?))
}

fn date(value: &str) -> Option<DateTime<Utc>> {
    if value.len() > 128 {
        return None;
    }
    DateTime::parse_from_rfc2822(value)
        .or_else(|_| DateTime::parse_from_rfc3339(value))
        .map(|date| date.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
            Some(date.and_hms_opt(0, 0, 0)?.and_utc())
        })
}

fn duration(value: &str) -> Option<i32> {
    if value.len() > 16 {
        return None;
    }
    let fields = value
        .split(':')
        .map(str::parse::<i32>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let seconds = match fields.as_slice() {
        [s] => *s,
        [m, s] if (0..60).contains(s) && *m >= 0 => m.checked_mul(60)?.checked_add(*s)?,
        [h, m, s] if (0..60).contains(s) && (0..60).contains(m) && *h >= 0 => {
            h.checked_mul(3600)?.checked_add(m * 60 + s)?
        }
        _ => return None,
    };
    (1..=604800).contains(&seconds).then_some(seconds)
}

fn parse(base: &Url, bytes: &[u8]) -> Result<Feed, Error> {
    let xml = std::str::from_utf8(bytes).map_err(|_| Error::Invalid)?;
    let doc = Document::parse_with_options(
        xml,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: 30_000,
            ..Default::default()
        },
    )
    .map_err(|_| Error::Invalid)?;
    let root = doc.root_element();
    let (node, item) = match root.tag_name().name() {
        "rss" => (child(root, "channel").ok_or(Error::Invalid)?, "item"),
        "feed" => (root, "entry"),
        _ => return Err(Error::Invalid),
    };
    let title = display(node, &["title"], 240).ok_or(Error::Invalid)?;
    let mut keys = HashSet::new();
    let episodes = node
        .children()
        .filter(|n| n.has_tag_name(item))
        .enumerate()
        .filter_map(|(ordinal, item)| {
            let audio_url = audio(base, item)?.to_string();
            let title = display(item, &["title"], 240)?;
            let guid = field(item, "guid")
                .or_else(|| field(item, "id"))
                .filter(|id| id.len() <= 1024);
            let key = guid.map_or_else(|| format!("url:{audio_url}"), |guid| format!("id:{guid}"));
            let source_key = hex::encode(Sha256::digest(key));
            if !keys.insert(source_key.clone()) {
                return None;
            }
            Some(Entry {
                source_key,
                title,
                audio_url,
                ordinal,
                summary: display(
                    item,
                    &["description", "summary", "encoded", "content"],
                    4000,
                )
                .unwrap_or_default(),
                published_at: ["pubDate", "published", "updated"]
                    .iter()
                    .find_map(|name| field(item, name).and_then(date)),
                duration_seconds: field(item, "duration").and_then(duration),
            })
        })
        .take(MAX_ENTRIES)
        .collect();
    Ok(Feed {
        title,
        episodes,
        publisher: child(node, "author")
            .and_then(|author| display(author, &["name"], 240))
            .or_else(|| display(node, &["author", "managingEditor"], 240))
            .unwrap_or_default(),
        summary: display(node, &["description", "subtitle", "summary"], 4000).unwrap_or_default(),
        image_url: image(base, node),
        language: display(node, &["language"], 32).or_else(|| {
            node.attribute(("http://www.w3.org/XML/1998/namespace", "lang"))
                .and_then(|value| plain(value, 32))
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn imports_synthetic_rss_and_filters_unsafe_media() {
        // Literal addresses avoid DNS and the test never opens a media connection.
        let base = net::url("https://8.8.8.8/podcasts/feed.xml").unwrap();
        let raw = br#"<rss xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd"><channel>
          <title>The Feed</title><description><![CDATA[<p>A show.</p>]]></description>
          <itunes:author>Heya</itunes:author><language>en</language>
          <itunes:image href="/cover.png"/>
          <item><guid>stable</guid><title>Pilot</title><itunes:duration>1:34</itunes:duration>
            <pubDate>Sat, 19 Dec 2026 10:00:00 +0000</pubDate>
            <enclosure url="audio.mp3" type="audio/mpeg"/></item>
          <item><guid>stable</guid><title>Duplicate</title><enclosure url="/dup.mp3"/></item>
          <item><title>Local only</title><enclosure url="https://127.0.0.1/secret.mp3"/></item>
          <item><title>Text only</title><enclosure url="/index.html" type="text/html"/></item>
        </channel></rss>"#;
        let mut feed = parse(&base, raw).unwrap();
        feed.check_media().await;
        assert_eq!(feed.summary, "A show.");
        assert_eq!(feed.publisher, "Heya");
        assert_eq!(feed.episodes.len(), 1);
        assert_eq!(
            feed.episodes[0].audio_url,
            "https://8.8.8.8/podcasts/audio.mp3"
        );
        assert_eq!(feed.episodes[0].duration_seconds, Some(94));
        assert!(feed.episodes[0].published_at.is_some());
        assert_eq!(feed.image_url.unwrap().path(), "/cover.png");
        let updated = String::from_utf8(raw.to_vec())
            .unwrap()
            .replace("audio.mp3", "new.mp3");
        assert_eq!(
            feed.episodes[0].source_key,
            parse(&base, updated.as_bytes()).unwrap().episodes[0].source_key
        );
    }

    #[test]
    fn reads_atom_and_disallows_dtds() {
        let base = net::url("https://8.8.8.8/feed").unwrap();
        let atom = br#"<feed xmlns="http://www.w3.org/2005/Atom" xml:lang="en">
          <title>A podcast</title><author><name>Author</name></author>
          <entry><id>one</id><title>One</title><updated>2026-07-12T00:00:00Z</updated>
          <link rel="enclosure" href="/episode.m4a" type="audio/mp4"/></entry></feed>"#;
        let feed = parse(&base, atom).unwrap();
        assert_eq!(feed.episodes.len(), 1);
        assert_eq!(feed.publisher, "Author");
        assert_eq!(feed.language.as_deref(), Some("en"));
        assert!(parse(&base, br#"<!DOCTYPE rss [<!ENTITY x "x">]><rss><channel><title>&x;</title></channel></rss>"#).is_err());
    }

    #[test]
    fn limits_episode_count_and_xml_nodes() {
        let base = net::url("https://8.8.8.8/feed").unwrap();
        let items: String = (0..300)
            .map(|n| {
                format!("<item><title>Episode {n}</title><enclosure url=\"/{n}.mp3\"/></item>")
            })
            .collect();
        let document = format!("<rss><channel><title>Feed</title>{items}</channel></rss>");
        assert_eq!(
            parse(&base, document.as_bytes()).unwrap().episodes.len(),
            MAX_ENTRIES
        );
        let too_many = format!(
            "<rss><channel><title>Feed</title>{}</channel></rss>",
            "<p/>".repeat(30_001)
        );
        assert!(parse(&base, too_many.as_bytes()).is_err());
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database and HEYA_LISTEN_TEST_DB"]
    async fn synthetic_feed_refresh_keeps_identity_progress_and_subscription() {
        use super::super::store;

        let database = std::env::var("HEYA_LISTEN_TEST_DB").unwrap();
        let url = Url::parse(&database).unwrap();
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(url.path(), "/listen_test");
        let pool = sqlx::PgPool::connect(&database).await.unwrap();
        let empty: bool = sqlx::query_scalar("SELECT to_regclass('service_identity') IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(empty, "use a fresh database");
        crate::db::migrate(&pool).await.unwrap();
        let owner: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO account(username,password_hash) VALUES ('fixture','unused') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let base = net::url("https://8.8.8.8/feed").unwrap();
        let xml = r#"<rss><channel><title>Feed</title><item><guid>stable</guid>
          <title>Pilot</title><enclosure url="/pilot.mp3"/></item></channel></rss>"#;
        let imported = store::save_podcast(
            &pool,
            owner,
            None,
            base.as_str(),
            Some(false),
            parse(&base, xml.as_bytes()).unwrap(),
        )
        .await
        .ok()
        .unwrap();
        let episode: uuid::Uuid =
            sqlx::query_scalar("SELECT id FROM listen_episode WHERE podcast_id=$1")
                .bind(imported.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            store::progress(&pool, owner, imported.id, episode, 32000, false)
                .await
                .is_ok()
        );
        let next = xml.replace("pilot.mp3", "remastered.mp3");
        assert!(
            store::save_podcast(
                &pool,
                owner,
                Some(imported.id),
                base.as_str(),
                None,
                parse(&base, next.as_bytes()).unwrap(),
            )
            .await
            .is_ok()
        );
        let (id, audio, position, subscribed): (uuid::Uuid, String, i64, bool) = sqlx::query_as(
            "SELECT e.id,e.audio_url,e.position_ms,p.subscribed
             FROM listen_episode e JOIN listen_podcast p ON p.id=e.podcast_id WHERE e.podcast_id=$1",
        ).bind(imported.id).fetch_one(&pool).await.unwrap();
        assert_eq!(
            (id, audio.as_str(), position, subscribed),
            (episode, "https://8.8.8.8/remastered.mp3", 32000, false)
        );
        assert!(
            store::remove_podcast(&pool, owner, imported.id)
                .await
                .is_ok()
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM listen_episode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }
}
