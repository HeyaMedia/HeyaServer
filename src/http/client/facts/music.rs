//! Credits, places, labels and relationships of music in the account's library.
use std::collections::{BTreeMap, HashMap, HashSet};

use super::{FactLink, FactList, FactSource, Facts, Session};
use crate::http::ApiError;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

mod family;

const LIMIT: usize = 50;

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct MusicFacts {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    credits: Vec<CreditFacts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    places: Vec<PlaceFacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    covers: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    versions: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    samples: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sampled_by: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remix_of: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remixes: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mashes_up: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mashed_up_in: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    members: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    other_bands: Option<FactList>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct CreditFacts {
    role: String,
    #[serde(flatten)]
    list: FactList,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PlaceFacts {
    role: String,
    places: Vec<FactLink>,
    sources: Vec<FactSource>,
}

fn musicbrainz() -> FactSource {
    FactSource {
        name: "MusicBrainz".into(),
        url: "https://musicbrainz.org/".into(),
        license: "CC0".into(),
    }
}

fn list(mut items: Vec<FactLink>, total: usize, sources: Vec<FactSource>) -> Option<FactList> {
    if items.is_empty() {
        return None;
    }
    let total = total.max(items.len());
    items.sort_by_key(|link| link.item.is_none() && link.held.unwrap_or_default() == 0);
    items.truncate(LIMIT);
    Some(FactList {
        items,
        total,
        sources,
    })
}

#[derive(sqlx::FromRow)]
struct Credit {
    role: String,
    name: String,
    instrument: Option<String>,
    source: String,
    mbid: Option<Uuid>,
    item: Option<Uuid>,
    held: Option<i64>,
}

async fn credits(pool: &PgPool, account: Uuid, ids: &[Uuid]) -> sqlx::Result<Vec<CreditFacts>> {
    let rows = sqlx::query_as::<_, Credit>(concat!(
        "WITH named AS MATERIALIZED (
            SELECT c.role,c.name,c.instrument,c.source,c.musicbrainz_key,c.artist_id,
                   c.entity_id,c.ordinal
            FROM music_contributors c WHERE c.entity_id=ANY($2)
         ), identities AS (
            SELECT DISTINCT role,musicbrainz_key FROM named WHERE musicbrainz_key IS NOT NULL
         ), counts AS (
            SELECT n.role,n.musicbrainz_key,count(DISTINCT e.id) AS held FROM identities n
            JOIN music_contributors x ON x.role=n.role AND x.musicbrainz_key=n.musicbrainz_key
            JOIN entities e ON e.id=x.entity_id AND e.available
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=e.library_id AND a.account_id=$1",
        crate::rights::age_open!("e", "$1"),
        " GROUP BY n.role,n.musicbrainz_key
         ) SELECT c.role,c.name,c.instrument,c.source,c.musicbrainz_key AS mbid,
                  a.id AS item,h.held FROM named c
         LEFT JOIN LATERAL (
             SELECT e.id FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
             JOIN library_access a ON a.library_id=e.library_id AND a.account_id=$1
             WHERE e.id=c.artist_id AND e.available AND e.kind='artist'
               AND NOT EXISTS (SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=e.id
                   AND d.key='musicbrainz' AND c.musicbrainz_key IS NOT NULL
                   AND lower(d.value)<>c.musicbrainz_key::text)",
        crate::rights::age_open!("e", "$1"),
        ") a ON true
         LEFT JOIN counts h ON h.role=c.role AND h.musicbrainz_key=c.musicbrainz_key
         ORDER BY CASE c.source WHEN 'user' THEN 0 WHEN 'local' THEN 1 ELSE 2 END,c.ordinal,c.entity_id"
    ))
    .bind(account)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut groups = BTreeMap::<_, (Vec<FactLink>, HashSet<String>)>::new();
    let mut seen = HashSet::new();
    for row in rows {
        let identity = row.item.or(row.mbid);
        let plain_name = identity.is_none().then(|| row.name.clone());
        let (items, sources) = groups.entry(row.role.clone()).or_default();
        sources.insert(row.source);
        if !seen.insert((
            row.role.clone(),
            identity,
            plain_name,
            row.instrument.clone(),
        )) {
            continue;
        }
        items.push(FactLink {
            name: row.name,
            kind: if row.item.is_some() {
                "artist"
            } else {
                "person"
            },
            item: row.item,
            key: row.mbid.map(|id| format!("{id}:{}", row.role)),
            held: row.held.and_then(|n| u32::try_from(n).ok()),
            note: row.instrument,
            ..Default::default()
        });
    }
    Ok(groups
        .into_iter()
        .filter_map(|(role, (items, sources))| {
            let mut attributed = Vec::new();
            if sources.contains("provider") {
                attributed.push(musicbrainz());
            }
            for (key, name) in [("local", "File tags"), ("user", "Library edits")] {
                if sources.contains(key) {
                    attributed.push(FactSource {
                        name: name.into(),
                        url: String::new(),
                        license: String::new(),
                    });
                }
            }
            list(items, 0, attributed).map(|list| CreditFacts { role, list })
        })
        .collect())
}

async fn places(pool: &PgPool, account: Uuid, ids: &[Uuid]) -> sqlx::Result<Vec<PlaceFacts>> {
    let rows: Vec<(String, Uuid, String, Option<String>, i64)> = sqlx::query_as(concat!(
        "WITH picked AS (SELECT DISTINCT ON (role,place) role,place,name,city FROM music_places
            WHERE entity_id=ANY($2) ORDER BY role,place,entity_id)
         SELECT p.role,p.place,p.name,p.city,h.held FROM picked p
         CROSS JOIN LATERAL (SELECT count(DISTINCT e.id) AS held FROM music_places x
            JOIN entities e ON e.id=x.entity_id AND e.available
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=e.library_id AND a.account_id=$1
            WHERE x.place=p.place",
        crate::rights::age_open!("e", "$1"),
        ") h ORDER BY p.role,p.name,p.place"
    ))
    .bind(account)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (role, id, name, city, held) in rows {
        let group = groups.entry(role).or_default();
        if group.len() < LIMIT {
            group.push(FactLink {
                name,
                kind: "place",
                key: Some(id.to_string()),
                held: u32::try_from(held).ok(),
                note: city,
                ..Default::default()
            });
        }
    }
    Ok(groups
        .into_iter()
        .map(|(role, places)| PlaceFacts {
            role,
            places,
            sources: vec![musicbrainz()],
        })
        .collect())
}

async fn labels(pool: &PgPool, account: Uuid, id: Uuid) -> sqlx::Result<Option<FactList>> {
    let rows: Vec<(Uuid, String, Option<String>, i64)> = sqlx::query_as(concat!(
        "SELECT p.label,p.name,p.catalog_number,h.held FROM music_labels p
         CROSS JOIN LATERAL (SELECT count(*) AS held FROM music_labels x
            JOIN entities e ON e.id=x.album_id AND e.available
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=e.library_id AND a.account_id=$1
            WHERE x.label=p.label",
        crate::rights::age_open!("e", "$1"),
        ") h WHERE p.album_id=$2 ORDER BY p.ordinal,p.label"
    ))
    .bind(account)
    .bind(id)
    .fetch_all(pool)
    .await?;
    let items = rows
        .into_iter()
        .map(|(id, name, catalog_number, held)| FactLink {
            name,
            kind: "label",
            key: Some(id.to_string()),
            held: u32::try_from(held).ok(),
            note: catalog_number,
            ..Default::default()
        })
        .collect();
    Ok(list(items, 0, vec![musicbrainz()]))
}

pub(super) async fn fill(
    mut facts: Facts,
    pool: &PgPool,
    session: &Session,
    id: Uuid,
    kind: &str,
) -> Result<Facts, ApiError> {
    let account = session.user;
    match kind {
        "album" | "track" => {
            let children = if kind == "album" {
                sqlx::query_scalar(concat!(
                    "SELECT t.id FROM entities t WHERE t.parent_id=$2 AND t.kind='track' AND t.available",
                    crate::rights::age_open!("t", "$1"),
                )).bind(account).bind(id).fetch_all(pool).await?
            } else {
                Vec::new()
            };
            let ids: Vec<_> = std::iter::once(id).chain(children).collect();
            (facts.music.credits, facts.music.places, facts.music.labels) = tokio::try_join!(
                credits(pool, account, &ids),
                places(pool, account, &ids),
                labels(pool, account, id),
            )?;
            if kind == "track" && family::fill(&mut facts.music, pool, account, id).await? {
                facts.state = "pending";
                facts.retry_after = Some(3);
            }
        }
        "artist" => memberships(&mut facts, pool, session, id).await?,
        _ => {}
    }
    Ok(facts)
}

async fn memberships(
    facts: &mut Facts,
    pool: &PgPool,
    session: &Session,
    id: Uuid,
) -> Result<(), ApiError> {
    let band = super::super::music_lookup::members_for(pool, session.user, id).await?;
    if band.state == "pending" {
        facts.state = "pending";
        facts.retry_after = Some(3);
    }
    let make = |rows: Vec<super::super::music_lookup::BandArtist>| {
        let mut sources = BTreeMap::new();
        let items = rows
            .into_iter()
            .map(|row| {
                match row.source.as_str() {
                    "musicbrainz" => {
                        sources.insert("musicbrainz", musicbrainz());
                    }
                    "discogs" => {
                        sources.insert(
                            "discogs",
                            FactSource {
                                name: "Discogs".into(),
                                url: "https://www.discogs.com/".into(),
                                license: String::new(),
                            },
                        );
                    }
                    _ => {}
                }
                let dates = match (row.began, row.ended) {
                    (Some(begin), Some(end)) => Some(format!("{begin} – {end}")),
                    (Some(begin), None) => Some(begin),
                    (None, Some(end)) => Some(end),
                    (None, None) => None,
                };
                let instruments = (!row.instruments.is_empty()).then(|| row.instruments.join(", "));
                let notes = dates.into_iter().chain(instruments).collect::<Vec<_>>();
                FactLink {
                    name: row.name,
                    kind: "artist",
                    item: row.owned,
                    note: (!notes.is_empty()).then(|| notes.join(" · ")),
                    ..Default::default()
                }
            })
            .collect();
        list(items, 0, sources.into_values().collect())
    };
    facts.music.members = make(band.members);
    facts.music.other_bands = make(band.groups);
    Ok(())
}
