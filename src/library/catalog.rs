//! Materialize the local hierarchy from the processed file inventory.
use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use heya_metadata_client::api::{Discovery, Hints};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, types::Json};
use uuid::Uuid;

use super::{Kind, Library, books, sidecar::Ids};

#[derive(sqlx::FromRow)]
struct Entry {
    file_id: Uuid,
    title: String,
    year: Option<i32>,
    creator: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    disc: Option<i32>,
    track: Option<i32>,
    part: Option<i32>,
    season: Option<i32>,
    episodes: Vec<i32>,
    absolute: Option<i32>,
    episode_title: Option<String>,
    ids: Json<Ids>,
    book_probe: Option<Json<serde_json::Value>>,
}

#[derive(Serialize)]
struct Item {
    id: Uuid,
    kind: &'static str,
    key: String,
    #[serde(skip)]
    parent: Option<String>,
    parent_id: Option<Uuid>,
    title: String,
    creator: Option<String>,
    disc: Option<i32>,
    number: Option<i32>,
    absolute: Option<i32>,
    year: Option<i32>,
    ids: Ids,
    #[serde(skip)]
    edition_conflict: bool,
    #[serde(skip)]
    book: Option<Box<books::Evidence>>,
    #[serde(skip)]
    sources: BTreeMap<Uuid, i32>,
}

#[derive(Default)]
struct Plan(BTreeMap<String, Item>, HashMap<String, HashSet<Uuid>>);

// Album sidecars can supply different subsets of the same artist's IDs.
// Never infer a missing ID when the library contains conflicting owners.
fn reconcile_artists(entries: &mut [Entry]) {
    let mut claims: HashMap<String, Option<Ids>> = HashMap::new();
    for entry in entries.iter() {
        let Some(creator) = &entry.creator else {
            continue;
        };
        let ids = claims
            .entry(creator.to_lowercase())
            .or_insert_with(|| Some(Ids::new()));
        for key in ["musicbrainz_artist", "itunes_artist"] {
            if let Some(value) = entry.ids.get(key)
                && let Some(map) = ids
                && map
                    .insert(key.into(), value.clone())
                    .is_some_and(|v| v != *value)
            {
                *ids = None;
            }
        }
    }
    for entry in entries {
        if let Some(creator) = &entry.creator
            && let Some(Some(ids)) = claims.get(&creator.to_lowercase())
        {
            entry.ids.0.extend(ids.clone());
        }
    }
}

impl Plan {
    fn add(
        &mut self,
        entry: &Entry,
        kind: &'static str,
        parent: Option<&str>,
        title: &str,
        number: Option<i32>,
        mut ids: Ids,
    ) -> String {
        let creator = match kind {
            "track" => entry.artist.clone().or_else(|| entry.creator.clone()),
            "artist" => None,
            _ => entry.creator.clone(),
        };
        let year = if kind == "artist" { None } else { entry.year };
        let identity = match kind {
            "season" | "episode" => json!(number),
            "track" => json!([entry.disc, entry.track, title.to_lowercase(), creator]),
            "album" => match ids.get("apple").or_else(|| ids.get("musicbrainz")) {
                Some(id) => json!(id),
                None => json!([title.to_lowercase(), year]),
            },
            _ if !ids.is_empty() => json!(
                ids.get_key_value("tmdb")
                    .or_else(|| ids.get_key_value("musicbrainz"))
                    .or_else(|| ids.get_key_value("imdb"))
                    .or_else(|| ids.first_key_value())
            ),
            _ => json!([title.to_lowercase(), year, creator]),
        };
        let mut key = hex::encode(Sha256::digest(
            json!([kind, parent, identity]).to_string().as_bytes(),
        ));
        // Title and year alone do not prove that two independent films are
        // editions. Reserve the existing key for its previous source(s), even
        // when a new path sorts first. Explicit numbered parts stay together.
        if kind == "movie" && entry.part.is_none() && ids.is_empty() {
            let individual = hex::encode(Sha256::digest(json!([key,entry.file_id]).to_string().as_bytes()));
            if self.1.contains_key(&individual) || self.1.get(&key).map_or_else(
                || self.0.contains_key(&key), |files| !files.contains(&entry.file_id),
            ) {
                key = individual;
            }
        }
        let item = self.0.entry(key.clone()).or_insert_with(|| Item {
            id: Uuid::nil(),
            kind,
            key: key.clone(),
            parent: parent.map(str::to_owned),
            parent_id: None,
            title: title.into(),
            creator,
            disc: if kind == "track" { entry.disc } else { None },
            number,
            absolute: None,
            year,
            ids: Ids::new(),
            edition_conflict: false,
            book: None,
            sources: BTreeMap::new(),
        });
        if let Some(probe) = entry.book_probe.as_deref() {
            let evidence = item.book.get_or_insert_with(|| Box::new(books::Evidence::new(kind)));
            evidence.observe(
                title,
                entry.creator.as_deref(),
                entry.year,
                &ids,
                probe,
            );
        }
        let edition = ids.remove("musicbrainz_release");
        let previous_edition = item.ids.remove("musicbrainz_release");
        if ids.len() > item.ids.len() {
            item.title = title.to_owned();
            item.ids = ids;
        }
        // Several local pressings can share a release-group identity.
        item.edition_conflict |= previous_edition
            .as_ref()
            .zip(edition.as_ref())
            .is_some_and(|(a, b)| a != b);
        if !item.edition_conflict
            && let Some(edition) = previous_edition.or(edition)
        {
            item.ids.insert("musicbrainz_release".to_owned(), edition);
        }
        if kind == "episode"
            && entry.episodes.as_slice() == number.as_slice()
            && let Some(n) = entry.absolute.filter(|n| *n > 0)
        {
            item.absolute = Some(match item.absolute {
                Some(previous) if previous != n => 0,
                _ => n,
            });
        }
        item.sources.insert(entry.file_id, entry.part.unwrap_or(1));
        key
    }

    fn observe(&mut self, kind: Kind, e: Entry) {
        let claims = |fields: &[(&str, &str)]| -> Ids {
            fields
                .iter()
                .filter_map(|(from, to)| Some((to.to_string(), e.ids.get(*from)?.clone())))
                .collect()
        };
        match kind {
            Kind::Movies | Kind::Books | Kind::Audiobooks => {
                let name = match kind {
                    Kind::Movies => "movie",
                    Kind::Books => "book",
                    _ => "audiobook",
                };
                self.add(&e, name, None, &e.title, None, e.ids.0.clone());
            }
            Kind::Music => {
                let Some(creator) = &e.creator else {
                    return;
                };
                let artist = self.add(
                    &e,
                    "artist",
                    None,
                    creator,
                    None,
                    claims(&[
                        ("musicbrainz_artist", "musicbrainz"),
                        ("itunes_artist", "apple"),
                    ]),
                );
                let album = self.add(
                    &e,
                    "album",
                    Some(&artist),
                    e.album.as_deref().unwrap_or(&e.title),
                    None,
                    claims(&[
                        ("musicbrainz_release_group", "musicbrainz"),
                        ("musicbrainz_album", "musicbrainz_release"),
                        ("itunes_album", "apple"),
                    ]),
                );
                self.add(
                    &e,
                    "track",
                    Some(&album),
                    &e.title,
                    e.track,
                    claims(&[("musicbrainz_track", "musicbrainz")]),
                );
            }
            Kind::Tv | Kind::Anime => {
                let series = self.add(
                    &e,
                    if kind == Kind::Anime { "anime" } else { "tv" },
                    None,
                    &e.title,
                    None,
                    e.ids.0.clone(),
                );
                let order = |number: Option<i32>| -> Ids {
                    let mut ids = Ids::new();
                    if let (Some(show), Some(season)) = (e.ids.get("tmdb"), e.season) {
                        let mut path = format!("{show}/{season}");
                        if let Some(n) = number {
                            path.push_str(&format!("/{n}"));
                        }
                        ids.insert("tmdb_order".into(), path);
                    }
                    ids
                };
                let label = match e.season {
                    Some(0) => "Specials".to_owned(),
                    Some(n) => format!("Season {n}"),
                    None => "Absolute order".to_owned(),
                };
                let season = self.add(&e, "season", Some(&series), &label, e.season, order(None));
                let numbers = if e.episodes.is_empty() {
                    e.absolute.into_iter().collect()
                } else {
                    e.episodes.clone()
                };
                for n in numbers {
                    let title = e
                        .episode_title
                        .as_ref()
                        .filter(|_| e.episodes.len() <= 1)
                        .cloned()
                        .unwrap_or_else(|| format!("Episode {n}"));
                    self.add(
                        &e,
                        "episode",
                        Some(&season),
                        &title,
                        Some(n),
                        order(Some(n)),
                    );
                }
            }
        }
    }
}

impl Item {
    fn evidence(&self, upstream: bool) -> Option<Discovery> {
        let remote = match self.kind {
            "book" | "audiobook" => return self.book.as_ref()?.discovery(),
            "episode" | "season" => return None,
            "album" | "track" if self.ids.is_empty() => return None,
            "track" => "recording",
            // Storefront IDs point to editions. A MusicBrainz release-group
            // claim, when present, stays the canonical album identity.
            "album" if !self.ids.contains_key("musicbrainz") => "release",
            "album" => "release_group",
            k => k,
        };
        let mut ids = self.ids.clone();
        if let Some(edition) = ids.remove("musicbrainz_release")
            && remote == "release"
        {
            ids.insert("musicbrainz".into(), edition);
        }
        ids.retain(|_, v| !v.is_empty() && v.len() <= 128);
        // An AniDB ID can refer to a single cour. Keep it in the local
        // inventory, but do not require a series to own one entry's ID.
        if remote == "anime"
            && ["tmdb", "tvdb", "tvmaze"]
                .iter()
                .any(|key| ids.contains_key(*key))
        {
            ids.remove("anidb");
        }
        if matches!(self.kind, "album" | "track") && ids.is_empty() {
            return None;
        }
        // AniDB identifies an entry rather than a whole series. Keep the
        // claim for local resolution and supply a search name on a miss.
        let anime_search = upstream && remote == "anime" && ids.keys().all(|id| id == "anidb");
        let query = ((ids.is_empty() || anime_search) && self.title.len() <= 256)
            .then(|| self.title.clone());
        if ids.is_empty() && query.is_none() {
            return None;
        }
        let hints = self
            .creator
            .clone()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map(|artist| Hints {
                artist: Some(artist),
                ..Default::default()
            });
        Some(Discovery {
            kind: remote.to_owned(),
            ids,
            query,
            year: self.year,
            language: Some("en-US".to_owned()),
            upstream: upstream && !matches!(self.kind, "album" | "track"),
            hints,
        })
    }
}

#[derive(Serialize)]
struct Link {
    item_id: Uuid,
    file_id: Uuid,
    position: i32,
}

pub async fn publish(conn: &mut PgConnection, library: &Library, dirty: bool) -> Result<()> {
    let (indexed, enrich, upstream): (bool, bool, bool) =
        sqlx::query_as("SELECT indexed,enrich,upstream FROM library WHERE id=$1 FOR UPDATE")
            .bind(library.id)
            .fetch_one(&mut *conn)
            .await?;
    if indexed && !dirty {
        return Ok(());
    }
    let mut entries = sqlx::query_as::<_, Entry>(
        "SELECT e.*, CASE
           WHEN $2='books' THEN CASE WHEN jsonb_typeof(f.probe)='object'
             THEN f.probe - 'spine' ELSE '{}'::jsonb END
           WHEN $2='audiobooks' THEN coalesce(f.probe->'book','{}') || jsonb_build_object(
             'album',f.probe#>'{music,tags,album,0}',
             'albumartist',f.probe#>'{music,tags,albumartist,0}',
             'date',f.probe#>'{music,tags,date,0}')
         END AS book_probe
         FROM library_entry e JOIN library_file f ON f.id=e.file_id
         WHERE f.library_id=$1 AND f.class='primary' AND f.missing_since IS NULL AND NOT f.retired ORDER BY f.path",
    )
    .bind(library.id)
    .bind(enrich.then_some(library.kind))
    .fetch_all(&mut *conn)
    .await?;
    let mut plan = Plan::default();
    if library.kind == Kind::Music {
        reconcile_artists(&mut entries);
    }
    type PreviousItem = (String, Uuid, String, Option<i32>, Vec<Uuid>);
    let old: Vec<PreviousItem> = sqlx::query_as(
        "SELECT i.key,i.id,i.kind,i.number,coalesce(array_agg(s.file_id ORDER BY s.file_id)
         FILTER(WHERE s.file_id IS NOT NULL),'{}') FROM media_item i
         LEFT JOIN media_source s ON s.item_id=i.id WHERE library_id=$1 GROUP BY i.id",
    )
    .bind(library.id)
    .fetch_all(&mut *conn)
    .await?;
    if library.kind == Kind::Movies {
        for (key, _, _, _, files) in &old {
            if !files.is_empty() {
                plan.1.insert(key.clone(), files.iter().copied().collect());
            }
        }
    }
    for e in entries {
        plan.observe(library.kind, e);
    }
    drop(plan.1);
    let mut identities = HashMap::new();
    let mut by_files = HashMap::new();
    for (key, id, kind, number, files) in old {
        if !files.is_empty() && !plan.0.contains_key(&key) {
            by_files.entry((kind, number, files))
                .and_modify(|candidate| *candidate = None)
                .or_insert(Some(id));
        }
        identities.insert(key, id);
    }
    // Existing identities win. A rename can change the parsed title while keeping
    // the same set of files, kind and episode number.
    let mut active = HashSet::new();
    for item in plan.0.values_mut() {
        item.id = identities
            .get(&item.key)
            .copied()
            .or_else(|| {
                by_files.remove(&(
                    item.kind.to_owned(),
                    item.number,
                    item.sources.keys().copied().collect(),
                )).flatten()
            })
            .unwrap_or_else(Uuid::new_v4);
        active.insert(item.id);
        identities.insert(item.key.clone(), item.id);
    }
    let mut links = Vec::new();
    let mut requests = Vec::new();
    for item in plan.0.values_mut() {
        item.parent_id = item.parent.as_ref().map(|k| identities[k]);
        for (&file_id, &position) in &item.sources {
            links.push(Link {
                item_id: item.id,
                file_id,
                position,
            });
        }
        if enrich && let Some(evidence) = item.evidence(upstream) {
            requests.push((item.id, evidence));
        }
    }
    let items = plan.0.into_values().collect::<Vec<_>>();
    let mut scopes = HashSet::new();
    for batch in items.chunks(500) {
        let changed: Vec<(Uuid, Option<Uuid>, String)> = sqlx::query_as(
            "INSERT INTO media_item AS i (id,library_id,key,kind,parent_id,title,creator,year,disc,number,ids,absolute)
             SELECT id,$1,key,kind,parent_id,title,creator,year,disc,number,ids,absolute
             FROM jsonb_to_recordset($2)
             AS x(id uuid,key text,kind text,parent_id uuid,title text,creator text,year int,disc int,
                  number int,ids jsonb,absolute int)
             ON CONFLICT(id) DO UPDATE SET key=excluded.key,parent_id=excluded.parent_id,title=excluded.title,
               creator=excluded.creator,year=excluded.year,disc=excluded.disc,number=excluded.number,
               ids=excluded.ids,absolute=excluded.absolute,available=true
             WHERE i IS DISTINCT FROM excluded
             RETURNING id,parent_id,kind",
        )
        .bind(library.id)
        .bind(Json(batch))
        .fetch_all(&mut *conn)
        .await?;
        if enrich {
            for (id, parent, kind) in changed {
                scopes.extend(parent);
                if matches!(kind.as_str(), "season" | "album") {
                    scopes.insert(id);
                }
            }
        }
    }
    for batch in identities.values().filter(|id| !active.contains(*id)).copied().collect::<Vec<_>>().chunks(500) {
        sqlx::query("UPDATE media_item SET available=false WHERE library_id=$1 AND available AND id=ANY($2)")
            .bind(library.id).bind(batch).execute(&mut *conn).await?;
    }
    sqlx::query(
        "CREATE TEMP TABLE current_source (LIKE media_source INCLUDING INDEXES) ON COMMIT DROP",
    )
    .execute(&mut *conn)
    .await?;
    for batch in links.chunks(1000) {
        sqlx::query(
            "INSERT INTO current_source SELECT * FROM jsonb_to_recordset($1)
             AS x(item_id uuid,file_id uuid,position integer)",
        )
        .bind(Json(batch))
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query("DELETE FROM media_source s USING media_item i WHERE s.item_id=i.id AND i.library_id=$1
            AND NOT EXISTS(SELECT FROM current_source c WHERE c.item_id=s.item_id AND c.file_id=s.file_id)")
        .bind(library.id).execute(&mut *conn).await?;
    sqlx::query("INSERT INTO media_source AS s SELECT * FROM current_source
        ON CONFLICT(item_id,file_id) DO UPDATE SET position=excluded.position WHERE s.position<>excluded.position")
        .execute(&mut *conn).await?;
    crate::metadata::enqueue_library(conn, requests).await?;
    if !scopes.is_empty() {
        let mut scopes = scopes.into_iter().collect::<Vec<_>>();
        scopes.sort_unstable();
        for batch in scopes.chunks(500) {
            crate::metadata::queue_hierarchy(conn, batch.to_vec()).await?;
        }
    }
    sqlx::query("UPDATE library SET indexed=true WHERE id=$1")
        .bind(library.id)
        .execute(conn)
        .await?;
    Ok(())
}
