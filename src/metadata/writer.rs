//! Project provider editions and local overrides onto searchable catalog rows.
use super::{Tx, documents};
use crate::keys::{Key, Scope};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, NaiveDate};
use heya_metadata_client::api::{Detail, Explicit, Link, Rating, Record};
use serde_json::Value;
use sqlx::PgConnection;
use std::collections::HashSet;
use uuid::Uuid;

// Catalog publication writes scanner evidence below this range.
pub const PROVIDER_ORDINAL: i32 = 10_000;
// NFO plots, genres and ratings start here. They are a fallback, shown only
// while the item has no downloaded value of the same key.
pub const NFO_ORDINAL: i32 = 5_000;

/// Call in the transaction that writes downloaded details.
pub async fn drop_superseded_nfo(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM entity_fields n WHERE n.field_type='detail' AND n.entity_id=ANY($1) AND n.ordinal>=$2 AND n.ordinal<$3
           AND EXISTS (SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=n.entity_id AND d.key=n.key
                       AND d.ordinal>=$3)",
    )
    .bind(ids)
    .bind(NFO_ORDINAL)
    .bind(PROVIDER_ORDINAL)
    .execute(conn)
    .await?;
    Ok(())
}

pub fn clean(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && !value.contains('\0')).then_some(value)
}

fn scale(rating: &Rating) -> Option<f32> {
    let value = 100.0 * rating.value / rating.scale;
    (rating.scale > 0.0 && (0.0..=100.0).contains(&value)).then_some(value as f32)
}

fn imdb(rating: &Rating) -> bool {
    matches!(
        rating.system.to_ascii_lowercase().as_str(),
        "imdb" | "internet movie database"
    ) || rating.source.eq_ignore_ascii_case("imdb")
}

fn date(value: &str) -> Option<NaiveDate> {
    let day = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    (1..=9999).contains(&day.year()).then_some(day)
}

/// What a record says of an item besides its names.
#[derive(Default)]
struct Facts {
    year: Option<i32>,
    release_date: Option<NaiveDate>,
    rating: Option<f32>,
    critic_rating: Option<f32>,
    audience_rating: Option<f32>,
}

/// Write the names of an item, and the facts of a record in the same update.
/// Without facts the item is left alone unless its names change.
async fn title(
    conn: &mut PgConnection,
    id: Uuid,
    provider: Option<&str>,
    aliases: &[String],
    facts: Option<Facts>,
) -> sqlx::Result<()> {
    let write_facts = facts.is_some();
    let facts = facts.unwrap_or_default();
    sqlx::query(
        "WITH chosen AS (
            SELECT e.id, e.title, coalesce(o.value,
                   CASE WHEN e.kind='episode' AND $2::text ~* '^(episode|épisode|folge|episodio|エピソード|第)[[:space:]]*[0-9０-９]+[話集]?$'
                          AND e.title !~* '^episode [0-9]+$' AND btrim(e.title)<>''
                        THEN e.title
                        WHEN e.kind='season' AND heya_season_repeats($2,parent.display_title)
                        THEN e.title ELSE $2 END, e.title) AS display,
                   coalesce(creator.display_title,parent.display_title) AS creator,
                   extract(year FROM parent.release_date)::integer AS album_year,
                   ordering.value AS ordering, original.value AS original,
                   (SELECT string_agg(n.name,' ' ORDER BY n.position) FROM entity_fields n
                    WHERE n.field_type='name' AND n.entity_id=e.id) AS others
            FROM entities e LEFT JOIN entity_fields o ON o.field_type='edit' AND o.entity_id=e.id AND o.key='title'
            LEFT JOIN entity_fields ordering ON ordering.field_type='edit' AND ordering.entity_id=e.id AND ordering.key='sort_title'
            LEFT JOIN entity_fields original ON original.field_type='edit' AND original.entity_id=e.id AND original.key='original_title'
            LEFT JOIN entities parent ON parent.id=e.parent_id
            LEFT JOIN entities creator ON creator.id=parent.parent_id WHERE e.id=$1
         ), projection AS (
            SELECT id,display,album_year,
                   coalesce(nullif(heya_search_fold(ordering),''),heya_search_fold(display)) AS sort,
                   heya_search_fold(concat_ws(' ',display,title,creator,original,$3::text,others)) AS search
            FROM chosen
         ) UPDATE entities e SET display_title=p.display,sort_title=p.sort,search_terms=p.search,
            -- Tags of music name the year of the edition at hand. The first
            -- release counts, unless a person set the year. No song came out
            -- after its album. A later year than that of the tags proves nothing.
            year=CASE WHEN e.kind IN ('album','track') AND $4 IS NOT NULL AND NOT EXISTS (
                     SELECT FROM entity_fields y WHERE y.field_type='edit' AND y.entity_id=e.id AND y.key='year')
                 THEN least(e.year,$4,CASE WHEN e.kind='track' THEN p.album_year END)
                 ELSE coalesce(e.year,$4) END,
            release_date=CASE WHEN $9 THEN $5 ELSE e.release_date END,
            rating=CASE WHEN $9 THEN $6 ELSE e.rating END,
            critic_rating=CASE WHEN $9 THEN $7 ELSE e.critic_rating END,
            audience_rating=CASE WHEN $9 THEN $8 ELSE e.audience_rating END,
            changed_at=now()
         FROM projection p WHERE e.id=p.id AND ($9 OR (e.display_title,e.sort_title,e.search_terms)
            IS DISTINCT FROM (p.display,p.sort,p.search))",
    )
    .bind(id)
    .bind(provider.and_then(clean).filter(|title| title.len() <= 500))
    .bind(aliases.iter().filter_map(|alias| clean(alias)).take(100).collect::<Vec<_>>().join(" "))
    .bind(facts.year)
    .bind(facts.release_date)
    .bind(facts.rating)
    .bind(facts.critic_rating)
    .bind(facts.audience_rating)
    .bind(write_facts)
    .execute(conn)
    .await?;
    Ok(())
}

async fn details(tx: &mut Tx<'_>, id: Uuid, values: Vec<(&str, String)>) -> Result<()> {
    let mut ordinals = std::collections::BTreeMap::new();
    let (mut keys, mut positions, mut rows) = (Vec::new(), Vec::new(), Vec::new());
    for (name, value) in values {
        let key = Key::lookup(Scope::Entity, name)?;
        if key.parse(&value).is_err() {
            continue;
        }
        let ordinal = ordinals.entry(name).or_insert(PROVIDER_ORDINAL);
        keys.push(name);
        positions.push(*ordinal);
        rows.push(value);
        *ordinal += 1;
    }
    // Only what differs is written: most refreshes bring the same values. Two
    // statements, because the trigger that spells genres deletes rows of the
    // item, which one statement that deletes too may not.
    const WANT: &str = "SELECT d.key,d.ordinal,d.value
        FROM unnest($2::text[],$3::int[],$4::text[]) d(key,ordinal,value)
        WHERE NOT EXISTS (SELECT FROM entity_fields local WHERE local.field_type='detail' AND local.entity_id=$1
            AND local.key=d.key AND local.ordinal<$5
            AND ((d.key IN ('genre','country','studio') AND local.value=d.value)
              OR d.key IN ('publisher','language','rating_imdb','overview','original_title')))";
    for sql in [
        format!(
            "DELETE FROM entity_fields s WHERE s.field_type='detail' AND s.entity_id=$1 AND s.ordinal>=$6
             AND NOT EXISTS (SELECT FROM ({WANT}) w WHERE w.key=s.key AND w.ordinal=s.ordinal
                 AND w.value=s.value)"
        ),
        format!(
            "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             SELECT 'detail',$1,w.key,w.ordinal,w.value FROM ({WANT}) w
             WHERE w.ordinal>=$6 AND NOT EXISTS (SELECT FROM entity_fields s
                 WHERE s.field_type='detail' AND s.entity_id=$1 AND s.key=w.key AND s.ordinal=w.ordinal)"
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(&keys)
            .bind(&positions)
            .bind(&rows)
            .bind(NFO_ORDINAL)
            .bind(PROVIDER_ORDINAL)
            .execute(&mut **tx)
            .await?;
    }
    drop_superseded_nfo(tx, &[id]).await?;
    // Hand edits stay in front of what was written.
    super::apply_edits(tx, &[id]).await?;
    Ok(())
}

fn facet_values<'a>(
    key: &'static str,
    values: impl Iterator<Item = &'a str>,
) -> impl Iterator<Item = (&'static str, String)> {
    let mut seen = HashSet::new();
    values
        .filter_map(clean)
        .filter(|value| !value.chars().any(char::is_control))
        .filter(move |value| seen.insert(value.to_lowercase()))
        .map(move |value| (key, value.to_owned()))
}

/// Keywords of a video record, as they are stored.
pub(super) fn keywords<'a>(
    values: impl Iterator<Item = &'a str>,
) -> impl Iterator<Item = (&'static str, String)> {
    facet_values("keyword", values)
        .filter(|(_, value)| value.len() <= 2500)
        .take(200)
}

/// MusicBrainz marks names such as "[unknown]" with a label that stands among
/// the genres.
pub fn is_genre(name: &str) -> bool {
    !["special purpose", "special purpose artist"]
        .iter()
        .any(|label| name.trim().eq_ignore_ascii_case(label))
}

pub async fn apply(
    tx: &mut Tx<'_>,
    id: Uuid,
    record: &Record,
    artwork: Vec<(&'static str, String)>,
    links: &[Link],
) -> Result<()> {
    // The original title goes first. A popular series has more aliases than
    // the search index keeps.
    let mut aliases: Vec<_> = record.original_title.clone().into_iter().collect();
    aliases.extend(record.aliases.iter().cloned());
    let rating = record.ratings.iter().filter(|r| imdb(r)).find_map(scale);
    let audience = record
        .ratings
        .iter()
        .find(|r| r.system.eq_ignore_ascii_case("audience"))
        .and_then(scale)
        .or(rating);
    let critic = record
        .ratings
        .iter()
        .find(|r| r.system.eq_ignore_ascii_case("critic"))
        .and_then(scale);
    let release_date = record.date.as_deref().and_then(date);
    let year = record
        .date
        .as_deref()
        .and_then(|value| value.get(..4))
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|year| (1..=9999).contains(year));
    let facts = Facts {
        year,
        release_date,
        rating: rating.or_else(|| record.ratings.iter().find_map(scale)),
        critic_rating: critic,
        audience_rating: audience,
    };
    title(tx, id, Some(&record.title), &aliases, Some(facts)).await?;

    let mut values = artwork;
    for (key, value) in [
        ("overview", record.overview.as_deref()),
        ("original_title", record.original_title.as_deref()),
    ] {
        if let Some(value) = value.and_then(clean) {
            values.push((key, value.to_owned()));
        }
    }
    let countries = match &record.detail {
        Detail::Movie(film) => film.countries.as_slice(),
        Detail::Tv(series) | Detail::Anime(series) => series.countries.as_slice(),
        _ => &[],
    };
    values.extend(facet_values(
        "country",
        countries.iter().map(String::as_str),
    ));
    values.extend(facet_values(
        "studio",
        links
            .iter()
            .filter(|link| link.relation == "studio")
            .map(|link| link.title.as_str()),
    ));
    let mut genres = HashSet::new();
    values.extend(
        record
            .genres
            .iter()
            .filter(|g| is_genre(g) && genres.insert(g.to_lowercase()))
            .take(100)
            .cloned()
            .map(|genre| ("genre", genre)),
    );
    for name in [
        "tmdb",
        "imdb",
        "tvdb",
        "tvmaze",
        "anidb",
        "musicbrainz",
        "apple",
        "isbn",
        "openlibrary",
        "asin",
    ] {
        values.extend(record.ids.get(name).cloned().map(|v| (name, v)));
    }
    if let Detail::Recording(_) = &record.detail
        && let Some(hint) = &record.lyrics
        && !hint.instrumental
        && hint.id.parse::<u64>().is_ok_and(|id| id > 0)
    {
        values.push(("lrclib", hint.id.clone()));
    }
    if let Some(value) = rating {
        values.push(("rating_imdb", (value / 10.0).to_string()));
    }
    match &record.detail {
        Detail::Movie(film) => {
            values.extend(keywords(film.keywords.iter().map(String::as_str)));
            values.extend(film.tagline.clone().map(|v| ("tagline", v)));
            values.extend(film.original_language.clone().map(|v| ("language", v)));
        }
        Detail::Tv(series) | Detail::Anime(series) => {
            sqlx::query("UPDATE entity_specs SET status=$2 WHERE kind='series' AND id=$1")
                .bind(id)
                .bind(&series.status)
                .execute(&mut **tx)
                .await?;
            values.extend(keywords(series.keywords.iter().map(String::as_str)));
            values.extend(series.original_language.clone().map(|v| ("language", v)));
            values.extend(
                series
                    .broadcast
                    .as_ref()
                    .and_then(|b| b.network.clone().or_else(|| b.web_channel.clone()))
                    .map(|v| ("network", v)),
            );
        }
        Detail::ReleaseGroup(album) => {
            sqlx::query(
                "UPDATE entity_specs SET release_type=coalesce($2,release_type) WHERE kind='album' AND id=$1",
            )
            .bind(id)
            .bind(&album.primary_type)
            .execute(&mut **tx)
            .await?;
        }
        // A kind set by hand or taken from a release group stays.
        Detail::Release(release) => {
            sqlx::query(
                "UPDATE entity_specs SET release_type=coalesce(release_type,$2) WHERE kind='album' AND id=$1",
            )
            .bind(id)
            .bind(&release.primary_type)
            .execute(&mut **tx)
            .await?;
        }
        // Compared with the length of the song's file.
        Detail::Recording(song) => {
            let marked = song.explicit == Some(Explicit::Explicit);
            super::explicit::set(&mut **tx, &[id], &[id][..usize::from(marked)], "record").await?;
            values.extend(
                song.duration_ms
                    .filter(|&ms| ms > 0)
                    .map(|ms| ("record_length_ms", ms.to_string())),
            );
            values.extend(
                song.disambiguation
                    .as_deref()
                    .and_then(clean)
                    .map(|text| ("record_version", text.to_owned())),
            );
        }
        Detail::Book(book) | Detail::Audiobook(book) => {
            values.extend(book.language.clone().map(|v| ("language", v)));
            values.extend(book.publisher.clone().map(|v| ("publisher", v)));
        }
        _ => {}
    }
    values.extend(super::ratings::values(record));
    details(tx, id, values).await
}

pub(super) async fn clear(tx: &mut Tx<'_>, id: Uuid) -> Result<()> {
    title(tx, id, None, &[], Some(Facts::default())).await?;
    details(tx, id, Vec::new()).await
}

pub async fn set_title(conn: &mut PgConnection, id: Uuid, value: Option<&str>) -> Result<bool> {
    let value = value
        .map(|input| {
            let value = clean(input).context("empty title")?;
            ensure!(
                value.chars().count() <= 256 && !value.chars().any(char::is_control),
                "invalid title"
            );
            Ok::<_, anyhow::Error>(value)
        })
        .transpose()?;
    if !lock_entity(conn, id).await? {
        return Ok(false);
    }
    let changed = if let Some(value) = value {
        sqlx::query(
            "INSERT INTO entity_fields(field_type,entity_id,key,value) VALUES('edit',$1,'title',$2)
            ON CONFLICT (entity_id,key) WHERE field_type='edit' DO UPDATE SET value=excluded.value
            WHERE entity_fields.value IS DISTINCT FROM excluded.value",
        )
        .bind(id)
        .bind(value)
        .execute(&mut *conn)
        .await?
        .rows_affected()
            != 0
    } else {
        sqlx::query(
            "DELETE FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key='title'",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?
        .rows_affected()
            != 0
    };
    if changed {
        crate::library::look_again(conn, id).await?;
        refresh_title(conn, id).await?;
    }
    Ok(changed)
}

/// Compute the display title, sort title and search terms again.
pub(super) async fn refresh_title(conn: &mut PgConnection, id: Uuid) -> Result<()> {
    let key = sqlx::query_scalar::<_, Option<String>>(
        "SELECT document_key FROM entity_metadata WHERE entity_id=$1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let document = match key {
        Some(key) => documents::document(&key).await?,
        None => Value::Null,
    };
    let record = &document["record"];
    let aliases: Vec<_> = std::iter::once(&record["original_title"])
        .chain(record["aliases"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    title(conn, id, record["title"].as_str(), &aliases, None).await?;
    Ok(())
}

async fn lock_entity(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT e.id FROM entities e JOIN libraries l ON l.id=e.library_id
         WHERE e.id=$1 AND e.available AND l.removed_at IS NULL FOR UPDATE OF e",
    )
    .bind(id)
    .fetch_optional(conn)
    .await
    .map(|row| row.is_some())
}

pub async fn replace_overrides(pool: &sqlx::PgPool, id: Uuid, fields: Value) -> Result<()> {
    let fields = fields.as_object().context("expected a JSON object")?;
    let mut values = Vec::new();
    let mut title_value = None;
    for (name, value) in fields {
        if value.is_null() {
            continue;
        }
        if name == "title" {
            title_value = Some(value.as_str().context("title must be text")?);
            continue;
        }
        let value = match name.as_str() {
            "year" => value
                .as_i64()
                .filter(|year| (1..=9999).contains(year))
                .context("year must be an integer from 1 to 9999")?
                .to_string(),
            "summary" | "overview" => value
                .as_str()
                .and_then(clean)
                .filter(|text| text.len() <= 16_384)
                .context("invalid description")?
                .to_owned(),
            _ => anyhow::bail!("unsupported metadata override field"),
        };
        values.push((name, value));
    }
    let mut tx = pool.begin().await?;
    ensure!(lock_entity(&mut tx, id).await?, "unknown local entity");
    set_title(&mut tx, id, title_value).await?;
    let year = values
        .iter()
        .find(|(name, _)| name.as_str() == "year")
        .map(|(_, value)| value.as_str());
    sqlx::query(
        "UPDATE entities SET changed_at=now() WHERE id=$1 AND $2::text IS DISTINCT FROM (
            SELECT value FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key='year'
        )",
    )
    .bind(id)
    .bind(year)
    .execute(&mut *tx)
    .await?;
    super::set_edit(&mut tx, id, "year", year).await?;
    // The page writes `overview`. The other name is from before it.
    sqlx::query(
        "DELETE FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key='summary'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let overview = values
        .iter()
        .find(|(name, _)| matches!(name.as_str(), "summary" | "overview"))
        .map(|(_, value)| value.as_str());
    super::set_edit(&mut tx, id, "overview", overview).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_label_of_the_provider_is_no_genre() {
        assert!(!super::is_genre("Special Purpose Artist"));
        assert!(super::is_genre("Spoken Word"));
    }
}
