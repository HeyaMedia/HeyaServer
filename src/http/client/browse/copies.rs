//! A browse result groups verified copies within the requested grants. Files,
//! playback history, manual choices and saved IDs stay with their owning item.
use super::*;
use std::collections::HashMap;

#[derive(Clone, Default)]
pub(super) struct Copies {
    aliases: HashMap<Uuid, Uuid>,
    groups: HashMap<Uuid, Vec<Uuid>>,
    counts: HashMap<Uuid, i64>,
    hidden: Vec<Uuid>,
}

impl Copies {
    pub(super) async fn load(
        pool: &PgPool,
        libs: &[Uuid],
        request: &Browse,
    ) -> Result<Self, ApiError> {
        if libs.is_empty()
            || matches!(request.view, View::Playlist | View::Saved | View::Lists)
            || matches!(request.group.as_deref(), Some("books" | "audiobooks"))
        {
            return Ok(Self::default());
        }
        let kinds = match request.group.as_deref() {
            Some("music") => vec!["artist", "album"],
            Some("albums" | "songs") => vec!["artist", "album", "track"],
            Some("movies") => vec!["movie"],
            Some("video") => vec!["movie", "series", "season", "episode"],
            Some("tv" | "series" | "anime" | "episodes") => vec!["series", "season", "episode"],
            _ if matches!(request.view, View::Music | View::Smart) => {
                vec!["artist", "album", "track"]
            }
            _ => vec![
                "artist", "album", "track", "movie", "series", "season", "episode",
            ],
        };
        static KEPT: LazyLock<crate::kept::Kept<(Vec<Uuid>, Vec<&'static str>), Copies>> =
            LazyLock::new(Default::default);
        let mut libs = libs.to_vec();
        libs.sort_unstable();
        let mut copies = KEPT
            .get(
                (libs.clone(), kinds.clone()),
                Self::read(pool.clone(), libs, kinds),
            )
            .await?;
        // Old bookmarks still address the exact requested root.
        if let Some(id) = request.id {
            copies.show(id);
        }
        Ok(copies)
    }

    /// Show this copy in place of the one that was picked for its group.
    fn show(&mut self, id: Uuid) {
        let Some(shown) = self.aliases.remove(&id) else {
            return;
        };
        let ids = self.groups.remove(&shown).unwrap_or_default();
        for other in ids.iter().filter(|other| **other != id) {
            self.aliases.insert(*other, id);
        }
        for hidden in &mut self.hidden {
            if *hidden == id {
                *hidden = shown;
            }
        }
        if let Some(count) = self.counts.remove(&shown) {
            self.counts.insert(id, count);
        }
        self.groups.insert(id, ids);
    }

    async fn read(
        pool: PgPool,
        libs: Vec<Uuid>,
        kinds: Vec<&'static str>,
    ) -> Result<Self, ApiError> {
        let (pool, libs) = (&pool, &libs[..]);
        let mut copies = Self::default();
        // A recording can appear on multiple albums, or more than once on one
        // release. Keep those appearances distinct. Never join on title alone.
        let groups: Vec<(String, Vec<Uuid>)> = sqlx::query_as(
            "WITH shared AS MATERIALIZED (
                SELECT provider_entity_key FROM entity_metadata
                WHERE match_state='ready' AND provider_entity_key IS NOT NULL
                GROUP BY provider_entity_key HAVING count(*)>1
             ) SELECT e.kind, array_agg(e.id ORDER BY (m.document_key IS NOT NULL) DESC, e.id)
             -- Few keys are shared, so rows of the large tables are looked up by key.
             -- OFFSET 0 keeps the planner from scanning them on its overestimate.
             FROM shared k
             CROSS JOIN LATERAL (SELECT entity_id,document_key FROM entity_metadata
                 WHERE provider_entity_key=k.provider_entity_key AND match_state='ready' OFFSET 0) m
             CROSS JOIN LATERAL (SELECT id,kind,parent_id FROM entities
                 WHERE id=m.entity_id AND available AND library_id=ANY($1) AND kind=ANY($2) OFFSET 0) e
             LEFT JOIN LATERAL (SELECT provider_entity_key FROM entity_metadata
                 WHERE entity_id=e.parent_id AND match_state='ready' OFFSET 0) p ON true
             LEFT JOIN music_tracks t ON t.id=e.id
             LEFT JOIN tv_series s ON s.id=e.id
             LEFT JOIN tv_seasons n ON n.id=e.id
             LEFT JOIN LATERAL (SELECT episode_number FROM tv_episodes WHERE id=e.id OFFSET 0) ep ON true
             GROUP BY e.kind,k.provider_entity_key,coalesce(p.provider_entity_key,e.parent_id),
                      s.anime,n.season_number,ep.episode_number,t.disc_number,t.track_number
             HAVING count(*)>1",
        )
        .bind(libs)
        .bind(kinds)
        .fetch_all(pool)
        .await?;
        let tracks: Vec<_> = groups
            .iter()
            .filter(|(kind, _)| kind == "track")
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        let ranked = display::rank_tracks(pool, &tracks).await?;
        let mut parents = Vec::new();
        for (kind, ids) in groups {
            let mut selected = ids[0];
            if kind == "track" {
                selected = *ids
                    .iter()
                    .min_by_key(|id| ranked.get(id).copied().unwrap_or(usize::MAX))
                    .unwrap();
            }
            if matches!(kind.as_str(), "series" | "season" | "artist" | "album") {
                parents.extend_from_slice(&ids);
                copies.counts.insert(selected, 0);
            }
            for id in ids.iter().copied().filter(|id| *id != selected) {
                copies.aliases.insert(id, selected);
                copies.hidden.push(id);
            }
            copies.groups.insert(selected, ids);
        }
        if !copies.hidden.is_empty() {
            // An album may contain two files tagged with the same recording
            // and slot, even when the album itself has no duplicate.
            let affected: Vec<Uuid> = sqlx::query_scalar(
                "SELECT DISTINCT parent_id FROM entities WHERE id=ANY($1) AND parent_id IS NOT NULL",
            ).bind(&copies.hidden).fetch_all(pool).await?;
            parents.extend(affected);
            let counts: Vec<(Uuid, i64)> = sqlx::query_as(
                "SELECT parent_id,count(*) FROM entities WHERE available AND library_id=ANY($1)
                   AND parent_id=ANY($2) AND id<>ALL($3) GROUP BY parent_id",
            )
            .bind(libs)
            .bind(parents)
            .bind(&copies.hidden)
            .fetch_all(pool)
            .await?;
            for (id, count) in counts {
                *copies.counts.entry(copies.primary(id)).or_default() += count;
            }
        }
        Ok(copies)
    }

    pub(super) fn primary(&self, id: Uuid) -> Uuid {
        self.aliases.get(&id).copied().unwrap_or(id)
    }

    pub(super) fn members(&self, id: Uuid) -> Vec<Uuid> {
        self.groups
            .get(&self.primary(id))
            .cloned()
            .unwrap_or_else(|| vec![id])
    }

    pub(super) fn hidden(&self) -> &[Uuid] {
        &self.hidden
    }

    /// Each copy that is not shown, and the title that is shown in its place.
    /// A count in SQL joins these so that it counts shown titles.
    pub(super) fn pairs(&self) -> (Vec<Uuid>, Vec<Uuid>) {
        let shown = self.hidden.iter().map(|id| self.primary(*id)).collect();
        (self.hidden.clone(), shown)
    }

    /// The rule for every list and total: a title counts once, however many
    /// copies the account's libraries hold. Takes a whole list in order, copies
    /// included, and returns one page of it with the length of the list.
    pub(super) fn page(&self, mut ids: Vec<Uuid>, offset: i64, limit: i64) -> (Vec<Uuid>, i64) {
        self.unique(&mut ids);
        let total = ids.len() as i64;
        let page = ids
            .into_iter()
            .skip(offset.max(0) as usize)
            .take(limit.max(0) as usize)
            .collect();
        (page, total)
    }

    pub(super) fn unique(&self, ids: &mut Vec<Uuid>) {
        if self.aliases.is_empty() {
            return;
        }
        let mut seen = HashSet::new();
        ids.retain_mut(|id| {
            *id = self.primary(*id);
            seen.insert(*id)
        });
    }

    pub(super) fn update(&self, items: &mut Vec<Item>) {
        if self.aliases.is_empty() {
            return;
        }
        items.retain(|item| !self.aliases.contains_key(&item.id));
        for item in items {
            item.parent_id = item.parent_id.map(|id| self.primary(id));
            if let Some(count) = self.counts.get(&item.id) {
                item.children = *count;
            }
        }
    }

    // Match filters and alternate titles on every copy, then page the winning
    // IDs. Unfiltered library pages can simply skip the losing IDs by index.
    pub(super) fn group_matches(
        &self,
        sql: &mut QueryBuilder<Postgres>,
        search: bool,
        year: bool,
        sequence: bool,
    ) {
        let (copies, shown) = self.pairs();
        sql.push(", aliases AS (SELECT * FROM unnest(")
            .push_bind(copies).push("::uuid[],").push_bind(shown)
            .push("::uuid[]) AS link(id,winner)), ")
            .push(if search { "hits" } else { "matches" })
            .push(" AS (SELECT DISTINCT ON (coalesce(a.winner,r.id)) coalesce(a.winner,r.id) AS id,r.sort_key");
        if search {
            sql.push(",r.rank");
        }
        if year {
            sql.push(",r.year");
        }
        if sequence {
            sql.push(",r.parent_id,r.disc,r.number");
        }
        sql.push(" FROM raw_matches r LEFT JOIN aliases a ON a.id=r.id ORDER BY coalesce(a.winner,r.id),");
        if search {
            sql.push("r.rank,");
        }
        sql.push("a.winner IS NULL DESC,r.id)");
    }
}
