//! An anime sidecar can name its TVDB episode. Providers number seasons
//! differently, so a season number never outranks that ID.
use super::{Link, Tx, Uuid, snapshots};
use anyhow::{Result, bail};
use heya_metadata_client::{
    Client,
    api::{LinkQuery, Record},
};
use std::collections::BTreeMap;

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
}

pub(super) struct Sidecars<'a> {
    guard: &'a Guard,
    local: BTreeMap<Uuid, Sidecar>,
}

/// True when a sidecar of this episode names that TVDB episode. The ID then
/// outranks the season slot, which TMDB can number differently.
pub(in crate::metadata) async fn names(
    pool: &sqlx::PgPool,
    episode: Uuid,
    tvdb: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_files ef
             JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
             JOIN library_files x ON x.primary_file_id=f.id AND x.library_path_id=f.library_path_id
               AND x.path=left(f.path,length(f.path)-strpos(reverse(f.path),'.'))||'.nfo'
               AND x.class='sidecar' AND x.status='ok'
             JOIN library_files_details d ON d.file_id=x.id AND d.key='nfo_tvdb' AND d.value=$2
             WHERE ef.entity_id=$1)",
    )
    .bind(episode)
    .bind(tvdb)
    .fetch_one(pool)
    .await
}

impl Guard {
    pub(super) fn new(series: Uuid, links: &[Link]) -> Option<Self> {
        let mut slots = BTreeMap::new();
        let mut episodes = BTreeMap::<Uuid, Vec<String>>::new();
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
            }
        }
        (!episodes.is_empty()).then_some(Self {
            series,
            slots,
            episodes,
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
                return Ok(Self::new(series, &links));
            }
        }
        bail!("series has too many episode placements")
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
             JOIN library_files_details d ON d.file_id=x.id AND d.key='nfo_tvdb'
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
            tracing::info!(episode = %id, "released a match that the sidecar TVDB ID contradicts");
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
