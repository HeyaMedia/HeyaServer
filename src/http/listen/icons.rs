//! The logo of a station in the public directory. When the listed picture is
//! missing or broken, the icon that the station's home page names takes its place.
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, Weak},
};

use reqwest::Url;
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::net;

/// Icons below this many pixels are for browser tabs and make no logo.
const SMALLEST: usize = 48;
/// How large the icon for a phone's home screen is when the page does not say.
const TOUCH: usize = 180;
const PREFIX: &str = "station:";

static PAGES: Semaphore = Semaphore::const_new(4);
type Gate = tokio::sync::Mutex<()>;
/// One reading at a time for each home page.
static GATES: LazyLock<Mutex<HashMap<String, Weak<Gate>>>> = LazyLock::new(Default::default);

/// What the server notes for the logo of a station, `station:` and its ID.
pub(in crate::http) fn station(source: &str) -> Option<Uuid> {
    Uuid::parse_str(source.strip_prefix(PREFIX)?).ok()
}

/// The address of the listed picture and that of the home page.
pub(in crate::http) async fn addresses(
    pool: &PgPool,
    station: Uuid,
) -> Option<(Option<String>, Option<String>)> {
    sqlx::query_as("SELECT image_url,homepage FROM radio_catalog WHERE id=$1")
        .bind(station)
        .fetch_optional(pool)
        .await
        .ok()?
}

/// The picture of the icon that a home page names.
pub(in crate::http) async fn icon(pool: &PgPool, homepage: &str) -> Option<Vec<u8>> {
    let gate = {
        let mut gates = GATES.lock().unwrap_or_else(|e| e.into_inner());
        gates.retain(|_, gate| gate.strong_count() > 0);
        let gate = gates
            .get(homepage)
            .and_then(Weak::upgrade)
            .unwrap_or_default();
        gates.insert(homepage.to_owned(), Arc::downgrade(&gate));
        gate
    };
    let address = {
        let _turn = gate.lock().await;
        match known(pool, homepage).await? {
            Some(address) => address,
            None => look(pool, homepage).await?,
        }
    }?;
    let data = net::icon(&address).await?;
    let size = imagesize::blob_size(&data).ok()?;
    (size.width.max(size.height) >= SMALLEST).then_some(data)
}

/// The kept answer for a page, which may be that it has no icon.
#[allow(clippy::option_option)]
async fn known(pool: &PgPool, homepage: &str) -> Option<Option<Option<String>>> {
    sqlx::query_scalar("SELECT image_url FROM radio_icons WHERE homepage=$1 AND due_at>now()")
        .bind(homepage)
        .fetch_optional(pool)
        .await
        .ok()
}

#[allow(clippy::option_option)]
async fn look(pool: &PgPool, homepage: &str) -> Option<Option<String>> {
    let _slot = PAGES.acquire().await.ok()?;
    let (address, days) = match net::page(homepage).await {
        Ok((base, page)) => (named(&String::from_utf8_lossy(&page), &base), 30),
        // The page says nothing that lasts.
        Err(net::Error::Unreachable | net::Error::Refused) => (None, 1),
        Err(_) => (None, 30),
    };
    let address = address.map(String::from);
    sqlx::query(
        "INSERT INTO radio_icons(homepage,image_url,due_at)
         VALUES ($1,$2,now()+make_interval(days=>$3))
         ON CONFLICT(homepage) DO UPDATE SET image_url=excluded.image_url,due_at=excluded.due_at",
    )
    .bind(homepage)
    .bind(&address)
    .bind(days)
    .execute(pool)
    .await
    .ok()?;
    Some(address)
}

/// The largest icon that the links of a page name.
fn named(page: &str, base: &Url) -> Option<Url> {
    // Changing ASCII letters keeps every position.
    let lower = page.to_ascii_lowercase();
    let mut best: Option<(usize, Url)> = None;
    let mut at = 0;
    while let Some(found) = lower[at..].find("<link") {
        at += found + "<link".len();
        let (attributes, end) = attributes(page, at);
        at = end;
        let value = |name: &str| {
            let found = attributes.iter().find(|(key, _)| key == name);
            found.map_or("", |(_, value)| value.as_str())
        };
        let rel = value("rel").to_ascii_lowercase();
        let touch = rel
            .split_whitespace()
            .any(|word| word.starts_with("apple-touch-icon"));
        if !touch && !rel.split_whitespace().any(|word| word == "icon") {
            continue;
        }
        let size = value("sizes")
            .split_whitespace()
            .filter_map(|size| size.split(['x', 'X']).next()?.parse().ok())
            .max()
            .unwrap_or(if touch { TOUCH } else { SMALLEST });
        let href = value("href").trim().replace("&amp;", "&");
        let Some(mut address) = base.join(&href).ok().filter(|_| !href.is_empty()) else {
            continue;
        };
        address.set_fragment(None);
        // Drawings are not read, like in every other place for pictures.
        let drawing = value("type").contains("svg") || address.path().ends_with(".svg");
        if size >= SMALLEST
            && !drawing
            && net::stream(address.as_str()).is_ok()
            && best.as_ref().is_none_or(|(most, _)| size > *most)
        {
            best = Some((size, address));
        }
    }
    best.map(|(_, address)| address)
}

/// The attributes of the tag whose name ends at `at`, and where the tag ends.
fn attributes(page: &str, mut at: usize) -> (Vec<(String, String)>, usize) {
    let mut found = Vec::new();
    loop {
        let rest = &page[at..];
        let start = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        at += rest.len() - start.len();
        if start.is_empty() || start.starts_with('>') {
            return (found, at);
        }
        let end = |text: &str, stop: fn(char) -> bool| text.find(stop).unwrap_or(text.len());
        // A stray sign counts as a name, so that every round goes on.
        let name = end(start, |c| c.is_whitespace() || matches!(c, '=' | '>' | '/'))
            .max(start.chars().next().map_or(0, char::len_utf8));
        let key = start[..name].to_ascii_lowercase();
        at += name;
        let after = page[at..].trim_start();
        let Some(value) = after.strip_prefix('=').map(str::trim_start) else {
            found.push((key, String::new()));
            continue;
        };
        at = page.len() - value.len();
        let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
        let text = if let Some(quote) = quote {
            let inner = &value[1..];
            let length = inner.find(quote).unwrap_or(inner.len());
            at += (length + 2).min(value.len());
            &inner[..length]
        } else {
            let length = end(value, |c| c.is_whitespace() || c == '>');
            at += length;
            &value[..length]
        };
        found.push((key, text.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(page: &str) -> Option<String> {
        let base = Url::parse("https://radio.example.com/live/").unwrap();
        named(page, &base).map(String::from)
    }

    #[test]
    fn the_largest_icon_of_a_page_is_its_logo() {
        let page = r#"<HTML><head><link rel="stylesheet" href="/a.css">
            <link rel="icon" sizes="16x16 32x32" href="/small.png">
            <LINK HREF='/big.png?a=1&amp;b=2' sizes=192x192 REL='shortcut icon' />
            <link rel=apple-touch-icon href=touch.png>"#;
        let big = "https://radio.example.com/big.png?a=1&b=2";
        assert_eq!(found(page).as_deref(), Some(big));
        let touch = r#"<link rel="icon" href="/favicon.ico"><link rel="apple-touch-icon" href="touch.png">"#;
        let expected = "https://radio.example.com/live/touch.png";
        assert_eq!(found(touch).as_deref(), Some(expected));
    }

    #[test]
    fn small_icons_drawings_and_private_hosts_are_no_logo() {
        for link in [
            r#"rel="icon" sizes="16x16" href="/a.png""#,
            r#"rel="icon" type="image/svg+xml" href="/a""#,
            r#"rel="icon" href="/a.svg""#,
            r#"rel="mask-icon" href="/a.png""#,
            r#"rel="icon" href="http://192.168.1.1/a.png""#,
            r#"rel="icon" href="data:image/png;base64,AAAA""#,
            r#"rel="icon" href="""#,
            r#"rel="icon""#,
        ] {
            assert_eq!(found(&format!("<link {link}>")), None, "{link}");
        }
    }

    #[test]
    fn a_page_that_breaks_off_is_read_to_its_end() {
        for page in [
            "<link",
            "<link rel",
            "<link rel=",
            "<link rel=\"icon",
            "<link = é/",
            "<link rel='é",
        ] {
            assert_eq!(found(page), None, "{page}");
        }
    }

    #[test]
    fn only_a_station_id_names_a_logo() {
        let id = Uuid::from_u128(7);
        assert_eq!(station(&format!("station:{id}")), Some(id));
        assert_eq!(station("station:https://radio.example.com/"), None);
        assert_eq!(station("https://radio.example.com/a.png"), None);
    }
}
