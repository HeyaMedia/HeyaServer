//! Translate scanner identities into published season slots without changing file ownership.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use heya_metadata_client::api::{Link, SeasonRange};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    plan::{episode_key, season_key},
    project,
};
use crate::http::{CatalogEntity, notify_catalog_batch};

type Slot = (i32, i32);
type Binding = (Uuid, String, Uuid);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Destination {
    slot: Slot,
    episode: Option<Uuid>,
    season: Option<Uuid>,
    /// Where TVDB has the episode.
    tvdb: Option<Slot>,
}

// Duplicate evidence is fine. Never choose between incompatible placements by arrival order.
fn claim<K: Ord, V: Copy + Eq>(map: &mut BTreeMap<K, Option<V>>, key: K, value: V) {
    map.entry(key)
        .and_modify(|saved| {
            if *saved != Some(value) {
                *saved = None;
            }
        })
        .or_insert(Some(value));
}

/// One way to read the numbers in the file names of a show: the place that each
/// of them means.
type Reading = BTreeMap<String, Option<Slot>>;

/// The order that is shown, and the ways to read a file's number in it.
#[derive(Default)]
struct Shown {
    places: BTreeMap<Slot, Option<Destination>>,
    /// By TVDB, by the shown order, by one season without end, by the scene and
    /// by AniDB.
    readings: [Reading; 5],
    /// The place of a TVDB ID.
    ids: BTreeMap<String, Option<Slot>>,
}

fn slot(link: &Link, scheme: &str) -> Option<Slot> {
    let mut places = link.placements.iter().filter(|p| p.scheme == scheme);
    let place = places.next()?;
    if places.next().is_some() {
        return None;
    }
    Some((place.season, place.episode.parse().ok()?))
}

fn index(series: &str, links: &[Link], ranges: &[SeasonRange]) -> Shown {
    // The service can count a show as anime that the library has among its
    // series, and the other way round. The places are the same.
    let is = |link: &Link, kinds: [&str; 2]| {
        link.target
            .as_ref()
            .is_some_and(|t| kinds.contains(&t.kind.as_str()))
    };
    let mut shown = Shown::default();
    let mut seasons = BTreeMap::new();
    for link in links
        .iter()
        .filter(|l| l.source.as_deref() == Some("thexem") && l.relation == "season")
    {
        if let (Some(n), Some(id)) = (link.position, link.entity_id)
            && n > 0
            && !id.is_nil()
            && is(link, ["season", "anime_season"])
        {
            claim(&mut seasons, n, id);
        }
    }
    let key = |(season, number): Slot| episode_key(&season_key(series, Some(season)), number);
    // Only the canonical absolute number spans all seasons. Other providers
    // can restart their absolute numbering with each new season.
    let absolute = |shown: &mut Shown, position: i32, slot: Slot| {
        let bare = episode_key(&season_key(series, None), position);
        for reading in &mut shown.readings {
            claim(reading, bare.clone(), slot);
        }
        claim(&mut shown.readings[2], key((1, position)), slot);
    };
    // An episode without a TVDB number counts at its provider's number, as the
    // service takes it, unless TVDB has another episode there. A provider with
    // a single season counts through the seasons of TVDB.
    let stated: BTreeSet<Slot> = links.iter().filter_map(|l| slot(l, "tvdb")).collect();
    let several = links
        .iter()
        .any(|l| l.relation == "placement" && l.medium.is_some_and(|season| season > 1));
    let own = |link: &Link| {
        let place = (link.medium?, link.position?);
        (several && !stated.contains(&place)).then_some(place)
    };
    for link in links.iter().filter(|l| l.relation == "placement") {
        if !is(link, ["episode", "anime_episode"]) {
            continue;
        }
        let Some(place) = slot(link, "thexem").filter(|slot| slot.0 > 0 && slot.1 > 0) else {
            continue;
        };
        let Some(&season) = seasons.get(&place.0) else {
            continue;
        };
        let tvdb = slot(link, "tvdb")
            .or_else(|| own(link))
            .filter(|slot| slot.0 >= 0 && slot.1 >= 0);
        let target = Destination {
            slot: place,
            episode: link.entity_id.filter(|id| !id.is_nil()),
            season,
            tvdb,
        };
        claim(&mut shown.places, place, target);
        claim(&mut shown.readings[1], key(place), place);
        for (reading, source) in [
            (0, tvdb),
            (3, slot(link, "scene")),
            (4, slot(link, "anidb")),
        ] {
            if let Some(source) = source.filter(|source| source.1 > 0) {
                claim(&mut shown.readings[reading], key(source), place);
            }
        }
        if let Some(id) = link.external_ids.get("tvdb") {
            claim(&mut shown.ids, id.clone(), place);
        }
        if ranges.is_empty()
            && let Some(position) = link
                .placements
                .iter()
                .find(|p| p.scheme == "thexem")
                .and_then(|p| p.absolute.as_deref()?.parse().ok())
                .filter(|n| *n > 0)
        {
            absolute(&mut shown, position, place);
        }
    }
    // A series can publish its definitive ranges before each episode page exists.
    // Use those boundaries even when the episode has no provider UUID yet.
    let mut next = 1;
    for (offset, range) in ranges.iter().enumerate() {
        if range.season != offset as i32 + 1
            || range.first_episode != next
            || !(next..=10_000).contains(&range.last_episode)
        {
            return Shown::default();
        }
        let season = range
            .entity_id
            .filter(|id| !id.is_nil())
            .or_else(|| seasons.get(&range.season).copied().flatten());
        for position in range.first_episode..=range.last_episode {
            let place = (range.season, position - range.first_episode + 1);
            shown.places.entry(place).or_insert(Some(Destination {
                slot: place,
                episode: None,
                season,
                tvdb: None,
            }));
            claim(&mut shown.readings[1], key(place), place);
            absolute(&mut shown, position, place);
        }
        next = range.last_episode + 1;
    }
    shown
}

impl Shown {
    /// The place of each file key. One reading counts for all files of a show:
    /// the first that knows every number that any of them knows, or the one that
    /// more TVDB IDs of the files bear out. Without such a reading, a number
    /// counts that means the same in all of them.
    fn read(&self, keys: &[&str], stated: &[(&str, Slot)]) -> BTreeMap<String, Destination> {
        let means = |reading: &Reading, key: &str| reading.get(key).copied().flatten();
        let known: Vec<&str> = keys
            .iter()
            .copied()
            .filter(|key| self.readings.iter().any(|r| r.contains_key(*key)))
            .collect();
        let mut best: Option<(usize, &Reading)> = None;
        for reading in &self.readings {
            if !known.iter().all(|key| means(reading, key).is_some()) {
                continue;
            }
            let agreed = stated
                .iter()
                .filter(|(key, slot)| means(reading, key) == Some(*slot))
                .count();
            if best.is_none_or(|(most, _)| agreed > most) {
                best = Some((agreed, reading));
            }
        }
        known
            .into_iter()
            .filter_map(|key| {
                let place = match best {
                    Some((_, reading)) => means(reading, key)?,
                    None => {
                        let mut found = self.readings.iter().filter_map(|r| r.get(key));
                        let first = (*found.next()?)?;
                        found.all(|other| *other == Some(first)).then_some(first)?
                    }
                };
                Some((key.to_owned(), self.places.get(&place).copied().flatten()?))
            })
            .collect()
    }
}

// Absolute positions that the metadata service verified against the provider's
// own seasons.
fn published(anime: bool, links: &[Link]) -> BTreeMap<i32, Option<Destination>> {
    let season_kind = if anime { "anime_season" } else { "season" };
    let episode_kind = if anime { "anime_episode" } else { "episode" };
    let mut seasons = BTreeMap::new();
    for link in links.iter().filter(|l| l.relation == "season") {
        if let (Some(n), Some(id)) = (link.position, link.entity_id)
            && n > 0
            && !id.is_nil()
            && link.target.as_ref().is_some_and(|t| t.kind == season_kind)
        {
            claim(&mut seasons, n, id);
        }
    }
    let mut positions = BTreeMap::new();
    for link in links.iter().filter(|l| l.relation == "placement") {
        if !link.target.as_ref().is_some_and(|t| t.kind == episode_kind) {
            continue;
        }
        for p in &link.placements {
            if p.scheme == "heya_absolute"
                && let Ok(n) = p.episode.parse::<i32>()
                && let Some(absolute) = p.absolute.as_deref().and_then(|a| a.parse().ok())
                && let Some(&season) = seasons.get(&p.season)
            {
                let target = Destination {
                    slot: (p.season, n),
                    episode: link.entity_id.filter(|id| !id.is_nil()),
                    season,
                    tvdb: None,
                };
                claim(&mut positions, absolute, target);
            }
        }
    }
    positions
}

/// Episodes in season 1 of an anime series, or of that season, whose files
/// give only an absolute number.
pub async fn absolute_only(conn: &mut PgConnection, scope: Uuid) -> sqlx::Result<BTreeSet<Uuid>> {
    let files: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT e.id,f.path FROM entities s
         JOIN entity_specs n ON n.kind='season' AND n.id=s.id AND n.season_number=1
         JOIN entity_specs tv ON tv.kind='series' AND tv.id=s.parent_id AND tv.anime
         JOIN entities e ON e.parent_id=s.id JOIN entity_specs t ON t.kind='episode' AND t.id=e.id
         JOIN entity_files ef ON ef.entity_id=e.id
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status<>'missing'
         WHERE (s.id=$1 OR s.parent_id=$1) AND t.absolute_number=t.episode_number",
    )
    .bind(scope)
    .fetch_all(conn)
    .await?;
    // One file that names the season is enough to keep its slot.
    let mut episodes = BTreeMap::new();
    for (id, path) in files {
        *episodes.entry(id).or_insert(true) &= crate::library::parse::absolute_only(&path);
    }
    Ok(episodes
        .into_iter()
        .filter_map(|(id, only)| only.then_some(id))
        .collect())
}

#[derive(sqlx::FromRow)]
struct Local {
    id: Uuid,
    parent_id: Uuid,
    entity_key: String,
    title: String,
    season: i32,
    number: i32,
    absolute: Option<i32>,
    tvdb_season: Option<i32>,
    tvdb_number: Option<i32>,
    /// TVDB IDs that the NFOs of its files give.
    stated: Vec<String>,
    protected: bool,
}

fn event(id: Uuid, parent: Uuid, kind: &str) -> CatalogEntity {
    CatalogEntity {
        id,
        parent_id: Some(parent),
        kind: kind.to_owned(),
    }
}

/// The caller has locked the verified series and its library after all remote reads.
pub async fn place_episodes(
    conn: &mut PgConnection,
    series: Uuid,
    links: &[Link],
    ranges: &[SeasonRange],
) -> Result<Vec<Binding>> {
    let (library, title, key, anime, ordered, by_files): (Uuid, String, String, bool, bool, bool) =
        sqlx::query_as(
            "SELECT e.library_id,e.display_title,e.entity_key,s.anime,s.episode_order IS NOT NULL,
                s.order_choice IS NOT NULL
             FROM entities e JOIN entity_specs s ON s.kind='series' AND s.id=e.id WHERE e.id=$1",
        )
        .bind(series)
        .fetch_one(&mut *conn)
        .await?;
    let shown = index(&key, links, ranges);
    let positions = published(anime, links);
    let none = shown.places.is_empty() && positions.is_empty();
    // Numbers without an order: the service has taken the order back.
    let withdrawn = none && links.iter().any(|link| slot(link, "tvdb").is_some());
    let back = ordered && (by_files || withdrawn);
    if !back && (by_files || none) {
        return Ok(Vec::new());
    }
    let bare = if positions.is_empty() {
        BTreeSet::new()
    } else {
        absolute_only(&mut *conn, series).await?
    };
    let episodes: Vec<Local> = sqlx::query_as(
        "SELECT e.id,e.parent_id,e.entity_key,e.title,s.season_number AS season,t.episode_number AS number,t.absolute_number AS absolute,
            t.tvdb_season,t.tvdb_number,
            CASE WHEN $2 THEN ARRAY(SELECT DISTINCT d.value FROM entity_files ef
                JOIN library_files n ON n.primary_file_id=ef.file_id AND n.class='sidecar'
                    AND n.status<>'missing'
                JOIN file_details k ON k.file_id=n.id AND k.key='nfo_kind'
                    AND k.ordinal=0 AND k.value='episodedetails'
                JOIN file_details d ON d.file_id=n.id AND d.key='nfo_tvdb' AND d.ordinal=0
                WHERE ef.entity_id=e.id) ELSE '{}' END AS stated,
            (sm.season_order IS NOT NULL OR sm.review_choice_key IS NOT NULL OR sm.dismissed_fingerprint IS NOT NULL
             OR m.review_choice_key IS NOT NULL OR m.dismissed_fingerprint IS NOT NULL
             OR coalesce(m.match_state NOT IN ('ready','no_match'),false)) AS protected
         FROM entities p JOIN entity_specs s ON s.kind='season' AND s.id=p.id JOIN entities e ON e.parent_id=p.id
         JOIN entity_specs t ON t.kind='episode' AND t.id=e.id LEFT JOIN entity_metadata sm ON sm.entity_id=p.id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE p.parent_id=$1 AND e.available ORDER BY e.id FOR UPDATE OF e",
    ).bind(series).bind(!shown.ids.is_empty()).fetch_all(&mut *conn).await?;
    if back {
        let Some(moves) = filed(&key, &episodes, links, ranges) else {
            tracing::warn!(%series, title, "the numbers of the files are not known any more");
            return Ok(Vec::new());
        };
        // The files have the shown numbers. The series keeps its mark, by
        // which a scan, the markers and the missing list treat it.
        if !by_files
            && moves
                .iter()
                .all(|(local, target)| (local.season, local.number) == target.slot)
        {
            return Ok(Vec::new());
        }
        let show = Show {
            library,
            series,
            key: &key,
        };
        return show.arrange(conn, moves, None).await;
    }
    let keys: Vec<&str> = episodes.iter().map(|e| e.entity_key.as_str()).collect();
    let stated: Vec<(&str, Slot)> = episodes
        .iter()
        .flat_map(|e| e.stated.iter().map(|id| (e.entity_key.as_str(), id)))
        .filter_map(|(key, id)| Some((key, shown.ids.get(id).copied().flatten()?)))
        .collect();
    let slots = shown.read(&keys, &stated);
    let mut occupied = BTreeSet::new();
    let mut moves = Vec::new();
    for local in &episodes {
        let dest = slots
            .get(&local.entity_key)
            .copied()
            .or_else(|| {
                local
                    .absolute
                    .filter(|_| bare.contains(&local.id))
                    .and_then(|n| positions.get(&n).copied().flatten())
            })
            .filter(|_| !local.protected);
        let slot = dest.map_or((local.season, local.number), |d| d.slot);
        if !occupied.insert(slot) {
            // Mixed source orders must never collapse two local files into one episode.
            tracing::info!(%series, title, season = slot.0, number = slot.1, "two episodes on one place");
            return Ok(Vec::new());
        }
        if let Some(target) = dest {
            moves.push((local, target));
        }
    }
    if moves.is_empty() {
        return Ok(Vec::new());
    }
    // A position that keeps its slot is not another episode order.
    let changes = moves
        .iter()
        .any(|(local, target)| (local.season, local.number) != target.slot);
    let order = (!shown.places.is_empty() || changes || ordered).then_some("thexem");
    let show = Show {
        library,
        series,
        key: &key,
    };
    show.arrange(conn, moves, order).await
}

/// The place of every moved episode by the number in its file. `None` if one of
/// them is not among the numbers of the show, or two would share a place.
fn filed<'a>(
    series: &str,
    episodes: &'a [Local],
    links: &[Link],
    ranges: &[SeasonRange],
) -> Option<Vec<(&'a Local, Destination)>> {
    let mut slots: BTreeSet<Slot> = links
        .iter()
        .flat_map(|link| &link.placements)
        .filter_map(|place| Some((place.season, place.episode.parse().ok()?)))
        .chain(episodes.iter().map(|e| (e.season, e.number)))
        .chain(
            episodes
                .iter()
                .filter_map(|e| e.tvdb_season.zip(e.tvdb_number)),
        )
        .collect();
    let last = ranges.last().map_or(0, |range| range.last_episode);
    slots.extend((1..=last.min(10_000)).map(|n| (1, n)));
    let mut keys: BTreeMap<String, Slot> = slots
        .into_iter()
        .filter(|slot| slot.0 >= 0 && slot.1 >= 0)
        .map(|slot| (episode_key(&season_key(series, Some(slot.0)), slot.1), slot))
        .collect();
    let bare = season_key(series, None);
    for episode in episodes {
        // A file without a season is filed in the first one.
        if let Some(n) = episode.absolute {
            keys.entry(episode_key(&bare, n)).or_insert((1, n));
        }
    }
    // The provider's own seasons, also where the order shows others.
    let mut seasons = BTreeMap::new();
    for relation in ["source_season", "season"] {
        for link in links.iter().filter(|link| link.relation == relation) {
            if let (Some(n), Some(id)) = (link.position, link.entity_id)
                && !id.is_nil()
            {
                seasons.entry(n).or_insert(id);
            }
        }
    }
    let mut occupied = BTreeSet::new();
    episodes
        .iter()
        .map(|local| {
            let slot = *keys.get(&local.entity_key)?;
            occupied.insert(slot).then_some((
                local,
                Destination {
                    slot,
                    episode: None,
                    season: seasons.get(&slot.0).copied(),
                    tvdb: None,
                },
            ))
        })
        .collect()
}

struct Show<'a> {
    library: Uuid,
    series: Uuid,
    key: &'a str,
}

impl Show<'_> {
    /// Move episodes to their places and say which order that is.
    async fn arrange(
        &self,
        conn: &mut PgConnection,
        moves: Vec<(&Local, Destination)>,
        order: Option<&str>,
    ) -> Result<Vec<Binding>> {
        let &Show {
            library,
            series,
            key,
        } = self;
        let mut seasons = BTreeMap::new();
        let mut bindings = Vec::new();
        let mut affected = BTreeSet::from([series]);
        let mut events = Vec::new();
        let (mut ids, mut parents, mut numbers) = (Vec::new(), Vec::new(), Vec::new());
        let mut known = (Vec::new(), Vec::new(), Vec::new());
        for (local, target) in moves {
            known.0.push(local.id);
            known.1.push(target.tvdb.map(|slot| slot.0));
            known.2.push(target.tvdb.map(|slot| slot.1));
            let (season, number) = target.slot;
            let parent = match seasons.get(&season) {
                Some(&id) => id,
                None => {
                    let label = format!("Season {season}");
                    let (id, title, available): (Uuid, String, bool) = sqlx::query_as(
                    "WITH inserted AS (
                        INSERT INTO entities(library_id,entity_key,kind,parent_id,title,display_title,sort_title,search_terms,available)
                        VALUES ($1,$2,'season',$3,$4,$4,lower($4),heya_search_fold($4),false)
                        ON CONFLICT(library_id,entity_key) DO NOTHING RETURNING id,title,available
                     ) SELECT * FROM inserted UNION ALL
                     SELECT id,title,available FROM entities WHERE library_id=$1 AND entity_key=$2
                        AND kind='season' AND parent_id=$3",
                ).bind(library).bind(season_key(key, Some(season))).bind(series).bind(label)
                    .fetch_one(&mut *conn).await?;
                    sqlx::query("INSERT INTO entity_specs(kind,id,season_number) VALUES ('season',$1,$2) ON CONFLICT(id) DO NOTHING")
                    .bind(id).bind(season).execute(&mut *conn).await?;
                    if !available {
                        events.push((None, Some(event(id, series, "season"))));
                    }
                    if let Some(provider) = target.season {
                        bindings.push((id, title, provider));
                    }
                    seasons.insert(season, id);
                    id
                }
            };
            if let Some(provider) = target.episode {
                bindings.push((local.id, local.title.clone(), provider));
            }
            if local.parent_id != parent || local.number != number {
                ids.push(local.id);
                parents.push(parent);
                numbers.push(number);
                affected.extend([parent, local.parent_id]);
                events.push((
                    Some(event(local.id, local.parent_id, "episode")),
                    Some(event(local.id, parent, "episode")),
                ));
            }
        }
        sqlx::query("UPDATE entity_specs SET episode_order=$2 WHERE kind='series' AND id=$1 AND episode_order IS DISTINCT FROM $2")
        .bind(series).bind(order).execute(&mut *conn).await?;
        sqlx::query(
            "UPDATE entity_specs t SET tvdb_season=x.season,tvdb_number=x.number
         FROM unnest($1::uuid[],$2::integer[],$3::integer[]) x(id,season,number)
         WHERE t.kind='episode' AND t.id=x.id AND (t.tvdb_season,t.tvdb_number) IS DISTINCT FROM (x.season,x.number)",
        )
        .bind(&known.0)
        .bind(known.1)
        .bind(known.2)
        .execute(&mut *conn)
        .await?;
        if !ids.is_empty() {
            sqlx::query(
                "UPDATE entities e SET parent_id=x.parent,changed_at=clock_timestamp()
            FROM unnest($1::uuid[],$2::uuid[]) x(id,parent) WHERE e.id=x.id",
            )
            .bind(&ids)
            .bind(parents)
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "UPDATE entity_specs t SET episode_number=x.number
            FROM unnest($1::uuid[],$2::integer[]) x(id,number) WHERE t.kind='episode' AND t.id=x.id",
            )
            .bind(ids)
            .bind(numbers)
            .execute(&mut *conn)
            .await?;
            let affected: Vec<_> = affected.into_iter().collect();
            project::refresh(conn, library, &affected).await?;
            sqlx::query("UPDATE entities SET changed_at=clock_timestamp() WHERE id=ANY($1)")
                .bind(&affected)
                .execute(&mut *conn)
                .await?;
            notify_catalog_batch(conn, library, events).await?;
        }
        Ok(bindings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(season: i32, first_episode: i32, last_episode: i32) -> SeasonRange {
        SeasonRange {
            entity_id: None,
            season,
            first_episode,
            last_episode,
            anidb_id: None,
            date: None,
            poster: None,
        }
    }

    #[test]
    fn published_ranges_work_before_episode_ids_are_available() {
        let ranges = [range(1, 1, 11), range(2, 12, 23)];
        let shown = index("86", &[], &ranges);
        let mapped = |season, episode| {
            let key = episode_key(&season_key("86", season), episode);
            shown.read(&[&key], &[]).get(&key).map(|dest| dest.slot)
        };
        assert_eq!(mapped(Some(1), 11), Some((1, 11)));
        assert_eq!(mapped(Some(1), 12), Some((2, 1)));
        assert_eq!(mapped(Some(2), 1), Some((2, 1)));
        assert_eq!(mapped(None, 23), Some((2, 12)));
        assert_eq!(mapped(Some(0), 1), None);
        assert_eq!(mapped(Some(1), 24), None);
    }

    /// As a service answers that does not say the shown place of each episode.
    #[test]
    fn ranges_decide_where_no_episode_states_its_shown_place() {
        let ranges = [range(1, 1, 2), range(2, 3, 4)];
        let mut links = Vec::new();
        for season in [1, 2] {
            links.push(
                serde_json::json!({"source":"thexem","relation":"season","title":"",
                "position":season,"entity_id":Uuid::from_u128(season),
                "target":{"kind":"anime_season","scheme":"thexem_order","value":"1/1"}}),
            );
        }
        for number in 1..=4 {
            let shown = ((number - 1) / 2 + 1, (number - 1) % 2 + 1);
            let place = |scheme: &str, slot: Slot| serde_json::json!({"scheme":scheme,"season":slot.0,"episode":slot.1.to_string(),"absolute":number.to_string()});
            links.push(serde_json::json!({"relation":"placement","title":"",
                "entity_id":Uuid::from_u128(100 + number as u128),
                "target":{"kind":"anime_episode","scheme":"tmdb","value":"1"},
                "placements":[place("tvdb",(1, number)),place("scene",shown),place("anidb",shown)]}));
        }
        let links: Vec<Link> = serde_json::from_value(serde_json::Value::Array(links)).unwrap();
        let shown = index("show", &links, &ranges);
        let split = [Some((1, 1)), Some((1, 2)), Some((2, 1)), Some((2, 2))];
        assert_eq!(read(&shown, &[(1, 1), (1, 2), (1, 3), (1, 4)], &[]), split);
        assert_eq!(read(&shown, &[(1, 1), (1, 2), (2, 1), (2, 2)], &[]), split);
        let season = |n| shown.places[&(n, 1)].unwrap().season;
        assert_eq!(season(2), Some(Uuid::from_u128(2)));
    }

    #[test]
    fn invalid_ranges_do_not_publish_a_partial_order() {
        for start in [11, 13] {
            let shown = index("show", &[], &[range(1, 1, 11), range(2, start, 23)]);
            assert!(shown.places.is_empty());
        }
    }

    /// A show whose map moves TVDB's seasons 2 and 3 to 1 and 2.
    fn moved() -> Shown {
        moved_as("season", "episode")
    }

    fn moved_as(seasons: &str, episodes: &str) -> Shown {
        let mut links = Vec::new();
        for season in [1, 2] {
            links.push(
                serde_json::json!({"source":"thexem","relation":"season","title":"",
                "position":season,"entity_id":Uuid::from_u128(season as u128),
                "target":{"kind":seasons,"scheme":"tmdb","value":"1"}}),
            );
            for number in 1..=3 {
                let place = |scheme: &str, season: i32| serde_json::json!({"scheme":scheme,"season":season,"episode":number.to_string()});
                links.push(serde_json::json!({"relation":"placement","title":"",
                    "entity_id":Uuid::from_u128((season * 100 + number) as u128),
                    "target":{"kind":episodes,"scheme":"tmdb","value":"1"},
                    "placements":[place("tvdb",season+1),place("scene",season),place("thexem",season)]}));
            }
        }
        let links: Vec<Link> = serde_json::from_value(serde_json::Value::Array(links)).unwrap();
        index("show", &links, &[])
    }

    fn read(shown: &Shown, files: &[Slot], stated: &[(Slot, Slot)]) -> Vec<Option<Slot>> {
        let key = |slot: &Slot| episode_key(&season_key("show", Some(slot.0)), slot.1);
        let keys: Vec<String> = files.iter().map(key).collect();
        let stated: Vec<(String, Slot)> = stated.iter().map(|(f, to)| (key(f), *to)).collect();
        let found = shown.read(
            &keys.iter().map(String::as_str).collect::<Vec<_>>(),
            &stated
                .iter()
                .map(|(k, to)| (k.as_str(), *to))
                .collect::<Vec<_>>(),
        );
        keys.iter()
            .map(|key| found.get(key).map(|dest| dest.slot))
            .collect()
    }

    #[test]
    fn all_files_of_a_show_are_read_in_one_way() {
        let shown = moved();
        // Season 3 is only TVDB's, so season 2 is TVDB's too.
        assert_eq!(
            read(&shown, &[(2, 1), (3, 1)], &[]),
            [Some((1, 1)), Some((2, 1))]
        );
        // Season 1 is only the scene's.
        assert_eq!(
            read(&shown, &[(1, 1), (2, 1)], &[]),
            [Some((1, 1)), Some((2, 1))]
        );
        // Both at once: only what has one meaning counts.
        assert_eq!(
            read(&shown, &[(1, 1), (2, 1), (3, 1)], &[]),
            [Some((1, 1)), None, Some((2, 1))]
        );
        // A number that no order has does not count against one.
        assert_eq!(read(&shown, &[(3, 1), (9, 9)], &[]), [Some((2, 1)), None]);
    }

    #[test]
    fn a_show_is_read_as_anime_and_as_a_series() {
        let shown = moved_as("anime_season", "anime_episode");
        assert_eq!(read(&shown, &[(3, 2)], &[]), [Some((2, 2))]);
    }

    #[test]
    fn an_episode_without_a_tvdb_number_counts_at_its_providers() {
        // Season 1 stays and has no TVDB numbers; one of season 2 goes to 3.
        let links = {
            let mut links = Vec::new();
            for season in 1..=3 {
                links.push(
                    serde_json::json!({"source":"thexem","relation":"season","title":"",
                    "position":season,"entity_id":Uuid::from_u128(season as u128),
                    "target":{"kind":"season","scheme":"tmdb","value":"1"}}),
                );
            }
            for (n, own, shown) in [
                (1, (1, 1), (1, 1)),
                (2, (2, 1), (2, 1)),
                (3, (2, 2), (3, 1)),
                (4, (3, 1), (3, 2)),
            ] {
                let place = |scheme: &str, at: Slot| serde_json::json!({"scheme":scheme,"season":at.0,"episode":at.1.to_string()});
                let mut places = vec![place("thexem", shown)];
                if own.0 > 1 {
                    places.push(place("tvdb", own));
                }
                links.push(serde_json::json!({"relation":"placement","title":"",
                    "entity_id":Uuid::from_u128(100 + n),"medium":own.0,"position":own.1,
                    "target":{"kind":"episode","scheme":"tmdb","value":"1"},"placements":places}));
            }
            serde_json::from_value::<Vec<Link>>(serde_json::Value::Array(links)).unwrap()
        };
        let shown = index("show", &links, &[]);
        let files = [(1, 1), (2, 1), (2, 2), (3, 1)];
        let split = [Some((1, 1)), Some((2, 1)), Some((3, 1)), Some((3, 2))];
        assert_eq!(read(&shown, &files, &[]), split);
        assert_eq!(shown.places[&(1, 1)].unwrap().tvdb, Some((1, 1)));
    }

    #[test]
    fn a_stated_id_decides_how_the_numbers_are_read() {
        let shown = moved();
        assert_eq!(read(&shown, &[(2, 1)], &[]), [Some((1, 1))]);
        assert_eq!(read(&shown, &[(2, 1)], &[((2, 1), (2, 1))]), [Some((2, 1))]);
    }
}
