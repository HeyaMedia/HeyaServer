//! Title actions use the same progress decision as Continue and play intent.
//! Only hydrate the bounded sections selected for this account.
use super::*;

#[derive(Serialize, JsonSchema)]
pub(super) struct VideoDetail {
    item_id: Uuid,
    primary: Option<Primary>,
    previous_id: Option<Uuid>,
    next_id: Option<Uuid>,
    sections: Vec<DetailSection>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum DetailAction {
    Play,
    Resume,
    Replay,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "DetailPrimary")]
struct Primary {
    action: DetailAction,
    item_id: Uuid,
    position_ms: Option<i64>,
    season: Option<i32>,
    number: Option<i32>,
}

impl Primary {
    fn for_item(item: &Item) -> Option<Self> {
        if item.playable != Some(true) {
            return None;
        }
        let (item_id, position_ms, season, number) = match &item.next {
            Some(progress::NextItem::Episode(e)) => (e.id, Some(e.position), e.season, e.number),
            _ if matches!(item.kind.as_str(), "movie" | "episode") => {
                (item.id, item.resume_position, item.season, item.number)
            }
            _ => return None,
        };
        let action = if item.finished == Some(true) {
            DetailAction::Replay
        } else if position_ms != Some(0) {
            // A saved part can be resumed even if a preceding part has no duration.
            DetailAction::Resume
        } else {
            DetailAction::Play
        };
        Some(Self {
            action,
            item_id,
            position_ms,
            season,
            number,
        })
    }
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum DetailLayout {
    Seasons,
    Episodes,
    Cast,
    Extras,
    Posters,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "view", rename_all = "snake_case")]
enum DetailDestination {
    Library {
        group: &'static str,
        sort: &'static str,
        library_id: Option<Uuid>,
        collection: String,
    },
    Person {
        person: String,
        library_id: Option<Uuid>,
    },
    Detail {
        id: Uuid,
        offset: u32,
        library_id: Option<Uuid>,
    },
}

#[derive(Serialize, JsonSchema)]
struct DetailSection {
    id: &'static str,
    title: String,
    layout: DetailLayout,
    shelf: Option<&'static str>,
    total: i64,
    more: Option<DetailDestination>,
}

impl VideoDetail {
    fn posters(
        &mut self,
        page: &mut Page,
        id: &'static str,
        title: String,
        rows: Vec<(Uuid, i64)>,
        more: Option<DetailDestination>,
    ) {
        let Some(&(_, total)) = rows.first() else {
            return;
        };
        page.put(id, rows.into_iter().map(|(key, _)| key).collect());
        self.sections.push(DetailSection {
            id,
            title,
            layout: DetailLayout::Posters,
            shelf: Some(id),
            total,
            more,
        });
    }

    fn children(&mut self, page: &Page, item: &Item, library_id: Option<Uuid>) {
        let single = matches!(item.kind.as_str(), "tv" | "anime") && item.children == 1;
        let (id, title, layout, shelf, total) = match item.kind.as_str() {
            "tv" | "anime"
                if single && item.total_count.unwrap_or(0) <= i64::from(DETAIL_LIMIT) =>
            {
                (
                    "episodes",
                    "Episodes",
                    DetailLayout::Episodes,
                    "previews",
                    item.total_count.unwrap_or(0),
                )
            }
            "tv" | "anime" => (
                "seasons",
                "Seasons",
                DetailLayout::Seasons,
                "children",
                item.children,
            ),
            "season" => (
                "episodes",
                "Episodes",
                DetailLayout::Episodes,
                "children",
                item.children,
            ),
            _ => return,
        };
        if !page.shelves.get(shelf).is_some_and(|ids| !ids.is_empty()) {
            return;
        }
        self.sections.insert(
            0,
            DetailSection {
                id,
                title: title.into(),
                layout,
                shelf: Some(shelf),
                total,
                more: page.next_offset.map(|offset| DetailDestination::Detail {
                    id: item.id,
                    offset,
                    library_id,
                }),
            },
        );
    }
}

impl Page {
    pub(super) async fn video_sections(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        f: &Browse,
        kind: &str,
        links: &Value,
    ) -> Result<(), ApiError> {
        if !matches!(kind, "movie" | "tv" | "anime" | "season" | "episode") {
            return Ok(());
        }
        let id = f.id.ok_or_else(invalid)?;
        let mut detail = VideoDetail {
            item_id: id,
            primary: None,
            previous_id: None,
            next_id: None,
            sections: Vec::new(),
        };
        if matches!(kind, "movie" | "tv" | "anime") {
            for (key, field, title, layout) in [
                ("cast", "cast", "Cast", DetailLayout::Cast),
                ("extras", "clips", "Extras", DetailLayout::Extras),
            ] {
                if let Some(list) = links[field].as_array().filter(|list| !list.is_empty()) {
                    detail.sections.push(DetailSection {
                        id: key,
                        title: title.into(),
                        layout,
                        shelf: None,
                        total: list.len() as i64,
                        more: None,
                    });
                }
            }
            let group = if kind == "movie" { "movies" } else { "tv" };
            let roots = kinds(Some(group))?;
            if let Some(key) = links["collection"]["id"]
                .as_str()
                .filter(|s| (1..=256).contains(&s.len()))
            {
                let rows = sqlx::query_as::<_, (Uuid, i64)>(
                    "SELECT id, count(*) OVER () FROM browse_item
                     WHERE library_id=ANY($1) AND kind=ANY($2) AND collection_id=$3
                     ORDER BY year NULLS LAST,id LIMIT 16",
                )
                .bind(libs)
                .bind(&roots)
                .bind(key)
                .fetch_all(pool)
                .await?;
                if rows.len() > 1 {
                    detail.posters(
                        self,
                        "collection",
                        links["collection"]["label"]
                            .as_str()
                            .unwrap_or("Collection")
                            .into(),
                        rows,
                        Some(DetailDestination::Library {
                            group,
                            sort: "oldest",
                            library_id: f.library_id,
                            collection: key.into(),
                        }),
                    );
                }
            }

            // Match directing or creating credits, not guest appearances.
            if let Some((person, name)) =
                links["crew"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find_map(|c| {
                        let job = c["job"].as_str()?.to_ascii_lowercase();
                        let person = c["person"].as_str()?;
                        (matches!(job.as_str(), "director" | "co-director" | "creator")
                            && (1..=256).contains(&person.len()))
                        .then_some((person, c["name"].as_str()?))
                    })
            {
                let rows = sqlx::query_as(
                    "SELECT b.id, count(*) OVER () FROM browse_item b
                     WHERE b.library_id=ANY($1) AND b.kind=ANY($2) AND b.id<>$3
                     AND EXISTS (SELECT FROM browse_credit c
                       WHERE c.entity_id=b.credit_entity AND c.language=b.credit_language
                         AND c.person=$4 AND c.department='crew'
                         AND lower(c.credit->>'job') IN ('director','co-director','creator'))
                     ORDER BY b.year DESC NULLS LAST,b.id DESC LIMIT 16",
                )
                .bind(libs)
                .bind(&roots)
                .bind(id)
                .bind(person)
                .fetch_all(pool)
                .await?;
                detail.posters(
                    self,
                    "director",
                    format!("More from {name}"),
                    rows,
                    Some(DetailDestination::Person {
                        person: person.into(),
                        library_id: f.library_id,
                    }),
                );
            }

            let related = self.shelves.entry("related".into()).or_default();
            related.retain(|key| *key != id);
            related.truncate(16);
            if related.is_empty() {
                *related = sqlx::query_scalar(
                    "SELECT b.id FROM browse_item seed JOIN browse_item b ON b.genres && seed.genres
                     WHERE seed.id=$1 AND b.id<>seed.id AND b.library_id=ANY($2) AND b.kind=ANY($3)
                     ORDER BY (SELECT count(*) FROM unnest(seed.genres) g WHERE g=ANY(b.genres)) DESC,
                         b.rating DESC NULLS LAST,b.id LIMIT 16",
                ).bind(id).bind(libs).bind(&roots).fetch_all(pool).await?;
            }
            if !related.is_empty() {
                detail.sections.push(DetailSection {
                    id: "related",
                    title: "More like this".into(),
                    layout: DetailLayout::Posters,
                    shelf: Some("related"),
                    total: related.len() as i64,
                    more: None,
                });
            }
        }
        self.detail = Some(detail);
        Ok(())
    }

    pub(super) fn finish_detail(&mut self, library_id: Option<Uuid>) -> Result<(), ApiError> {
        let Some(mut detail) = self.detail.take() else {
            return Ok(());
        };
        let item = self
            .items
            .iter()
            .find(|row| row.id == detail.item_id)
            .ok_or_else(hidden)?;
        detail.primary = Primary::for_item(item);
        detail.previous_id = item.previous_id;
        detail.next_id = item.next_id;
        detail
            .sections
            .retain(|s| s.shelf.is_none_or(|key| !self.shelves[key].is_empty()));
        detail.children(self, item, library_id);
        self.detail = Some(detail);
        Ok(())
    }
}
