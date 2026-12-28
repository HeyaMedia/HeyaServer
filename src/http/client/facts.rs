//! What links a film, a series or an album to others: its soundtracks, prizes,
//! the book behind it, places and its order in a franchise. The page shows
//! without them, and they come beside it. Every link is by the ID of a record,
//! never by a name.
use std::{collections::HashMap, sync::LazyLock};

use axum::{
    Json,
    extract::{Path, State},
};
use heya_metadata_client::api::{Award, FactItem, ItemFacts};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::{Identity, Session, music_lookup::Lazy};
use crate::{
    http::{ApiError, people},
    rights::Age,
};

static FACTS: LazyLock<Lazy<ItemFacts>> = LazyLock::new(Lazy::new);

/// A group without entries is left out.
#[derive(Debug, Default, Serialize, JsonSchema)]
#[schemars(rename = "ItemFacts")]
pub(super) struct Facts {
    /// `ready`, or `pending` when the same request should be sent again.
    state: &'static str,
    /// Seconds to wait before that.
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after: Option<u32>,
    /// Albums with the music of this film or series.
    #[serde(skip_serializing_if = "Option::is_none")]
    soundtracks: Option<FactList>,
    /// Films and series whose music this album has.
    #[serde(skip_serializing_if = "Option::is_none")]
    soundtrack_of: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    awards: Option<FactAwards>,
    /// The book, game, film or other work behind it.
    #[serde(skip_serializing_if = "Option::is_none")]
    based_on: Option<FactList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filmed_in: Option<FactList>,
    /// The places and times that its story plays in.
    #[serde(skip_serializing_if = "Option::is_none")]
    set_in: Option<FactList>,
    /// Its place in each franchise.
    #[serde(skip_serializing_if = "Option::is_none")]
    orders: Option<FactOrders>,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct FactList {
    /// Those in the library first.
    items: Vec<FactLink>,
    total: usize,
    /// Name each beside the group.
    sources: Vec<FactSource>,
}

/// A thing with its way into the library. With `item` it opens that. With
/// `held` it opens the list of what it leads to, by `key`. Else it is text.
#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct FactLink {
    name: String,
    /// `movie`, `series`, `person`, `artist`, `album`, `song`, `label`,
    /// `company`, `place`, `time`, `collection`, `book`, `comic`, `game` or
    /// `other`.
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    item: Option<Uuid>,
    /// Names it in a list of the library.
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    /// How many items of the library it leads to.
    #[serde(skip_serializing_if = "Option::is_none")]
    held: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    year: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    /// Who made it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    people: Vec<FactLink>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct FactSource {
    name: String,
    url: String,
    license: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct FactAwards {
    won: u32,
    /// Those that it won are among them.
    nominated: u32,
    /// The best known kind that it won.
    #[serde(skip_serializing_if = "Option::is_none")]
    best: Option<BestAward>,
    /// The newest first, at most 100.
    list: Vec<FactAward>,
    sources: Vec<FactSource>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct BestAward {
    /// A fixed word to translate: `oscar`, `palme_dor`, `golden_lion`,
    /// `golden_bear`, `emmy`, `golden_globe`, `bafta`, `grammy`,
    /// `screen_actors_guild`, `cesar`, `annie`, `saturn`, `hugo` or `peabody`.
    key: String,
    won: u32,
}

#[derive(Debug, Serialize, JsonSchema)]
struct FactAward {
    /// With its category, such as `Academy Award for Best Picture`.
    name: String,
    /// Its kind, one of the words in `best`.
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    won: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    year: Option<i32>,
    /// The title that a person had it for.
    #[serde(rename = "for", skip_serializing_if = "Option::is_none")]
    of: Option<FactLink>,
    /// The people who had it for this title.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    with: Vec<FactLink>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct FactOrders {
    items: Vec<FactOrder>,
    sources: Vec<FactSource>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct FactOrder {
    franchise: FactLink,
    #[serde(skip_serializing_if = "Option::is_none")]
    position: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous: Option<FactLink>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<FactLink>,
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Facts>, ApiError> {
    let (record, lookups) = known(&pool, session.user, session.rights.age, id).await?;
    answer(&session, &pool, record, lookups).await
}

pub(super) async fn person(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Facts>, ApiError> {
    let id = people::kept(&pool, id).await?;
    let record = people::record_of(&pool, session.user, id).await?;
    let lookups = people::language(&pool, session.user, id).await?.is_some();
    answer(&session, &pool, record, lookups).await
}

async fn answer(
    session: &Session,
    pool: &PgPool,
    record: Option<Uuid>,
    lookups: bool,
) -> Result<Json<Facts>, ApiError> {
    let found = match record {
        Some(record) => {
            FACTS
                .get(record, lookups, move |client| async move {
                    client.facts(record).await
                })
                .await?
        }
        None => Some(Default::default()),
    };
    let Some(found) = found else {
        return Ok(Json(Facts {
            state: "pending",
            retry_after: Some(3),
            ..Default::default()
        }));
    };
    let library = Library::of(pool, session.user, session.rights.age, &found).await?;
    let list = |items: &[FactItem]| library.list(items, "soundtracks", &found);
    let wikidata = |items: &[FactItem]| library.list(items, "wikidata", &found);
    Ok(Json(Facts {
        state: "ready",
        soundtracks: list(&found.soundtracks),
        soundtrack_of: list(&found.soundtrack_of),
        awards: library.awards(&found),
        based_on: wikidata(&found.based_on),
        filmed_in: wikidata(&found.filmed_in),
        set_in: wikidata(&found.set_in),
        ..Default::default()
    }))
}

/// The record of an item that the account can open, and whether its library
/// allows lookups.
async fn known(
    pool: &PgPool,
    user: Uuid,
    age: Age,
    id: Uuid,
) -> Result<(Option<Uuid>, bool), ApiError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT m.provider_entity_key,EXISTS(SELECT FROM libraries_config c
             WHERE c.library_id=l.id AND c.library_path_id IS NULL
               AND c.key='metadata_lookups' AND c.value='true')
         FROM entities e
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
         LEFT JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
         WHERE e.id=$2 AND e.available{}",
        age.condition("e")
    )))
    .bind(user)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(super::hidden)
}

/// The library's item of each record. None for one that is there, but not for
/// the age of this account.
struct Library(HashMap<Uuid, Option<Uuid>>);

impl Library {
    async fn of(pool: &PgPool, user: Uuid, age: Age, facts: &ItemFacts) -> sqlx::Result<Self> {
        let prizes = facts.awards.iter().flat_map(|awards| &awards.list);
        let items = [
            &facts.soundtracks,
            &facts.soundtrack_of,
            &facts.based_on,
            &facts.filmed_in,
            &facts.set_in,
        ];
        let items = items
            .into_iter()
            .flatten()
            .chain(prizes.flat_map(|award| award.people.iter().chain(&award.work)));
        let mut records: Vec<Uuid> = items
            .flat_map(|item| item.people.iter().chain([item]))
            .filter_map(|item| item.id)
            .collect();
        records.sort();
        records.dedup();
        if records.is_empty() {
            return Ok(Self(HashMap::new()));
        }
        let rows: Vec<(Uuid, Uuid, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT m.provider_entity_key,e.id,(true{}) FROM entity_metadata m
             JOIN entities e ON e.id=m.entity_id AND e.available
             JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
             JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
             WHERE m.provider_entity_key=ANY($2) AND m.match_state='ready'
             UNION ALL
             SELECT w.record,p.id,true FROM unnest($2::uuid[]) w(record)
             JOIN people p ON p.external_keys @> ARRAY['provider:person:'||w.record]
             WHERE (SELECT true FROM credits c JOIN entities e ON e.id=c.entity_id AND e.available
               JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
               JOIN library_access g ON g.library_id=l.id AND g.account_id=$1
               WHERE c.person_id=p.id{} LIMIT 1)
             ORDER BY 2",
            age.condition("e"),
            age.condition("e")
        )))
        .bind(user)
        .bind(records)
        .fetch_all(pool)
        .await?;
        Ok(Self::from(rows))
    }

    fn from(rows: Vec<(Uuid, Uuid, bool)>) -> Self {
        let mut items = HashMap::new();
        for (record, item, open) in rows {
            let known: &mut Option<Uuid> = items.entry(record).or_default();
            *known = known.or(open.then_some(item));
        }
        Self(items)
    }

    /// None when not even its name shows.
    fn link(&self, item: &FactItem) -> Option<FactLink> {
        let own = item.id.and_then(|id| self.0.get(&id));
        if own.is_some_and(Option::is_none) {
            return None;
        }
        Some(FactLink {
            name: item.title.clone(),
            kind: match item.kind.as_str() {
                "movie" => "movie",
                "show" => "series",
                "album" => "album",
                "artist" => "artist",
                "person" => "person",
                "book" => "book",
                "comic" => "comic",
                "game" => "game",
                "place" => "place",
                "time" => "time",
                _ => "other",
            },
            item: own.copied().flatten(),
            year: item
                .date
                .as_deref()
                .and_then(|date| date.get(..4)?.parse().ok()),
            people: item.people.iter().filter_map(|p| self.link(p)).collect(),
            ..Default::default()
        })
    }

    fn list(&self, items: &[FactItem], facts: &str, all: &ItemFacts) -> Option<FactList> {
        let mut links: Vec<_> = items.iter().filter_map(|item| self.link(item)).collect();
        if links.is_empty() {
            return None;
        }
        links.sort_by_key(|link| link.item.is_none());
        let total = links.len();
        links.truncate(50);
        Some(FactList {
            items: links,
            total,
            sources: sources(all, facts),
        })
    }

    fn awards(&self, all: &ItemFacts) -> Option<FactAwards> {
        let awards = all.awards.as_ref()?;
        let best = KINDS.iter().find_map(|key| {
            let one = |award: &&Award| award.won && award.family.as_deref() == Some(key);
            let won = awards.list.iter().filter(one).count() as u32;
            (won > 0).then(|| BestAward {
                key: (*key).into(),
                won,
            })
        });
        Some(FactAwards {
            won: awards.won,
            nominated: awards.nominated,
            best,
            list: awards
                .list
                .iter()
                .map(|award| FactAward {
                    name: award.name.clone(),
                    key: award.family.clone(),
                    won: award.won,
                    year: award.year,
                    of: award.work.as_ref().and_then(|work| self.link(work)),
                    with: award.people.iter().filter_map(|p| self.link(p)).collect(),
                })
                .collect(),
            sources: sources(all, "wikidata"),
        })
    }
}

/// The kinds of prize, the best known first.
const KINDS: [&str; 14] = [
    "oscar",
    "palme_dor",
    "golden_lion",
    "golden_bear",
    "emmy",
    "golden_globe",
    "bafta",
    "grammy",
    "screen_actors_guild",
    "cesar",
    "annie",
    "saturn",
    "hugo",
    "peabody",
];

fn sources(all: &ItemFacts, facts: &str) -> Vec<FactSource> {
    let of = all.sources.iter().filter(|source| source.facts == facts);
    of.map(|source| FactSource {
        name: source.name.clone(),
        url: source.url.clone(),
        license: source.license.clone(),
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use heya_metadata_client::api;

    #[test]
    fn owned_ones_come_first_and_one_for_older_people_not_at_all() {
        let id = Uuid::from_u128;
        let film = |n: u128, title: &str| FactItem {
            id: Some(id(n)),
            kind: "show".into(),
            title: title.into(),
            date: Some("2020-01-02".into()),
            ..Default::default()
        };
        let all = ItemFacts {
            soundtrack_of: vec![film(1, "Not Here"), film(2, "Here"), film(3, "For Adults")],
            sources: vec![api::FactSource {
                facts: "soundtracks".into(),
                name: "MusicBrainz".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        // Two copies, of which the account may open the second.
        let library = Library::from(vec![
            (id(2), id(20), false),
            (id(2), id(21), true),
            (id(3), id(30), false),
        ]);
        let list = library
            .list(&all.soundtrack_of, "soundtracks", &all)
            .unwrap();
        let names: Vec<_> = list
            .items
            .iter()
            .map(|link| (&*link.name, link.item))
            .collect();
        assert_eq!(names, [("Here", Some(id(21))), ("Not Here", None)]);
        assert_eq!((list.total, list.items[0].year), (2, Some(2020)));
        assert_eq!(list.items[0].kind, "series");
        assert_eq!(list.sources[0].name, "MusicBrainz");
        assert!(library.list(&[], "soundtracks", &all).is_none());
    }

    #[test]
    fn the_best_known_prize_counts_only_what_was_won() {
        let prize = |family: &str, won| Award {
            name: "A Prize".into(),
            family: Some(family.into()),
            won,
            ..Default::default()
        };
        let all = ItemFacts {
            awards: Some(api::Awards {
                won: 3,
                nominated: 4,
                list: vec![
                    prize("saturn", true),
                    prize("bafta", true),
                    prize("oscar", false),
                    prize("bafta", true),
                ],
            }),
            ..Default::default()
        };
        let found = Library::from(Vec::new()).awards(&all).unwrap();
        let best = found.best.unwrap();
        assert_eq!((&*best.key, best.won), ("bafta", 2));
        assert_eq!(found.list.len(), 4);
    }
}
