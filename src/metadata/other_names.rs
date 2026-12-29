//! Names of songs, albums and artists in another script than their title, so that
//! a Japanese song is found by its English and romaji names.
//!
//! A record does not hold them. They are asked for once per matched item whose
//! title is not in Latin letters, and again when its record changes. An item
//! without a record takes those of a matched one with the same title and artist.
//! Kana and Hangul are also spelled out for search. Such a spelling is a guess
//! and is never shown.
use anyhow::Result;
use heya_metadata_client::{
    Client,
    api::{NameSource, OtherName, Script, script},
};
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use uuid::Uuid;

const BATCH: i64 = 500;
/// How many rounds without work pass between two looks at unmatched items.
const UNMATCHED_EVERY: u32 = 6;

/// A song or album whose title is not in Latin letters. The index
/// `entities_foreign_titles` has the same condition.
macro_rules! foreign {
    () => {
        "e.kind IN ('track','album') AND e.available
           AND e.display_title ~ '[^\\u0001-\\u024f\\u2000-\\u206f]'"
    };
}

/// An artist of that sort. There are few of them, and the index has no artists.
macro_rules! foreign_artist {
    () => {
        "e.kind='artist' AND e.available
           AND e.display_title ~ '[^\\u0001-\\u024f\\u2000-\\u206f]'"
    };
}

/// The items of a condition whose names are due.
macro_rules! due {
    ($those:expr) => {
        concat!(
            "SELECT e.id,m.provider_entity_key,e.display_title
             FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
             WHERE ",
            $those,
            " AND m.provider_entity_key IS NOT NULL
               AND m.names_for IS DISTINCT FROM m.provider_entity_key
             ORDER BY e.id LIMIT $1"
        )
    };
}

/// A stored name: the name, its language and its source.
type Name = (String, Option<String>, String);
/// A name that may be shown, and its language.
type Shown = (String, Option<String>);

pub async fn run(pool: &PgPool, client: &Client) {
    let (mut failed, mut idle) = (0, 0);
    loop {
        let wait = match step(pool, client).await {
            Ok(true) => {
                failed = 0;
                1
            }
            Ok(false) => {
                failed = 0;
                if idle % UNMATCHED_EVERY == 0
                    && let Err(error) = unmatched(pool).await
                {
                    tracing::warn!(%error, "could not name unmatched songs");
                }
                idle += 1;
                300
            }
            Err(error) => {
                tracing::warn!(%error, "could not read names in other scripts");
                failed += 1;
                // The service may just be restarting, or be older than this
                // question.
                if failed < 5 { 60 } else { 900 }
            }
        };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// Ask for the names of the next items. False when none are due.
async fn step(pool: &PgPool, client: &Client) -> Result<bool> {
    let mut items: Vec<(Uuid, Uuid, String)> = sqlx::query_as(due!(foreign!()))
        .bind(BATCH)
        .fetch_all(pool)
        .await?;
    if items.is_empty() {
        items = sqlx::query_as(due!(foreign_artist!()))
            .bind(BATCH)
            .fetch_all(pool)
            .await?;
    }
    if items.is_empty() {
        return Ok(false);
    }
    let mut keys: Vec<Uuid> = items.iter().map(|item| item.1).collect();
    keys.sort_unstable();
    keys.dedup();
    let found: HashMap<Uuid, Vec<OtherName>> = client
        .other_names(keys)
        .await?
        .into_iter()
        .map(|item| (item.id, item.names))
        .collect();
    let stored = stored(pool, items.iter().map(|item| item.0).collect()).await?;
    for (id, key, title) in &items {
        let names = found.get(key).map(Vec::as_slice).unwrap_or_default();
        let old = stored.get(id).map(Vec::as_slice).unwrap_or_default();
        let new = with_sounds(title, names.iter().filter_map(kept).collect());
        if old != new {
            write(pool, *id, Some(*key), old, &new).await?;
        }
    }
    let (ids, keys): (Vec<_>, Vec<_>) = items.iter().map(|item| (item.0, item.1)).unzip();
    // Another match may have come meanwhile. That one is still due.
    sqlx::query(
        "UPDATE entity_metadata m SET names_for=w.key
         FROM unnest($1::uuid[],$2::uuid[]) w(id,key)
         WHERE m.entity_id=w.id AND m.provider_entity_key=w.key",
    )
    .bind(ids)
    .bind(keys)
    .execute(pool)
    .await?;
    Ok(true)
}

fn kept(name: &OtherName) -> Option<Name> {
    let source = match name.source {
        NameSource::Release => "release",
        NameSource::Alias => "alias",
        NameSource::Store => "store",
        NameSource::Hint => "hint",
        NameSource::Other => return None,
    };
    let text = name.name.trim();
    (!text.is_empty()).then(|| (text.to_owned(), name.language.clone(), source.to_owned()))
}

async fn stored(pool: &PgPool, ids: Vec<Uuid>) -> sqlx::Result<HashMap<Uuid, Vec<Name>>> {
    let rows: Vec<(Uuid, String, Option<String>, String)> = sqlx::query_as(
        "SELECT entity_id,name,language,source FROM entity_fields WHERE field_type='name' AND entity_id=ANY($1)
         ORDER BY entity_id,position",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut names: HashMap<Uuid, Vec<Name>> = HashMap::new();
    for (id, name, language, source) in rows {
        names.entry(id).or_default().push((name, language, source));
    }
    Ok(names)
}

/// Replace the names of an item, unless its match changed meanwhile.
async fn write(
    pool: &PgPool,
    id: Uuid,
    key: Option<Uuid>,
    old: &[Name],
    new: &[Name],
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // A publication takes the item before its record too.
    sqlx::query("SELECT FROM entities WHERE id=$1 FOR NO KEY UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let same: bool = sqlx::query_scalar(
        "SELECT (SELECT provider_entity_key FROM entity_metadata WHERE entity_id=$1)
             IS NOT DISTINCT FROM $2",
    )
    .bind(id)
    .bind(key)
    .fetch_one(&mut *tx)
    .await?;
    if !same {
        return Ok(());
    }
    sqlx::query("DELETE FROM entity_fields WHERE field_type='name' AND entity_id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let names: Vec<&str> = new.iter().map(|name| name.0.as_str()).collect();
    let languages: Vec<Option<&str>> = new.iter().map(|name| name.1.as_deref()).collect();
    let sources: Vec<&str> = new.iter().map(|name| name.2.as_str()).collect();
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,position,name,language,source)
         SELECT 'name',$1,n.position,n.name,n.language,n.source
         FROM unnest($2::text[],$3::text[],$4::text[])
              WITH ORDINALITY n(name,language,source,position)",
    )
    .bind(id)
    .bind(&names)
    .bind(languages)
    .bind(sources)
    .execute(&mut *tx)
    .await?;
    // The names stand together in the search text, in their order.
    let before: Vec<&str> = old.iter().map(|name| name.0.as_str()).collect();
    sqlx::query(
        "UPDATE entities SET changed_at=now(),search_terms=btrim(
             replace(search_terms,heya_search_fold($2),'')||' '||heya_search_fold($3))
         WHERE id=$1",
    )
    .bind(id)
    .bind(before.join(" "))
    .bind(names.join(" "))
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Songs, albums and artists without a record: names of the same one in another folder,
/// or else how the title sounds. Those that lost their record lose its names.
async fn unmatched(pool: &PgPool) -> Result<()> {
    let items: Vec<(Uuid, String)> = sqlx::query_as(concat!(
        // A title can be in Latin letters by now, and its old names go.
        "SELECT o.id,o.display_title FROM (
             SELECT e.id,e.display_title FROM entities e WHERE ",
        foreign!(),
        " UNION SELECT e.id,e.display_title FROM entities e WHERE ",
        foreign_artist!(),
        " UNION SELECT e.id,e.display_title FROM entities e
             WHERE e.id IN (SELECT entity_id FROM entity_fields WHERE field_type='name')
         ) o LEFT JOIN entity_metadata m ON m.entity_id=o.id
         WHERE m.provider_entity_key IS NULL ORDER BY o.id"
    ))
    .fetch_all(pool)
    .await?;
    for items in items.chunks(BATCH as usize) {
        let ids: Vec<Uuid> = items.iter().map(|item| item.0).collect();
        let same: HashMap<Uuid, Uuid> = sqlx::query_as(
            "SELECT DISTINCT ON (e.id) e.id,s.id FROM entities e
             JOIN entities p ON p.id=e.parent_id
             JOIN entities a ON a.id=CASE e.kind WHEN 'track' THEN p.parent_id ELSE p.id END
             JOIN entities s ON s.kind=e.kind AND s.available AND s.id<>e.id
              AND heya_search_squashed(s.search_title)=heya_search_squashed(e.search_title)
             JOIN entity_metadata m ON m.entity_id=s.id AND m.provider_entity_key IS NOT NULL
             JOIN entities q ON q.id=s.parent_id
             JOIN entities b ON b.id=CASE s.kind WHEN 'track' THEN q.parent_id ELSE q.id END
              AND b.search_title=a.search_title
             WHERE e.id=ANY($1) AND EXISTS (SELECT FROM entity_fields n
                 WHERE n.field_type='name' AND n.entity_id=s.id AND n.source<>'sound')
             ORDER BY e.id,s.id",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        let others = stored(pool, same.values().copied().collect()).await?;
        let stored = stored(pool, ids).await?;
        for (id, title) in items {
            let new = match same.get(id).and_then(|other| others.get(other)) {
                Some(names) => names.clone(),
                None => with_sounds(title, Vec::new()),
            };
            let old = stored.get(id).map(Vec::as_slice).unwrap_or_default();
            if old != new {
                write(pool, *id, None, old, &new).await?;
            }
        }
    }
    Ok(())
}

/// Add how the title and the names sound, where their signs alone tell.
fn with_sounds(title: &str, mut names: Vec<Name>) -> Vec<Name> {
    let mut seen: HashSet<String> = names.iter().map(|name| name.0.to_lowercase()).collect();
    let sounds: Vec<String> = std::iter::once(title)
        .chain(names.iter().map(|name| name.0.as_str()))
        .flat_map(sounds)
        .filter(|sound| seen.insert(sound.to_lowercase()))
        .take(8)
        .collect();
    names.extend(
        sounds
            .into_iter()
            .map(|sound| (sound, None, "sound".to_owned())),
    );
    names
}

/// Kana and Hangul in Latin letters, in the ways that people type them. Chinese
/// characters have many readings, so a text with one of them has none here.
fn sounds(text: &str) -> Vec<String> {
    let kana = |c: char| matches!(c, 'ぁ'..='ゖ' | 'ァ'..='ヺ');
    let hangul = |c: char| ('가'..='힣').contains(&c);
    let chinese = |c: char| matches!(c, '々' | '〆' | '\u{3400}'..='\u{9fff}');
    if text.len() > 500 || text.contains(chinese) || !text.contains(|c| kana(c) || hangul(c)) {
        return Vec::new();
    }
    let text = spelled_hangul(text);
    let long = crate::http::kana_spelled(&text);
    // Many leave out the mark of a long vowel: hebi, not hebii.
    let short = crate::http::kana_spelled(&text.replace('ー', ""));
    let mut found = vec![long.trim().to_owned()];
    if short.trim() != found[0] {
        found.push(short.trim().to_owned());
    }
    found
}

/// Hangul as the revised romanization writes each sign. The sounds that change
/// where two syllables meet stay as they are written.
fn spelled_hangul(text: &str) -> String {
    const FIRST: [&str; 19] = [
        "g", "kk", "n", "d", "tt", "r", "m", "b", "pp", "s", "ss", "", "j", "jj", "ch", "k", "t",
        "p", "h",
    ];
    const VOWEL: [&str; 21] = [
        "a", "ae", "ya", "yae", "eo", "e", "yeo", "ye", "o", "wa", "wae", "oe", "yo", "u", "wo",
        "we", "wi", "yu", "eu", "ui", "i",
    ];
    const LAST: [&str; 28] = [
        "", "k", "k", "k", "n", "n", "n", "t", "l", "k", "m", "l", "l", "l", "p", "l", "m", "p",
        "p", "t", "t", "ng", "t", "t", "k", "t", "p", "t",
    ];
    // The same endings before a syllable that begins with a vowel.
    const CARRIED: [&str; 28] = [
        "", "g", "kk", "ks", "n", "nj", "n", "d", "r", "lg", "lm", "lb", "ls", "lt", "lp", "r",
        "m", "b", "ps", "s", "ss", "ng", "j", "ch", "k", "t", "p", "",
    ];
    let syllable = |c: char| {
        let n = (c as usize).checked_sub('가' as usize)?;
        (n < 11_172).then_some((n / 588, n % 588 / 28, n % 28))
    };
    let mut out = String::with_capacity(text.len());
    let mut signs = text.chars().peekable();
    while let Some(c) = signs.next() {
        let Some((first, vowel, last)) = syllable(c) else {
            out.push(c);
            continue;
        };
        let carried = signs
            .peek()
            .and_then(|next| syllable(*next))
            .is_some_and(|next| next.0 == 11);
        out.push_str(FIRST[first]);
        out.push_str(VOWEL[vowel]);
        out.push_str(if carried { CARRIED[last] } else { LAST[last] });
    }
    out
}

/// Whether a title is in another script than the Latin one.
pub fn is_foreign(title: &str) -> bool {
    script(title).is_some_and(|script| script != Script::Latin)
}

/// The names to show beside these titles. Titles in the script of the language
/// that the library has its metadata in need none.
pub async fn known_as(
    pool: &PgPool,
    titles: Vec<(Uuid, String)>,
) -> sqlx::Result<Vec<(Uuid, String)>> {
    if titles.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(Uuid, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT n.entity_id,n.name,n.language,m.language FROM (SELECT * FROM entity_fields WHERE field_type='name') n
         LEFT JOIN entity_metadata m ON m.entity_id=n.entity_id
         WHERE n.entity_id=ANY($1) AND n.source IN ('release','alias','store')
         ORDER BY n.entity_id,n.position",
    )
    .bind(titles.iter().map(|title| title.0).collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    let mut names: HashMap<Uuid, (Option<String>, Vec<Shown>)> = HashMap::new();
    for (id, name, language, wanted) in rows {
        let item = names.entry(id).or_insert((wanted, Vec::new()));
        item.1.push((name, language));
    }
    Ok(titles
        .into_iter()
        .filter_map(|(id, title)| {
            let (wanted, names) = names.remove(&id)?;
            let name = choose(&title, wanted.as_deref().unwrap_or("en"), &names)?;
            Some((id, name.to_owned()))
        })
        .collect())
}

/// The name in the wanted language, or else the best one in Latin letters.
fn choose<'a>(title: &str, wanted: &str, names: &'a [Shown]) -> Option<&'a str> {
    let base = |tag: &str| tag.split('-').next().unwrap_or_default().to_lowercase();
    let wanted = base(wanted);
    let own = match wanted.as_str() {
        "ja" | "zh" => Script::Chinese,
        "ko" => Script::Hangul,
        "el" => Script::Greek,
        "he" => Script::Hebrew,
        "ar" | "fa" | "ur" => Script::Arabic,
        "be" | "bg" | "kk" | "mk" | "ru" | "sr" | "uk" => Script::Cyrillic,
        "bn" | "hi" | "hy" | "ka" | "kn" | "ml" | "mr" | "ne" | "pa" | "ta" | "te" | "th" => {
            Script::Other
        }
        _ => Script::Latin,
    };
    if script(title) == Some(own) {
        return None;
    }
    let of = |wanted: Script| {
        names
            .iter()
            .filter(move |(name, _)| script(name) == Some(wanted))
    };
    of(own)
        .find(|(_, language)| language.as_deref().is_some_and(|tag| base(tag) == wanted))
        .or_else(|| of(own).next().filter(|_| own != Script::Latin))
        .or_else(|| of(Script::Latin).next())
        .map(|(name, _)| name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kana_and_hangul_are_spelled_out() {
        assert_eq!(
            sounds("ヘビーローテーション"),
            ["hebiirooteeshon", "hebiroteshon"]
        );
        assert_eq!(sounds("さくら・ラブ"), ["sakura rabu"]);
        assert_eq!(sounds("사랑을 했다 (LOVE)"), ["sarangeul haetda (LOVE)"]);
        // Nobody can tell how these are read from the signs alone.
        assert!(sounds("恋するフォーチュンクッキー").is_empty());
        assert!(sounds("Heavy Rotation").is_empty());
    }

    #[test]
    fn a_name_is_shown_in_the_language_of_the_library_or_in_latin_letters() {
        let names = [
            ("Rinne".to_owned(), Some("ja".to_owned())),
            ("Reincarnation".to_owned(), Some("en".to_owned())),
        ];
        assert_eq!(choose("輪廻", "en-US", &names), Some("Reincarnation"));
        assert_eq!(choose("輪廻", "de-DE", &names), Some("Rinne"));
        assert_eq!(choose("輪廻", "ru-RU", &names), Some("Rinne"));
        assert_eq!(choose("輪廻", "ja-JP", &names), None);
        assert_eq!(choose("Rinne", "en-US", &names), None);
        assert!(is_foreign("輪廻") && !is_foreign("Rinne") && !is_foreign("1999"));
    }
}
