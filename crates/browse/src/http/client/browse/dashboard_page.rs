use super::*;
use crate::http::say::Heading;
use ::server::http::client::browse::dashboard::*;
use home::HomeLayout;
impl Screen {
    pub(super) async fn dashboard(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let group = DashboardGroup::read(f)?;
        let mut dashboard = Dashboard {
            group,
            library_id: f.library_id,
            title: self
                .libraries
                .iter()
                .find(|l| Some(l.id) == f.library_id)
                .map(|l| l.name.clone())
                .unwrap_or_else(|| group.title().into()),
            hero: Vec::new(),
            empty: None,
            summary: DashboardSummary::default(),
            roulette: None,
            sections: Vec::new(),
            collections: Vec::new(),
        };
        self.totals
            .extend(catalog_totals(pool, libs, &f.copies).await?);
        let title_kinds: &[&str] = if group == DashboardGroup::Tv {
            &["tv", "anime"]
        } else {
            group.roots()
        };
        dashboard.summary.titles = title_kinds.iter().filter_map(|k| self.totals.get(*k)).sum();
        dashboard.summary.episodes = self.totals.get("episode").copied().unwrap_or_default();
        dashboard.summary.audiobooks = self.totals.get("audiobook").copied().unwrap_or_default();
        if dashboard.summary.titles + dashboard.summary.audiobooks == 0 {
            dashboard.empty = Some(if libs.is_empty() {
                DashboardEmpty::NoGrants
            } else {
                DashboardEmpty::NoTitles
            });
            self.dashboard = Some(dashboard);
            return Ok(());
        }
        // Do not repeat the combined shelf when there is only one source.
        let mut rows = Vec::new();
        if f.library_id.is_none() {
            for audio in [false, true] {
                let sources: Vec<_> = self
                    .libraries
                    .iter()
                    .filter(|l| l.roots > 0 && (l.kind == "audiobooks") == audio)
                    .collect();
                if sources.len() < 2 {
                    continue;
                }
                for lib in sources.into_iter().take(24) {
                    let name = if audio { "audiobooks" } else { group.name() };
                    let mut row = DashboardSection::new(
                        &format!("library-{}", lib.id),
                        &lib.name,
                        if audio {
                            HomeLayout::Squares
                        } else {
                            HomeLayout::Posters
                        },
                        lib.roots,
                    )
                    .say(Heading::name(&lib.name).say)
                    .more("library", name, Some(lib.id));
                    row.shelf = lib.id.to_string();
                    rows.push((lib.id, row));
                }
            }
        }
        // The parts that do not depend on each other are read together, and
        // added to the page in their order.
        let audiobooks = dashboard.summary.audiobooks > 0;
        let order = collection_order(None, None)?;
        let continuing = async {
            let mut totals = BTreeMap::new();
            let mut rows = Vec::new();
            for &(id, title, kind, key) in group.continuing() {
                let ids =
                    progress::continuing(pool, user, libs, &mut totals, &[kind], 0, 24).await?;
                rows.push((id, title, key, ids));
            }
            Ok::<_, ApiError>((totals, rows))
        };
        let recommendations =
            async { Ok::<_, ApiError>(picks(pool, user, libs, group.roots(), 0, 12).await?) };
        let shelves = async {
            let mut rows = Vec::new();
            for audio in [false, true] {
                if audio && !audiobooks {
                    continue;
                }
                let roots = if audio {
                    &["audiobook"][..]
                } else {
                    group.roots()
                };
                let saved = saved_shelf(pool, user, libs, roots, 0, 16).await?;
                let recent = recent_shelf(pool, libs, roots, f.copies.hidden(), 0, 16).await?;
                rows.push((audio, saved, recent));
            }
            Ok::<_, ApiError>(rows)
        };
        let collections = async {
            Ok::<_, ApiError>(
                collection_shelf(pool, libs, group.roots(), 0, 16, &order, &f.copies).await?,
            )
        };
        let recommend = async {
            Ok::<_, ApiError>(match group {
                DashboardGroup::Books => None,
                _ => {
                    let movies = group == DashboardGroup::Movies;
                    Some(recommend::Recommend::load(pool, user, libs, &f.copies, movies).await?)
                }
            })
        };
        let sources = async {
            let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
            Ok::<_, ApiError>(if ids.is_empty() {
                Vec::new()
            } else if group == DashboardGroup::Tv {
                home::recent_shows_by_library(pool, &ids, f.copies.hidden(), 0, 12).await?
            } else {
                library_shelves(pool, &ids, 0, 12, &f.copies).await?
            })
        };
        let (
            (totals, continuing),
            recommendations,
            shelves,
            (collection_total, collections),
            recommend,
            sources,
        ) = tokio::try_join!(
            continuing,
            recommendations,
            shelves,
            collections,
            recommend,
            sources
        )?;
        self.totals.extend(totals);
        for (id, title, key, ids) in continuing {
            let total = self
                .totals
                .get(&format!("in_progress_{key}"))
                .copied()
                .unwrap_or_default();
            dashboard.summary.in_progress += total;
            dashboard.add(
                self,
                DashboardSection::new(id, title, HomeLayout::Continue, total),
                ids,
            );
        }
        if recommendations.eligible > 0 {
            dashboard.roulette = Some(Roulette {
                view: "shuffle",
                filter: "unwatched",
                group,
                library_id: f.library_id,
                limit: 1,
            });
        }
        let (id, title) = if recommendations.personalized {
            ("suggested", "Suggested for you")
        } else {
            ("top-rated", "Top rated")
        };
        dashboard.add(
            self,
            DashboardSection::new(id, title, HomeLayout::Posters, recommendations.total),
            recommendations.items,
        );
        for (audio, (count, kept), items) in shelves {
            let (name, layout, total, id, title, saved) = if audio {
                (
                    "audiobooks",
                    HomeLayout::Squares,
                    dashboard.summary.audiobooks,
                    "audiobooks",
                    "Audiobooks",
                    "saved-audiobooks",
                )
            } else {
                (
                    group.name(),
                    HomeLayout::Posters,
                    dashboard.summary.titles,
                    "recent",
                    "Recently added",
                    "saved",
                )
            };
            dashboard.summary.saved += count;
            dashboard.add(
                self,
                DashboardSection::new(
                    saved,
                    if audio { "Saved audiobooks" } else { "Saved" },
                    layout,
                    count,
                )
                .more("saved", name, f.library_id),
                kept,
            );
            dashboard.add(
                self,
                DashboardSection::new(id, title, layout, total).more("library", name, f.library_id),
                items,
            );
        }
        if let Some(recommend) = recommend {
            // Without a genre match, the Top rated row already holds the
            // highest rated unstarted titles.
            dashboard
                .recommendation_rows(self, pool, f, recommend, recommendations.personalized)
                .await?;
        }
        dashboard.collection_rows(self, collection_total, collections);
        for ((_, row), items) in rows.into_iter().zip(sources) {
            dashboard.add(self, row, items);
        }
        self.dashboard = Some(dashboard);
        Ok(())
    }

    /// One page of a dashboard section, in the order of the row on the dashboard.
    pub(super) async fn dashboard_section(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let group = DashboardGroup::read(f)?;
        let id = f.section.as_deref().unwrap_or_default();
        let (limit, offset, take) = section_window(f);
        let roots = if matches!(id, "audiobooks" | "saved-audiobooks") {
            &["audiobook"][..]
        } else {
            group.roots()
        };
        let shelf = group.continuing().iter().find(|row| row.0 == id);
        let (total, ids) = if let Some(&(_, _, kind, key)) = shelf {
            let ids =
                progress::continuing(pool, user, libs, &mut self.totals, &[kind], offset, take)
                    .await?;
            let total = self.totals.get(&format!("in_progress_{key}"));
            (total.copied().unwrap_or_default(), ids)
        } else {
            match id {
                "suggested" | "top-rated" => {
                    let picks = picks(pool, user, libs, group.roots(), offset, take).await?;
                    (picks.total, picks.items)
                }
                "saved" | "saved-audiobooks" => {
                    saved_shelf(pool, user, libs, roots, offset, take).await?
                }
                "recent" | "audiobooks" => (
                    sqlx::query_scalar(
                        "SELECT count(*) FROM entities WHERE available AND library_id=ANY($1) AND kind=ANY($2)
                         AND id NOT IN (SELECT unnest($3::uuid[]))",
                    )
                    .bind(libs)
                    .bind(roots)
                    .bind(f.copies.hidden())
                    .fetch_one(pool)
                    .await?,
                    recent_shelf(pool, libs, roots, f.copies.hidden(), offset, take).await?,
                ),
                "collections" => {
                    let order = collection_order(f.sort.as_deref(), f.order)?;
                    let (total, rows) =
                        collection_shelf(pool, libs, roots, offset, take, &order, &f.copies)
                            .await?;
                    let collections: Vec<_> = rows
                        .into_iter()
                        .map(|row| DashboardCollection::new(group, f.library_id, row))
                        .collect();
                    let ids = collections.iter().map(|c| c.cover_item_id).collect();
                    self.collections = Some(collections);
                    (total, ids)
                }
                _ if group != DashboardGroup::Books && !id.starts_with("library-") => {
                    let movies = group == DashboardGroup::Movies;
                    let recommend =
                        recommend::Recommend::load(pool, user, libs, &f.copies, movies).await?;
                    let ranked = recommend.section(id).await?;
                    let total = ranked.len() as i64;
                    let page = ranked
                        .into_iter()
                        .skip(offset as usize)
                        .take(take as usize)
                        .collect();
                    (total, page)
                }
                _ => {
                    // A library row names a library of the group inside the request's scope.
                    let library = id
                        .strip_prefix("library-")
                        .and_then(|key| Uuid::parse_str(key).ok())
                        .and_then(|key| self.libraries.iter().find(|l| l.id == key))
                        .filter(|l| libs.contains(&l.id))
                        .ok_or_else(invalid)?;
                    let (total, key) = (library.roots, library.id);
                    let mut rows = if group == DashboardGroup::Tv {
                        home::recent_shows_by_library(pool, &[key], f.copies.hidden(), offset, take)
                            .await?
                    } else {
                        library_shelves(pool, &[key], offset, take, &f.copies).await?
                    };
                    (total, rows.pop().unwrap_or_default())
                }
            }
        };
        self.section_page(f, limit, total, ids);
        if let Some(collections) = &mut self.collections {
            collections.truncate(limit as usize);
        }
        Ok(())
    }

    pub(super) fn finish_dashboard(&mut self) {
        let page = &mut self.0;
        if let Some(collections) = &mut page.collections {
            let shown = page.shelves.get("results");
            collections.retain(|c| shown.is_some_and(|ids| ids.contains(&c.cover_item_id)));
        }
        let Some(dashboard) = &mut page.dashboard else {
            return;
        };
        let records: std::collections::HashMap<_, _> =
            page.items.iter().map(|i| (i.id, i)).collect();
        dashboard
            .collections
            .retain(|c| records.contains_key(&c.cover_item_id));
        dashboard.sections.retain(|s| {
            page.shelves
                .get(&s.shelf)
                .is_some_and(|ids| !ids.is_empty())
        });
        for section in &dashboard.sections {
            if matches!(section.layout, HomeLayout::Collections) {
                continue;
            }
            for id in &page.shelves[&section.shelf] {
                let Some(item) = records.get(id) else {
                    continue;
                };
                let root = if item.kind == "episode" {
                    item.parent_id
                        .and_then(|season| records.get(&season)?.parent_id)
                        .and_then(|id| records.get(&id))
                } else {
                    Some(item)
                };
                if let Some(root) = root
                    && root.playable == Some(true)
                    && !dashboard.hero.contains(&root.id)
                    && (root.display.backdrop.is_some()
                        || (dashboard.group == DashboardGroup::Books && root.display.has_cover()))
                {
                    dashboard.hero.push(root.id);
                    if dashboard.hero.len() == 5 {
                        return;
                    }
                }
            }
        }
    }
}
