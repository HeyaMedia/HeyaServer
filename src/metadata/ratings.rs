//! Age ratings by country. A title keeps one rating per country as
//! `certification` rows (`DK:15`), and `content_rating` stays the US one.
//! What a viewer sees comes from [`RATING`] alone.

use super::{checks, documents, writer};
use anyhow::Result;
use heya_metadata_client::api::{Detail, Record, ReleaseEvent};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

/// The server setting with the country of the shown rating.
pub(crate) const SETTING: &str = "rating_country";

/// ISO 3166-1 alpha-2 codes.
const COUNTRIES: &str = "AD AE AF AG AI AL AM AO AQ AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI BJ BL BM BN BO BQ BR BS BT BV BW BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR CU CV CW CX CY CZ DE DJ DK DM DO DZ EC EE EG EH ER ES ET FI FJ FK FM FO FR GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GS GT GU GW GY HK HM HN HR HT HU ID IE IL IM IN IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN KP KR KW KY KZ LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME MF MG MH MK ML MM MN MO MP MQ MR MS MT MU MV MW MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF PG PH PK PL PM PN PR PS PT PW PY QA RE RO RS RU RW SA SB SC SD SE SG SH SI SJ SK SL SM SN SO SR SS ST SV SX SY SZ TC TD TF TG TH TJ TK TL TM TN TO TR TT TV TW TZ UA UG UM US UY UZ VA VC VE VG VI VN VU WF WS YE YT ZA ZM ZW";

pub(crate) fn country(code: &str) -> bool {
    code.len() == 2 && COUNTRIES.split(' ').any(|known| known == code)
}

/// Joins `certification.value` and `certification.country` to the entity `b`.
/// An edit by hand wins, then the country of the setting, then the US. An edit
/// has no country. The setting is read once per statement.
pub(crate) const RATING: &str = " LEFT JOIN LATERAL (
    SELECT CASE WHEN r.manual IS NOT NULL THEN nullif(r.manual,'')
                ELSE coalesce(r.local,r.us) END AS value,
           CASE WHEN r.manual IS NOT NULL THEN NULL
                WHEN r.local IS NOT NULL THEN
                    (SELECT value FROM config WHERE account_id IS NULL AND key='rating_country')
                WHEN r.us IS NOT NULL THEN 'US' END AS country
    FROM (SELECT
        (SELECT value FROM entity_overrides
         WHERE entity_id=b.id AND key='content_rating') AS manual,
        (SELECT substr(d.value,4) FROM entities_details d
         -- Never run for the US, the default.
         WHERE (SELECT value FROM config WHERE account_id IS NULL AND key='rating_country') <> 'US'
           AND d.entity_id=b.id AND d.key='certification' AND d.value LIKE
             (SELECT value FROM config WHERE account_id IS NULL AND key='rating_country')||':%'
         LIMIT 1) AS local,
        (SELECT value FROM entities_details WHERE entity_id=b.id AND key='content_rating'
         ORDER BY ordinal LIMIT 1) AS us
    ) r
) certification ON true";

macro_rules! rated_ids {
    () => {
        "SELECT entity_id FROM entities_details WHERE key='content_rating'
    UNION ALL SELECT entity_id FROM entities_details WHERE key='certification' AND value LIKE
        (SELECT value FROM config WHERE account_id IS NULL AND key='rating_country')||':%'
    UNION ALL SELECT entity_id FROM entity_overrides WHERE key='content_rating' AND value<>''"
    };
}

/// The IDs of the titles that [`RATING`] gives a value. One title can appear
/// more than once.
pub(crate) const RATED_IDS: &str = rated_ids!();

/// Whether [`RATING`] gives the title `b` a value.
pub(crate) const RATED: &str = concat!("b.id IN (", rated_ids!(), ")");

fn rating(text: &str) -> Option<&str> {
    writer::clean(text).filter(|text| text.len() <= 32 && !text.chars().any(char::is_control))
}

/// One rating per country. A film has one per kind of release: the cinema one
/// counts first, then TV and digital, then premieres and discs.
fn by_country(detail: &Detail) -> BTreeMap<&str, &str> {
    let mut ratings = BTreeMap::new();
    match detail {
        Detail::Movie(film) => {
            let rank = |release: &&ReleaseEvent| match release.format {
                Some(3) => 0,
                Some(2) => 1,
                Some(6) => 2,
                Some(4) => 3,
                Some(5) => 4,
                Some(1) => 5,
                _ => 6,
            };
            let mut releases: Vec<_> = film.releases.iter().collect();
            releases.sort_by_key(rank);
            for release in releases {
                if let Some(value) = release.certification.as_deref().and_then(rating) {
                    ratings.entry(release.region.as_str()).or_insert(value);
                }
            }
        }
        Detail::Tv(series) | Detail::Anime(series) => {
            for (region, value) in &series.certifications {
                if let Some(value) = rating(value) {
                    ratings.insert(region.as_str(), value);
                }
            }
        }
        _ => {}
    }
    ratings.retain(|region, _| country(region));
    ratings
}

/// How many voted on a film or show, where the most did. It tells which of a
/// person's titles is the best known.
fn votes(record: &Record) -> Option<(&'static str, String)> {
    matches!(
        record.detail,
        Detail::Movie(_) | Detail::Tv(_) | Detail::Anime(_)
    )
    .then(|| {
        record
            .ratings
            .iter()
            .filter_map(|rating| rating.votes)
            .max()
    })
    .flatten()
    .map(|votes| ("rating_votes", votes.to_string()))
}

/// The detail rows of a record.
pub(super) fn values(record: &Record) -> Vec<(&'static str, String)> {
    let ratings = by_country(&record.detail);
    let us = ratings.get("US").map(|v| ("content_rating", v.to_string()));
    us.into_iter()
        .chain(
            ratings
                .iter()
                .map(|(region, value)| ("certification", format!("{region}:{value}"))),
        )
        .chain(votes(record))
        .collect()
}

/// Titles that were downloaded before the rows of ratings by country and of
/// votes existed get them once, from the saved documents. Nothing is asked from the metadata service. A title
/// without a saved document waits for its normal refresh.
const JOB: &str = "title_rows:1";
const ROUND: i64 = 200;
const PAUSE: Duration = Duration::from_secs(2);
const DONE: Duration = Duration::from_secs(3600);
const FOREVER: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

pub(super) async fn run(pool: &PgPool) {
    loop {
        let wait = match pass(pool).await {
            Ok(true) => PAUSE,
            Ok(false) => DONE,
            Err(error) => {
                tracing::warn!(%error, "could not fill the rows of saved titles");
                DONE
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// One round. False when no title is left.
async fn pass(pool: &PgPool) -> Result<bool> {
    let lock = PgAdvisoryLock::new("heya:metadata:certifications");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(false);
    };
    // New titles sort behind the last one and have their rows already.
    let titles: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT entity_id,document_key FROM entity_metadata
         WHERE kind IN ('movie','series') AND document_key IS NOT NULL
           AND ($1::uuid IS NULL OR entity_id>$1)
         ORDER BY entity_id LIMIT $2",
    )
    .bind(checks::last(pool, JOB).await?)
    .bind(ROUND)
    .fetch_all(pool)
    .await?;
    let mut checked = Vec::with_capacity(titles.len());
    for (id, key) in &titles {
        let record = documents::document(key).await.ok().and_then(|mut edition| {
            let record = edition.get_mut("record").map(Value::take)?;
            serde_json::from_value::<Record>(record).ok()
        });
        let state = match record {
            Some(record) => {
                add(pool, *id, &record).await?;
                "filled"
            }
            None => "no_document",
        };
        checked.push((*id, state.to_owned()));
    }
    checks::save(pool, JOB, &checked, FOREVER).await?;
    Ok(!titles.is_empty())
}

/// Adds the rows of a kind that the title has none of.
async fn add(pool: &PgPool, id: Uuid, record: &Record) -> Result<()> {
    let (keys, rows): (Vec<&str>, Vec<String>) = values(record)
        .into_iter()
        .filter(|(key, _)| matches!(*key, "certification" | "rating_votes"))
        .unzip();
    if rows.is_empty() {
        return Ok(());
    }
    // A download that runs at the same time writes the same rows, so the
    // entity is locked as it is there.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT FROM entities WHERE id=$1 FOR NO KEY UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO entities_details(entity_id,key,ordinal,value)
         SELECT $1,r.key,$2+(row_number() OVER (PARTITION BY r.key ORDER BY r.n)-1)::int,r.value
         FROM unnest($3::text[],$4::text[]) WITH ORDINALITY r(key,value,n)
         WHERE NOT EXISTS (SELECT FROM entities_details d WHERE d.entity_id=$1 AND d.key=r.key)",
    )
    .bind(id)
    .bind(writer::PROVIDER_ORDINAL)
    .bind(keys)
    .bind(rows)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
