use super::*;

#[derive(Default, Serialize, JsonSchema)]
#[schemars(rename = "BrowsePage")]
pub(super) struct Page {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) music: Option<media::Music>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reading: Option<media::ReadingDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) saved: Option<saved::Saved>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) lists: Option<Vec<saved::ListCard>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) search: Option<search::Search>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) detail: Option<detail::VideoDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dashboard: Option<dashboard::Dashboard>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) home: Option<home::Home>,
    /// A page of a dashboard's Collections section, with their covers in `results`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) collections: Option<Vec<dashboard::DashboardCollection>>,
    pub(super) people: Vec<PersonHit>,
    pub(super) revision: Option<Revision>,
    /// Display records, including ancestors of the selected items.
    pub(super) items: Vec<Item>,
    /// Requested audiobook chapters. The parent books are in items.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) chapters: Vec<reading::ResolvedChapter>,
    /// Ordered, stable local item IDs. The server decides membership and order.
    pub(super) shelves: BTreeMap<String, Vec<Uuid>>,
    pub(super) totals: BTreeMap<String, i64>,
    /// Titles of Home's album shelves from listening history.
    #[serde(skip)]
    pub(super) headings: BTreeMap<&'static str, crate::http::say::Heading>,
    pub(super) libraries: Vec<Library>,
    pub(super) genres: Vec<String>,
    pub(super) next_offset: Option<u32>,
    /// How many entries of a linked playlist have no song here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) missing_count: Option<usize>,
    /// Those of them that fall between the songs of this page.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) missing: Vec<crate::services::links::MissingRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next_cursor: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) total: Option<i64>,
    /// The length of a whole playlist, on its first page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) letters: Option<Vec<Letter>>,
    /// The titles came first: ask for `total`, `letters` and `options` with
    /// `part=totals`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) totals_pending: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) options: Option<LibraryOptions>,
    /// Home's pinned lists, in order.
    #[serde(skip)]
    pub(super) pinned: Vec<home::PinnedRow>,
    /// The rules a smart view used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) smart: Option<smart::SmartRules>,
    /// The combined filters of a first page, with language codes normalized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) filters: Option<filters::LibraryFilters>,
}

/// A section page's limit and offset, and the rows to read: one past the page tells whether more follow.
pub(super) fn section_window(f: &Browse) -> (u32, i64, i64) {
    let limit = f.limit.unwrap_or(SECTION_PAGE).clamp(1, 100);
    (limit, i64::from(f.offset), i64::from(limit) + 1)
}

impl Page {
    pub(super) fn put(&mut self, key: &str, ids: Vec<Uuid>) {
        self.shelves.insert(key.to_string(), ids);
    }

    /// One page of a section in `results`. `ids` may hold a row past the page.
    pub(super) fn section_page(&mut self, f: &Browse, limit: u32, total: i64, mut ids: Vec<Uuid>) {
        if ids.len() > limit as usize {
            ids.truncate(limit as usize);
            self.next_offset = Some(f.offset + limit);
        }
        self.total = Some(total);
        self.put("results", ids);
    }

    pub(super) async fn hydrate(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        resolve: bool,
        detail: Option<Uuid>,
        copies: &copies::Copies,
    ) -> Result<(), ApiError> {
        for ids in self.shelves.values_mut() {
            copies.unique(ids);
        }
        let ids: Vec<_> = self
            .shelves
            .values()
            .flatten()
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let mut expanded:Vec<Uuid>=sqlx::query_scalar(
            "SELECT DISTINCT k FROM entities x JOIN library_access g ON g.library_id=x.library_id AND g.account_id=$1
            JOIN libraries l ON l.id=g.library_id AND l.removed_at IS NULL
            LEFT JOIN entities p ON p.id=x.parent_id AND p.available
            CROSS JOIN LATERAL unnest(ARRAY[x.id,p.id,p.parent_id]) k
            WHERE x.available AND x.id=ANY($2) AND k IS NOT NULL")
            .bind(user).bind(&ids).fetch_all(pool).await?;
        let mut selection = reading::Selection::default();
        if resolve {
            let known: HashSet<_> = expanded.iter().copied().collect();
            let missing: HashSet<_> = ids.into_iter().filter(|id| !known.contains(id)).collect();
            if !missing.is_empty() {
                let mut conn = pool.acquire().await?;
                selection.parents =
                    reading::resolve_chapters(&mut conn, user, missing, false).await?;
                expanded.extend(selection.parents.values().copied());
            }
        }
        copies.unique(&mut expanded);
        let mut items: Vec<Item> = sqlx::query_as(visible!("AND i.id=ANY($2)"))
            .bind(user)
            .bind(expanded)
            .fetch_all(pool)
            .await?;
        let facts = display::Facts::Of(detail);
        display::decorate_selection(pool, user, &mut items, true, facts, &mut selection).await?;
        copies.update(pool, &mut items).await?;
        self.chapters = selection.records;
        // Preserve the server's sibling order when clients group these rows
        // into seasons, discographies and track lists. Shelf order is separate.
        items.sort_by(|a, b| {
            use std::cmp::Reverse;
            let release = |i: &Item| Reverse((i.kind == "album").then_some(i.year));
            let number = |n: Option<i32>| n.unwrap_or(i32::MAX);
            release(a)
                .cmp(&release(b))
                .then_with(|| a.parent_id.cmp(&b.parent_id))
                .then_with(|| number(a.disc).cmp(&number(b.disc)))
                .then_with(|| number(a.number).cmp(&number(b.number)))
                .then_with(|| a.title.cmp(&b.title))
                .then_with(|| a.id.cmp(&b.id))
        });
        if let Some(children) = self.shelves.get("children") {
            let rank: std::collections::HashMap<_, _> = children
                .iter()
                .enumerate()
                .map(|(i, id)| (*id, i))
                .collect();
            items.sort_by_key(|row| rank.get(&row.id).copied().unwrap_or(usize::MAX));
        }
        let visible: HashSet<_> = items
            .iter()
            .map(|i| i.id)
            .chain(self.chapters.iter().map(reading::ResolvedChapter::id))
            .collect();
        for row in self.shelves.values_mut() {
            row.retain(|id| visible.contains(id));
        }
        // The `tonight` and `music` banners show their picks as they are.
        let picked = ["tonight", "music_banner"].into_iter().find_map(|key| {
            let mut ids = self.shelves.get(key)?.clone();
            if key == "tonight" {
                ids.retain(|id| {
                    items
                        .iter()
                        .any(|item| item.id == *id && item.playable != Some(false))
                });
            }
            Some(ids)
        });
        let candidates = if let Some(picked) = picked {
            self.put("featured", picked);
            None
        } else if self.shelves.contains_key("playable") {
            let records: std::collections::HashMap<_, _> =
                items.iter().map(|r| (r.id, r)).collect();
            let mut candidates: Vec<home::Title> = Vec::new();
            let watching = self.shelves.get("continuing");
            for id in home::banner(pool, user, &self.shelves).await? {
                let Some(item) = records.get(&id).filter(|r| r.playable != Some(false)) else {
                    continue;
                };
                let root = if item.kind == "episode" {
                    item.parent_id
                        .and_then(|season| records.get(&season)?.parent_id)
                } else {
                    Some(item.id)
                };
                if let Some(key) = root
                    && records
                        .get(&key)
                        .is_some_and(|r| r.display.backdrop.is_some())
                    && !candidates.iter().any(|title| title.id == key)
                {
                    candidates.push(home::Title {
                        id: key,
                        kind: records[&key].kind.clone(),
                        watching: watching.is_some_and(|ids| ids.contains(&id)),
                        trailer: false,
                    });
                }
                if candidates.len() == home::CANDIDATES {
                    break;
                }
            }
            Some(candidates)
        } else {
            None
        };
        self.items = items;
        self.feature(pool, candidates).await?;
        Ok(())
    }

    pub(super) async fn detail(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(Value, Value), ApiError> {
        let id = f.id.ok_or_else(invalid)?;
        let mut target = QueryBuilder::new("SELECT ");
        target
            .push(BROWSE_KIND)
            .push(" FROM entities b WHERE b.available AND b.id=")
            .push_bind(id)
            .push(" AND b.library_id=ANY(")
            .push_bind(libs)
            .push(")");
        let kind: String = target.build_query_scalar().fetch_one(pool).await?;
        self.put("detail", vec![id]);
        if matches!(kind.as_str(), "book" | "audiobook") {
            self.reading_shelf(pool, libs, f, id, &kind).await?;
        }
        let (mut links, record) = crate::metadata::display_links(pool, id).await?;
        if matches!(kind.as_str(), "movie" | "tv" | "anime") {
            detail::catalog_links(pool, id, &mut links).await?;
        }
        let related = resolve_related(pool, libs, &f.copies, &mut links).await?;
        self.put("related", related);
        self.video_sections(pool, libs, f, &kind, &links).await?;
        if !matches!(
            kind.as_str(),
            "artist" | "album" | "tv" | "anime" | "season" | "episode"
        ) {
            return Ok((links, record));
        }
        let parent = if kind == "episode" {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT parent_id FROM entities WHERE id=$1 AND available",
            )
            .bind(id)
            .fetch_one(pool)
            .await?
        } else {
            id
        };
        let limit = if kind == "artist" { 100 } else { DETAIL_LIMIT };
        let mut children: Vec<Uuid> = sqlx::query_scalar(
            concat!("SELECT b.id FROM entities b
             LEFT JOIN music_tracks tr ON tr.id=b.id
             LEFT JOIN tv_seasons se ON se.id=b.id
             LEFT JOIN tv_episodes ep ON ep.id=b.id
             WHERE b.available AND b.parent_id=ANY($1) AND b.library_id=ANY($2) AND b.id NOT IN (SELECT unnest($5::uuid[]))
             ORDER BY CASE WHEN b.kind='album' THEN ", "b.year", " END DESC NULLS LAST,
                 tr.disc_number,coalesce(tr.track_number,se.season_number,ep.episode_number),b.display_title,b.id
             LIMIT $3 OFFSET $4"),
        )
        .bind(f.copies.members(parent)).bind(libs).bind(i64::from(limit + 1)).bind(i64::from(f.offset))
        .bind(f.copies.hidden())
        .fetch_all(pool).await?;
        if children.len() > limit as usize {
            children.pop();
            self.next_offset = Some(f.offset + limit);
        }
        if !children.is_empty() && matches!(kind.as_str(), "tv" | "anime" | "artist") {
            // Inline a single season only when it fits. Larger seasons have
            // their own paged view and need just one preview here.
            let single = kind != "artist" && children.len() == 1 && f.offset == 0;
            let roots: Vec<_> = children
                .iter()
                .flat_map(|id| f.copies.members(*id))
                .collect();
            let mut first: Vec<Uuid> = sqlx::query_scalar(
                "SELECT c.id FROM unnest($1::uuid[]) WITH ORDINALITY AS r(root,rank)
                 CROSS JOIN LATERAL (
                     SELECT b.id,tr.disc_number AS disc,coalesce(tr.track_number,ep.episode_number) AS number,
                            b.display_title AS title FROM entities b
                     LEFT JOIN music_tracks tr ON tr.id=b.id LEFT JOIN tv_episodes ep ON ep.id=b.id
                     WHERE b.available AND b.parent_id=root AND b.library_id=ANY($2) AND b.id NOT IN (SELECT unnest($4::uuid[]))
                     ORDER BY disc,number,title,b.id LIMIT $3
                 ) c ORDER BY r.rank,c.disc,c.number,c.title,c.id",
            )
            .bind(&roots).bind(libs).bind(if single { i64::from(DETAIL_LIMIT + 1) } else { 1 })
            .bind(f.copies.hidden())
            .fetch_all(pool).await?;
            if single && first.len() > DETAIL_LIMIT as usize {
                first.truncate(1);
            }
            self.put("previews", first);
        }
        self.put("children", children);
        Ok((links, record))
    }
}
