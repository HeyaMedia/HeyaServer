//! Title actions use the same progress decision as Continue and play intent.
//! Only hydrate the bounded sections selected for this account.
use super::*;
use crate::http::say::{Heading, Say};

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
            _ if matches!(item.kind.as_str(), "movie" | "episode" | "music_video") => {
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
    title: std::borrow::Cow<'static, str>,
    /// The title for other languages. Null when it has no value inside.
    title_say: Option<Say>,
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
        title: Heading,
        rows: Vec<(Uuid, i64)>,
        more: Option<DetailDestination>,
    ) {
        let Some(&(_, total)) = rows.first() else {
            return;
        };
        page.put(id, rows.into_iter().map(|(key, _)| key).collect());
        self.sections.push(DetailSection {
            id,
            title: title.title,
            title_say: title.say,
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
                title_say: None,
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

pub(super) async fn catalog_links(pool: &PgPool, id: Uuid, links: &mut Value) -> sqlx::Result<()> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT c.role,jsonb_agg(jsonb_strip_nulls(jsonb_build_object(
            'person',p.id,'name',p.name,'photo',p.photo,'character',c.character,'job',c.job,
            'department',c.department)) ORDER BY c.rank)
         FROM (
             SELECT *,row_number() OVER (PARTITION BY role ORDER BY ordinal,person_id,job,character,department) AS rank
             FROM item_credits WHERE credit_type='person' AND entity_id=$1 AND role IN ('cast','crew')
         ) c JOIN people p ON p.id=c.person_id
         WHERE c.rank<=CASE c.role WHEN 'cast' THEN 60 ELSE 40 END GROUP BY c.role",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    if !links.is_object() {
        *links = serde_json::json!({});
    }
    let details = links.as_object_mut().unwrap();
    for key in ["cast", "crew", "collection"] {
        details.remove(key);
    }
    details.extend(rows.into_iter().map(|(role, mut credits)| {
        super::super::credit_portraits(&mut credits);
        (role, credits)
    }));
    let collection: Option<(String, String)> = sqlx::query_as(
        "SELECT coalesce(l.collection_key,l.id::text),l.name FROM lists l JOIN list_items m ON l.origin='saved' AND m.origin='saved' AND m.list_id=l.id
         WHERE l.type='collection' AND l.name IS NOT NULL AND m.entity_id=$1
         ORDER BY NOT EXISTS(SELECT FROM collection_orders o WHERE o.category='viewing' AND o.list_id=l.id),
                  l.collection_key IS NULL,l.id LIMIT 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    if let Some((id, label)) = collection {
        details.insert(
            "collection".into(),
            serde_json::json!({ "id": id, "label": label }),
        );
    }
    Ok(())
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
                        title_say: None,
                        layout,
                        shelf: None,
                        total: list.len() as i64,
                        more: None,
                    });
                }
            }
            let group = if kind == "movie" { "movies" } else { "tv" };
            let root_kind = if kind == "movie" { "movie" } else { "series" };
            if let Some(key) = links["collection"]["id"].as_str() {
                let rows = sqlx::query_as::<_, (Uuid, i64)>(sqlx::AssertSqlSafe(format!(
                    "SELECT b.id,count(*) OVER () FROM lists l JOIN list_items m ON l.origin='saved' AND m.origin='saved' AND m.list_id=l.id
                     JOIN entities b ON b.id=m.entity_id
                     WHERE l.type='collection' AND coalesce(l.collection_key,l.id::text)=$2
                       AND b.available AND b.library_id=ANY($1){}
                     -- A viewing order and a hand-made list say their order. An automatic
                     -- collection is by year: its positions are the order of arrival.
                     ORDER BY CASE WHEN l.collection_key IS NULL
                             OR EXISTS(SELECT FROM collection_orders o WHERE o.category='viewing' AND o.list_id=l.id) THEN m.position END,
                         b.year NULLS LAST,m.position,b.id LIMIT 16",
                    f.copies.age_condition("b")
                )))
                .bind(libs)
                .bind(key)
                .fetch_all(pool)
                .await?;
                if rows.len() > 1 {
                    detail.posters(
                        self,
                        "collection",
                        links["collection"]["label"]
                            .as_str()
                            .map_or("Collection".into(), Heading::name),
                        rows,
                        Some(DetailDestination::Library {
                            group,
                            sort: "oldest",
                            library_id: f.library_id,
                            collection: key.to_string(),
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
                        let person = Uuid::parse_str(c["person"].as_str()?).ok()?;
                        matches!(job.as_str(), "director" | "co-director" | "creator")
                            .then_some((person, c["name"].as_str()?))
                    })
            {
                let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT b.id,count(*) OVER () FROM entities b
                     WHERE b.available AND b.library_id=ANY($1) AND b.kind=$2 AND b.id<>$3{}
                     AND EXISTS (SELECT FROM item_credits c WHERE c.credit_type='person' AND c.entity_id=b.id AND c.person_id=$4
                         AND c.role='crew' AND lower(c.job) IN ('director','co-director','creator'))
                     ORDER BY {} DESC NULLS LAST,b.id DESC LIMIT 16",
                    f.copies.age_condition("b"),
                    "b.year",
                )))
                .bind(libs)
                .bind(root_kind)
                .bind(id)
                .bind(person)
                .fetch_all(pool)
                .await?;
                detail.posters(
                    self,
                    "director",
                    Heading::one(
                        format!("More from {name}"),
                        "more_from_person",
                        "name",
                        name,
                    ),
                    rows,
                    Some(DetailDestination::Person {
                        person: person.to_string(),
                        library_id: f.library_id,
                    }),
                );
            }

            let related = self.shelves.entry("related".into()).or_default();
            related.retain(|key| *key != id);
            related.truncate(16);
            if related.is_empty() {
                *related = search::similar(pool, libs, f, id, root_kind).await;
            }
            if related.is_empty() {
                *related = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT b.id FROM entities b JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=b.id AND d.key='genre'
                     WHERE b.available AND b.id<>$1 AND b.library_id=ANY($2) AND b.kind=$3{} AND b.id<>ALL($4::uuid[])
                       AND d.value IN (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key='genre')
                     GROUP BY b.id,b.rating ORDER BY count(DISTINCT d.value) DESC,b.rating DESC NULLS LAST,b.id LIMIT 16",
                    f.copies.age_condition("b")
                ))).bind(id).bind(libs).bind(root_kind).bind(f.copies.hidden()).fetch_all(pool).await?;
            }
            if !related.is_empty() {
                detail.sections.push(DetailSection {
                    id: "related",
                    title: "More like this".into(),
                    title_say: None,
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

    pub fn finish_detail(&mut self, library_id: Option<Uuid>) -> Result<(), ApiError> {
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
