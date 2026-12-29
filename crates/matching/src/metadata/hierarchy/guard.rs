//! An anime sidecar can name its TVDB episode. Providers number seasons
//! differently, so a season number never outranks that ID.
use super::{Binding, Link, Tx, Uuid, snapshots};
use anyhow::{Result, bail};
use heya_metadata_client::{
    Client,
    api::{LinkQuery, Record},
};
use std::collections::{BTreeMap, BTreeSet};

const PAGE_SIZE: i64 = 100;
const MAX_PAGES: i64 = 100;

struct Sidecar {
    ids: Vec<String>,
    // Episodes in the same file. Its sidecar names only the first of them.
    shared: i32,
}

/// The TVDB numbering of one series.
pub(super) struct Guard {
    series: Uuid,
    slots: BTreeMap<String, (i32, i32)>,
    episodes: BTreeMap<Uuid, Vec<String>>,
    records: BTreeMap<String, Uuid>,
    // The episodes of each provider season. Only a series refresh reads them.
    seasons: BTreeMap<Uuid, BTreeSet<Uuid>>,
    language: String,
}

pub(super) struct Sidecars<'a> {
    guard: &'a Guard,
    local: BTreeMap<Uuid, Sidecar>,
}

/// True when a sidecar of this episode names that TVDB episode. The ID then
/// outranks the season slot, which TMDB can number differently. Not when the
/// sidecar's title is that of another episode of the show: such IDs were given
/// by position.
pub(in crate::metadata) async fn names(
    client: &Client,
    pool: &sqlx::PgPool,
    episode: Uuid,
    record: &Record,
    tvdb: &str,
    alone: bool,
) -> Result<bool> {
    let stated: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_files ef
             JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
             JOIN library_files x ON x.primary_file_id=f.id AND x.library_path_id=f.library_path_id
               AND x.path=left(f.path,length(f.path)-strpos(reverse(f.path),'.'))||'.nfo'
               AND x.class='sidecar' AND x.status='ok'
             JOIN file_details d ON d.file_id=x.id AND d.key='nfo_tvdb' AND d.value=$2
             WHERE ef.entity_id=$1
               -- The NFO keeps one ID, so it cannot speak for two episodes.
               AND (NOT $3 OR NOT EXISTS (SELECT FROM entity_files o
                   WHERE o.file_id=ef.file_id AND o.entity_id<>ef.entity_id)))",
    )
    .bind(episode)
    .bind(tvdb)
    .bind(alone)
    .fetch_one(pool)
    .await?;
    Ok(stated && !titled_another(client, pool, episode, record).await?)
}

/// True when the sidecar's title is not the record's, and is that of another
/// episode of the show.
async fn titled_another(
    client: &Client,
    pool: &sqlx::PgPool,
    episode: Uuid,
    record: &Record,
) -> Result<bool> {
    let mut titles: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT d.value FROM entity_files ef
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
         JOIN library_files x ON x.primary_file_id=f.id AND x.library_path_id=f.library_path_id
           AND x.path=left(f.path,length(f.path)-strpos(reverse(f.path),'.'))||'.nfo'
           AND x.class='sidecar' AND x.status='ok'
         JOIN file_details d ON d.file_id=x.id AND d.key='nfo_title'
         WHERE ef.entity_id=$1",
    )
    .bind(episode)
    .fetch_all(pool)
    .await?;
    titles.retain(|title| !alike(title, &record.title));
    if titles.is_empty() {
        return Ok(false);
    }
    let (series, season): (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT show.provider_entity_key,own.provider_entity_key FROM entities e
         JOIN entities season ON season.id=e.parent_id
         LEFT JOIN entity_metadata own ON own.entity_id=season.id
         LEFT JOIN entity_metadata show ON show.entity_id=season.parent_id
         WHERE e.id=$1",
    )
    .bind(episode)
    .fetch_optional(pool)
    .await?
    .unwrap_or_default();
    // A show lists its episodes as places, which only numbered ones have; its
    // season lists all of its own.
    for (holder, relation) in [(series, "placement"), (season, "episode")] {
        let Some(holder) = holder else {
            continue;
        };
        for page in 0..MAX_PAGES {
            let response = client
                .links(
                    holder,
                    &LinkQuery {
                        language: Some(record.language.clone()),
                        relation: Some(relation.into()),
                        offset: Some(page * PAGE_SIZE),
                        limit: Some(PAGE_SIZE),
                        ..Default::default()
                    },
                )
                .await?;
            let another = response
                .links
                .iter()
                .filter(|link| link.entity_id != Some(record.id))
                .any(|link| titles.iter().any(|title| alike(title, &link.title)));
            if another {
                return Ok(true);
            }
            if response.next.is_none() {
                break;
            }
        }
    }
    Ok(false)
}

/// Whether two titles name one episode: the numbers of parts are left out, and
/// in a longer title one letter may differ.
fn alike(left: &str, right: &str) -> bool {
    fn key(title: &str) -> Vec<char> {
        let lower = title.to_lowercase().replace('&', " and ");
        let mut words = lower
            .split(|c: char| !c.is_alphanumeric() && c != '(' && c != ')')
            .filter(|word| !word.is_empty())
            .peekable();
        let number = |word: &str| {
            matches!(word, "i" | "ii" | "iii" | "one" | "two" | "three")
                || word.bytes().all(|b| b.is_ascii_digit())
        };
        let mut key = Vec::new();
        while let Some(word) = words.next() {
            if matches!(word, "part" | "pt" | "(part")
                && words
                    .peek()
                    .is_some_and(|next| number(next.trim_end_matches(')')))
            {
                words.next();
                continue;
            }
            if word
                .strip_prefix('(')
                .and_then(|word| word.strip_suffix(')'))
                .is_some_and(number)
            {
                continue;
            }
            key.extend(word.chars().filter(|c| c.is_alphanumeric()));
        }
        key
    }
    let (left, right) = (key(left), key(right));
    if left.is_empty() || right.is_empty() {
        return false;
    }
    let (short, long) = if left.len() <= right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    let same = short.iter().zip(long).take_while(|(a, b)| a == b).count();
    short == long
        || (short.len() >= 8
            && match long.len() - short.len() {
                // One letter changed, or one added. Never a number.
                0 if short[same].is_numeric() || long[same].is_numeric() => false,
                1 if long[same].is_numeric() => false,
                0 => short[same + 1..] == long[same + 1..],
                1 => short[same..] == long[same + 1..],
                _ => false,
            })
}

async fn listed(client: &Client, season: Uuid, language: &str) -> Result<BTreeSet<Uuid>> {
    let mut episodes = BTreeSet::new();
    for page in 0..MAX_PAGES {
        let response = client
            .links(
                season,
                &LinkQuery {
                    language: Some(language.to_owned()),
                    relation: Some("episode".into()),
                    offset: Some(page * PAGE_SIZE),
                    limit: Some(PAGE_SIZE),
                    ..Default::default()
                },
            )
            .await?;
        episodes.extend(response.links.iter().filter_map(|link| link.entity_id));
        if response.next.is_none() {
            return Ok(episodes);
        }
    }
    bail!("season has too many episodes")
}

/// True when a season record lists every bound episode of this season. TMDB
/// can give it another number than the folder has.
pub(in crate::metadata) async fn holds(
    client: &Client,
    pool: &sqlx::PgPool,
    season: Uuid,
    record: &Record,
) -> Result<bool> {
    let bound: Vec<Uuid> = sqlx::query_scalar(
        "SELECT m.provider_entity_key FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.parent_id=$1 AND e.available AND m.provider_entity_key IS NOT NULL",
    )
    .bind(season)
    .fetch_all(pool)
    .await?;
    if bound.is_empty() {
        return Ok(false);
    }
    let listed = listed(client, record.id, &record.language).await?;
    Ok(bound.iter().all(|id| listed.contains(id)))
}

impl Guard {
    pub(super) fn new(series: Uuid, language: &str, links: &[Link]) -> Option<Self> {
        let mut slots = BTreeMap::new();
        let mut episodes = BTreeMap::<Uuid, Vec<String>>::new();
        let mut records = BTreeMap::new();
        for link in links {
            let Some(target) = link.target.as_ref().filter(|t| t.scheme == "tvdb") else {
                continue;
            };
            if link.source.as_deref() != Some("tvdb")
                || !matches!(link.relation.as_str(), "placement" | "episode")
            {
                continue;
            }
            let Some(p) = link.placements.iter().find(|p| p.scheme == "tvdb") else {
                continue;
            };
            let Ok(n) = p.episode.parse::<i32>() else {
                continue;
            };
            slots.insert(target.value.clone(), (p.season, n));
            if let Some(id) = link.entity_id.filter(|id| !id.is_nil()) {
                episodes.entry(id).or_default().push(target.value.clone());
                records.insert(target.value.clone(), id);
            }
        }
        (!episodes.is_empty()).then_some(Self {
            series,
            slots,
            episodes,
            records,
            seasons: BTreeMap::new(),
            language: language.to_owned(),
        })
    }

    /// Read the series links for a season refresh, which has only its own.
    pub(super) async fn read(
        client: &Client,
        series: Uuid,
        record: &Record,
    ) -> Result<Option<Self>> {
        if !record.ids.contains_key("tvdb") {
            return Ok(None);
        }
        let mut links = Vec::new();
        for page in 0..MAX_PAGES {
            let response = client
                .links(
                    record.id,
                    &LinkQuery {
                        language: Some(record.language.clone()),
                        relation: Some("placement".into()),
                        offset: Some(page * PAGE_SIZE),
                        limit: Some(PAGE_SIZE),
                        ..Default::default()
                    },
                )
                .await?;
            links.extend(response.links);
            if response.next.is_none() {
                return Ok(Self::new(series, &record.language, &links));
            }
        }
        bail!("series has too many episode placements")
    }

    pub(super) async fn read_seasons(&mut self, client: &Client, links: &[Link]) -> Result<()> {
        for link in links {
            if link.relation == "season"
                && link.position.is_some_and(|n| n > 0)
                && let Some(id) = link.entity_id.filter(|id| !id.is_nil())
            {
                let listed = listed(client, id, &self.language).await?;
                self.seasons.insert(id, listed);
            }
        }
        Ok(())
    }

    fn tvdb_seasons<'a>(&self, records: impl IntoIterator<Item = &'a Uuid>) -> BTreeSet<i32> {
        records
            .into_iter()
            .filter_map(|id| self.episodes.get(id))
            .flatten()
            .filter_map(|tvdb| self.slots.get(tvdb))
            .map(|slot| slot.0)
            .collect()
    }

    /// One sidecar can name the first of several episodes in a file. Bind them
    /// all only when the following TVDB episodes continue the same season.
    pub(super) async fn count_on(&self, tx: &mut Tx<'_>) -> Result<Vec<Binding>> {
        let rows: Vec<(Uuid, Uuid, String, i32, i32, String)> = sqlx::query_as(
            "SELECT f.id,e.id,e.title,s.season_number,t.episode_number,d.value
             FROM entities n JOIN entity_specs s ON s.kind='season' AND s.id=n.id AND s.season_number>0
             JOIN entities e ON e.parent_id=n.id AND e.kind='episode' AND e.available
             JOIN entity_specs t ON t.kind='episode' AND t.id=e.id
             JOIN entity_files ef ON ef.entity_id=e.id
             JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
               AND NOT f.rescan_needed AND NOT f.inspection_pending
             JOIN library_files x ON x.primary_file_id=f.id AND x.library_path_id=f.library_path_id
               AND x.path=left(f.path,length(f.path)-strpos(reverse(f.path),'.'))||'.nfo'
               AND x.class='sidecar' AND x.status='ok' AND x.last_error IS NULL
             JOIN file_details d ON d.file_id=x.id AND d.key='nfo_tvdb' AND d.ordinal=0
             JOIN file_details k ON k.file_id=x.id AND k.key='nfo_kind' AND k.ordinal=0
               AND k.value='episodedetails'
             JOIN file_details ns ON ns.file_id=x.id AND ns.key='nfo_season'
               AND ns.ordinal=0 AND ns.value=s.season_number::text
             WHERE n.parent_id=$1
             ORDER BY f.id,t.episode_number",
        )
        .bind(self.series)
        .fetch_all(&mut **tx)
        .await?;
        let mut bindings = Vec::new();
        for file in rows.chunk_by(|a, b| a.0 == b.0) {
            let (_, _, _, season, first, tvdb) = &file[0];
            if file.len() < 2 || self.slots.get(tvdb) != Some(&(*season, *first)) {
                continue;
            }
            let found: Option<Vec<_>> = file
                .iter()
                .zip(*first..)
                .map(|((_, local, title, _, number, _), expected)| {
                    let mut at = self
                        .slots
                        .iter()
                        .filter(|(_, slot)| **slot == (*season, expected));
                    let (id, None) = (at.next()?, at.next()) else {
                        return None;
                    };
                    (*number == expected).then(|| Binding {
                        local_id: *local,
                        title: title.clone(),
                        entity_id: self.records.get(id.0).copied().unwrap_or_default(),
                        language: self.language.clone(),
                        confirms_artist: false,
                        preview: Vec::new(),
                    })
                })
                .collect();
            let Some(found) = found.filter(|f| f.iter().all(|b| !b.entity_id.is_nil())) else {
                continue;
            };
            let used: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
                     AND e.available JOIN entities n ON n.id=e.parent_id
                     WHERE n.parent_id=$1 AND m.provider_entity_key=ANY($2) AND NOT e.id=ANY($3))",
            )
            .bind(self.series)
            .bind(found.iter().map(|b| b.entity_id).collect::<Vec<_>>())
            .bind(found.iter().map(|b| b.local_id).collect::<Vec<_>>())
            .fetch_one(&mut **tx)
            .await?;
            if !used {
                bindings.extend(found);
            }
        }
        Ok(bindings)
    }

    /// A season follows its bound episodes. Release an automatic season match
    /// that covers other TVDB seasons, and use the one season that lists them.
    pub(super) async fn follow_episodes(&self, tx: &mut Tx<'_>) -> Result<()> {
        if self.seasons.is_empty() {
            return Ok(());
        }
        let rows: Vec<(Uuid, String, Option<Uuid>, Vec<Uuid>)> = sqlx::query_as(
            "SELECT n.id,n.title,m.provider_entity_key,
                    array_agg(em.provider_entity_key) FILTER (WHERE em.provider_entity_key IS NOT NULL)
             FROM entities n JOIN entity_specs s ON s.kind='season' AND s.id=n.id AND s.season_number>0
             JOIN entities e ON e.parent_id=n.id AND e.kind='episode' AND e.available
             JOIN entity_metadata em ON em.entity_id=e.id
             LEFT JOIN entity_metadata m ON m.entity_id=n.id
             WHERE n.parent_id=$1 AND n.available
             GROUP BY n.id,n.title,m.provider_entity_key
             HAVING count(em.provider_entity_key)>0",
        )
        .bind(self.series)
        .fetch_all(&mut **tx)
        .await?;
        let mut held: BTreeSet<Uuid> = rows.iter().filter_map(|row| row.2).collect();
        let mut unmatched = Vec::new();
        for (season, title, current, bound) in rows {
            let Some(current) = current else {
                unmatched.push((season, title, bound));
                continue;
            };
            let Some(listed) = self.seasons.get(&current) else {
                continue;
            };
            let (theirs, ours) = (self.tvdb_seasons(listed), self.tvdb_seasons(&bound));
            if theirs.is_empty()
                || ours.is_empty()
                || !theirs.is_disjoint(&ours)
                || bound.iter().any(|id| listed.contains(id))
            {
                continue;
            }
            let released = sqlx::query(
                "UPDATE entity_metadata m SET provider_entity_key=NULL,document_key=NULL,
                     match_state='no_match',refreshed_at=NULL,next_retry_at=NULL,last_error=NULL
                 WHERE m.entity_id=$1 AND m.provider_entity_key=$2 AND m.match_state='ready'
                   AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
                   AND m.lookup_request_key IS NULL AND m.refresh_request_key IS NULL
                   AND m.season_order IS NULL",
            )
            .bind(season)
            .bind(current)
            .execute(&mut **tx)
            .await?;
            if released.rows_affected() > 0 {
                tracing::info!(target: "heya::metadata::hierarchy::guard", %season, "released a season match that its episodes contradict");
                snapshots::clear_projection(tx, season).await?;
                held.remove(&current);
                unmatched.push((season, title, bound));
            }
        }
        for (season, title, bound) in unmatched {
            let mut listing = self
                .seasons
                .iter()
                .filter(|(_, listed)| bound.iter().all(|id| listed.contains(id)));
            let (Some((&provider, _)), None) = (listing.next(), listing.next()) else {
                continue;
            };
            if held.contains(&provider) {
                continue;
            }
            sqlx::query(
                "INSERT INTO entity_metadata AS m(entity_id,provider_entity_key,language,match_state,next_retry_at)
                 SELECT e.id,$2,$3,'ready',now() FROM entities e
                 WHERE e.id=$1 AND e.title=$4 AND e.available
                 ON CONFLICT(entity_id) DO UPDATE SET provider_entity_key=excluded.provider_entity_key,
                    language=excluded.language,match_state='ready',next_retry_at=now(),
                    last_error=NULL,attempts=0
                 WHERE m.match_state='no_match' AND m.provider_entity_key IS NULL
                   AND m.dismissed_fingerprint IS NULL AND m.review_choice_key IS NULL
                   AND m.season_order IS NULL",
            )
            .bind(season)
            .bind(provider)
            .bind(&self.language)
            .bind(title)
            .execute(&mut **tx)
            .await?;
            held.insert(provider);
        }
        Ok(())
    }

    /// Release automatic matches that a sidecar contradicts. A person's
    /// choice stays. The normal matching can then use the freed records.
    pub(super) async fn release(&self, tx: &mut Tx<'_>) -> Result<Sidecars<'_>> {
        let rows: Vec<(Uuid, String, i32)> = sqlx::query_as(
            "SELECT e.id,d.value,(SELECT count(*) FROM entity_files a JOIN entities o ON o.id=a.entity_id
                 AND o.kind='episode' AND o.available WHERE a.file_id=f.id)::int
             FROM entities n JOIN entities e ON e.parent_id=n.id AND e.kind='episode' AND e.available
             JOIN entity_files ef ON ef.entity_id=e.id
             JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
             JOIN library_files x ON x.primary_file_id=f.id AND x.library_path_id=f.library_path_id
               AND x.path=left(f.path,length(f.path)-strpos(reverse(f.path),'.'))||'.nfo'
               AND x.class='sidecar' AND x.status='ok'
             JOIN file_details d ON d.file_id=x.id AND d.key='nfo_tvdb'
             WHERE n.parent_id=$1 AND n.kind='season'",
        )
        .bind(self.series)
        .fetch_all(&mut **tx)
        .await?;
        let mut local = BTreeMap::<Uuid, Sidecar>::new();
        for (id, tvdb, shared) in rows {
            let sidecar = local.entry(id).or_insert(Sidecar {
                ids: Vec::new(),
                shared,
            });
            sidecar.ids.push(tvdb);
            sidecar.shared = sidecar.shared.max(shared);
        }
        let sidecars = Sidecars { guard: self, local };
        let matched: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT entity_id,provider_entity_key FROM entity_metadata
             WHERE entity_id=ANY($1) AND provider_entity_key IS NOT NULL",
        )
        .bind(sidecars.local.keys().copied().collect::<Vec<_>>())
        .fetch_all(&mut **tx)
        .await?;
        let (ids, providers): (Vec<_>, Vec<_>) = matched
            .into_iter()
            .filter(|(id, provider)| sidecars.contradicts(*id, *provider))
            .unzip();
        if ids.is_empty() {
            return Ok(sidecars);
        }
        let released: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE entity_metadata m SET provider_entity_key=NULL,document_key=NULL,
                 match_state='no_match',refreshed_at=NULL,refresh_request_key=NULL,
                 next_retry_at=NULL,last_error=NULL
             FROM unnest($1::uuid[],$2::uuid[]) x(id,provider)
             WHERE m.entity_id=x.id AND m.provider_entity_key=x.provider AND m.match_state='ready'
               AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
               AND m.lookup_request_key IS NULL AND m.refresh_request_key IS NULL
               AND m.season_order IS NULL
             RETURNING m.entity_id",
        )
        .bind(ids)
        .bind(providers)
        .fetch_all(&mut **tx)
        .await?;
        for id in released {
            tracing::info!(target: "heya::metadata::hierarchy::guard", episode = %id, "released a match that the sidecar TVDB ID contradicts");
            snapshots::clear_projection(tx, id).await?;
        }
        Ok(sidecars)
    }
}

impl Sidecars<'_> {
    /// True when the sidecar names another TVDB episode than this record.
    /// An ID or record unknown to this series proves nothing.
    pub(super) fn contradicts(&self, local: Uuid, provider: Uuid) -> bool {
        let (Some(sidecar), Some(candidate)) =
            (self.local.get(&local), self.guard.episodes.get(&provider))
        else {
            return false;
        };
        let named: Vec<_> = sidecar
            .ids
            .iter()
            .filter_map(|id| self.guard.slots.get(id))
            .collect();
        !named.is_empty()
            && !candidate.iter().any(|id| {
                sidecar.ids.contains(id)
                    || self.guard.slots.get(id).is_some_and(|&(season, n)| {
                        named.iter().any(|&&(s, first)| {
                            sidecar.shared > 1
                                && season == s
                                && n >= first
                                && n < first + sidecar.shared
                        })
                    })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::alike;

    #[test]
    fn titles_of_one_episode() {
        for (left, right) in [
            ("The Finale: Part 2", "The Finale"),
            ("The Dummy Twins", "The Dummy Twins (2)"),
            ("Sexual Harrassment", "Sexual Harassment"),
            ("Caterham Seven", "Caterham Seven"),
            ("The Dakota Boys", "The Dakota Boys!"),
        ] {
            assert!(alike(left, right), "{left} / {right}");
        }
        for (left, right) in [
            ("Art", "Ant"),
            ("Ma'ternal Affairs", "The Dummy Twins"),
            ("Spanish Fly", "Sexual Harassment"),
            ("Episode 1", "Episode 2"),
            ("", ""),
        ] {
            assert!(!alike(left, right), "{left} / {right}");
        }
    }
}
