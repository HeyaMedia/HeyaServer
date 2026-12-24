//! Files that an administrator assigned by hand. The choice is a detail row of
//! the file, so it follows the file through moves and rescans and wins over
//! the name and the tags.

use std::{collections::HashMap, path::Path};

use anyhow::Result;
use heya_metadata_client::{Client, api::LinkQuery};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

use super::{
    Kind,
    catalog::{self, artist_key, namesake_key},
    deferred, inventory,
    parse::{self, Entry},
    scan,
    sidecar::Ids,
};

const KEY: &str = "assigned";
// Reasons that an assignment settles. Media errors stay.
const NAME_ERRORS: [&str; 5] = [
    "unrecognized_name",
    "sidecar_conflict",
    "sidecar_unverified",
    "invalid_sidecar",
    "unmatched_air_date",
];

/// Keys of existing catalog items that a choice puts its file in.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Anchor {
    pub artist: Option<String>,
    /// The movie, series or album.
    pub top: Option<String>,
    pub season: Option<String>,
    /// The episode or track.
    pub leaf: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Choice {
    pub title: String,
    pub year: Option<i32>,
    pub ids: Ids,
    pub season: Option<i32>,
    pub episodes: Vec<i32>,
    pub episode_title: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub track_artist: Option<String>,
    pub disc: Option<i32>,
    pub track: Option<i32>,
    pub part: Option<i32>,
    /// The metadata record that the administrator picked.
    pub provider: Option<Uuid>,
    pub anchor: Anchor,
}

impl Choice {
    fn entry(self) -> Entry {
        Entry {
            title: self.title,
            year: self.year,
            ids: self.ids,
            season: self.season,
            episodes: self.episodes,
            episode_title: self.episode_title,
            creator: self.album_artist,
            album: self.album,
            artist: self.track_artist,
            disc: self.disc,
            track: self.track,
            part: self.part,
            anchor: self.anchor,
            ..Default::default()
        }
    }
}

/// What the name of a file says on its own.
#[derive(Debug, Default, Serialize, schemars::JsonSchema)]
pub(crate) struct Parsed {
    pub title: Option<String>,
    pub year: Option<i32>,
    pub season: Option<i32>,
    pub episodes: Vec<i32>,
    pub absolute: Option<i32>,
    pub disc: Option<i32>,
    pub track: Option<i32>,
}

pub(crate) fn parsed(kind: Kind, path: &str) -> Parsed {
    match parse::identify(kind, path, &HashMap::new(), None).0 {
        Some(entry) => Parsed {
            title: Some(entry.title),
            year: entry.year,
            season: entry.season,
            episodes: entry.episodes,
            absolute: entry.absolute,
            disc: entry.disc,
            track: entry.track,
        },
        None => Parsed::default(),
    }
}

/// A review reason in words.
pub(crate) fn reason_text(code: &str) -> &'static str {
    match code {
        "unrecognized_name" => "Heya could not tell what this file is from its name or tags.",
        "sidecar_conflict" => "A sidecar file disagrees with the file or folder name.",
        "sidecar_unverified" => "A sidecar file could not be confirmed by the file or folder name.",
        "invalid_sidecar" => "A sidecar file could not be read.",
        "unmatched_air_date" => "No episode of the series has this air date.",
        "embedded_title_conflict" => "The files of this item carry different titles.",
        "no_edition_fits" => "No edition of this album has songs of these lengths.",
        "needs_review" | "needs_selection" => {
            "Several records could fit, or the only one is not certain. Pick one."
        }
        "no_match" => "The metadata service found nothing for this.",
        "deleted" => "The metadata record was deleted.",
        "request_expired" => "The suggestions expired. Search again.",
        "candidate_not_found" => "The picked suggestion is no longer offered.",
        "identity_conflict" | "binding_conflict" => {
            "The record found disagrees with the IDs of the file."
        }
        "store_length_differs" => {
            "The store record that the tags name has another length, so it is another recording."
        }
        "store_code_differs" => {
            "The store record that the tags name has another recording code (ISRC)."
        }
        "store_title_differs" => "The store record that the tags name has another title.",
        "store_artist_differs" => "The store record that the tags name credits another artist.",
        "parent_required" | "parent_unmatched" => "The series or artist above it has no match yet.",
        "enrichment_disabled" => "Metadata lookups are off for this library.",
        "missing_lookup_evidence" => "There is not enough to search for.",
        "replacement_pending" | "queued" | "pending" => "A lookup is waiting to run.",
        "ready" => "Matched.",
        "source_changed" => "The file changed while it was read.",
        "invalid_media" => "The file could not be read as media.",
        _ => "The lookup did not finish. Retry it.",
    }
}

/// The saved choices for these files, as the entries to publish.
pub(super) async fn load(conn: &mut PgConnection, files: &[Uuid]) -> Result<HashMap<Uuid, Entry>> {
    Ok(choices(conn, files)
        .await?
        .into_iter()
        .map(|(id, choice)| (id, choice.entry()))
        .collect())
}

pub(crate) async fn choices(
    conn: &mut PgConnection,
    files: &[Uuid],
) -> Result<HashMap<Uuid, Choice>> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT file_id,value FROM library_files_details
         WHERE file_id=ANY($1) AND key=$2 AND ordinal=0",
    )
    .bind(files)
    .bind(KEY)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, value)| Some((id, serde_json::from_str(&value).ok()?)))
        .collect())
}

pub(super) async fn clear_name_errors(conn: &mut PgConnection, files: &[Uuid]) -> Result<()> {
    sqlx::query(
        "UPDATE library_files f SET last_error=NULL WHERE f.id=ANY($1) AND f.last_error=ANY($2)
         AND EXISTS (SELECT FROM library_files_details d WHERE d.file_id=f.id AND d.key=$3)",
    )
    .bind(files)
    .bind(&NAME_ERRORS[..])
    .bind(KEY)
    .execute(conn)
    .await?;
    Ok(())
}

/// Save the choices and publish them in the caller's transaction. The caller
/// has checked that each file is a current primary file of the library.
pub(crate) async fn assign(
    conn: &mut PgConnection,
    library: Uuid,
    choices: &[(Uuid, Choice)],
) -> Result<()> {
    let mut tx = conn.begin().await?;
    scan::lock_library(&mut tx, library).await?;
    for (file, choice) in choices {
        sqlx::query(
            "INSERT INTO library_files_details(file_id,key,ordinal,value) VALUES($1,$2,0,$3)
             ON CONFLICT(file_id,key,ordinal) DO UPDATE SET value=excluded.value",
        )
        .bind(file)
        .bind(KEY)
        .bind(serde_json::to_string(choice)?)
        .execute(&mut *tx)
        .await?;
    }
    let entries: Vec<_> = choices.iter().map(|(file, _)| (*file, None)).collect();
    catalog::apply_entries(&mut tx, library, &entries).await?;
    tx.commit().await?;
    Ok(())
}

/// Remove the choices and publish what the files say on their own again.
/// Returns the files that had one.
pub(crate) async fn unassign(
    conn: &mut PgConnection,
    library: Uuid,
    files: &[Uuid],
) -> Result<Vec<Uuid>> {
    let mut tx = conn.begin().await?;
    scan::lock_library(&mut tx, library).await?;
    let kind: Kind = sqlx::query_scalar("SELECT kind FROM libraries WHERE id=$1")
        .bind(library)
        .fetch_one(&mut *tx)
        .await?;
    let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT f.id,f.library_path_id,f.path FROM library_files f
         JOIN library_files_details d ON d.file_id=f.id AND d.key=$3
         WHERE f.library_id=$1 AND f.id=ANY($2) ORDER BY f.library_path_id,f.id",
    )
    .bind(library)
    .bind(files)
    .bind(KEY)
    .fetch_all(&mut *tx)
    .await?;
    let found: Vec<_> = rows.iter().map(|row| row.0).collect();
    if found.is_empty() {
        return Ok(found);
    }
    // A match picked with the choice must not stay on an item that the file
    // returns to.
    let picked: Vec<String> = choices(&mut tx, &found)
        .await?
        .values()
        .filter_map(|choice| Some(format!("entity:{}", choice.provider?)))
        .collect();
    sqlx::query(
        "WITH RECURSIVE lineage(id) AS (
             SELECT entity_id FROM entity_files WHERE file_id=ANY($1)
             UNION
             SELECT e.parent_id FROM lineage l JOIN entities e ON e.id=l.id
             WHERE e.parent_id IS NOT NULL
         )
         UPDATE entity_metadata m SET review_choice_key=NULL,evidence_fingerprint=NULL
         WHERE m.review_choice_key=ANY($2) AND m.entity_id IN (SELECT id FROM lineage)",
    )
    .bind(&found)
    .bind(picked)
    .execute(&mut *tx)
    .await?;
    // A match that only stayed through a move stays on the way back too.
    sqlx::query(
        "WITH RECURSIVE lineage(id) AS (
             SELECT entity_id FROM entity_files WHERE file_id=ANY($1)
             UNION
             SELECT e.parent_id FROM lineage l JOIN entities e ON e.id=l.id
             WHERE e.parent_id IS NOT NULL
         )
         UPDATE entity_metadata m SET review_choice_key=NULL
         WHERE m.review_choice_key LIKE 'kept:%' AND m.entity_id IN (SELECT id FROM lineage)",
    )
    .bind(&found)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM library_files_details WHERE file_id=ANY($1) AND key=$2")
        .bind(&found)
        .bind(KEY)
        .execute(&mut *tx)
        .await?;
    for group in rows.chunk_by(|a, b| a.1 == b.1) {
        let ids: Vec<_> = group.iter().map(|row| row.0).collect();
        let sidecars = deferred::sidecars(&mut tx, &ids).await?;
        let facts = inventory::facts::load(&mut tx, &ids).await?;
        let mut entries = Vec::with_capacity(group.len());
        for (id, _, path) in group {
            let probe = facts
                .get(id)
                .map(|facts| &facts.probe)
                .filter(|probe| probe.as_object().is_some_and(|map| !map.is_empty()));
            // Music and books wait for their tags.
            if probe.is_none() && !matches!(kind, Kind::Movies | Kind::Tv | Kind::Anime) {
                sqlx::query(
                    "UPDATE library_files SET inspection_pending=true,probed_at=NULL WHERE id=$1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
                entries.push((*id, None));
                continue;
            }
            let (entry, issue) = parse::identify(kind, path, &sidecars, probe);
            let issue = issue.or(entry.is_none().then_some("unrecognized_name"));
            sqlx::query("UPDATE library_files SET last_error=$2 WHERE id=$1")
                .bind(id)
                .bind(issue)
                .execute(&mut *tx)
                .await?;
            entries.push((*id, entry));
        }
        catalog::apply_entries(&mut tx, library, &entries).await?;
    }
    tx.commit().await?;
    Ok(found)
}

/// The artist of a choice. Without a `key` the name decides, as for a file
/// that nobody assigned.
pub(crate) struct Artist {
    pub key: Option<String>,
    pub name: String,
    /// The artist record to match the artist to.
    pub record: Option<Uuid>,
}

impl Artist {
    pub(crate) fn named(name: String) -> Self {
        Self {
            key: None,
            name,
            record: None,
        }
    }

    pub(crate) fn apply(&self, choice: &mut Choice) {
        choice.album_artist = Some(self.name.clone());
        choice.anchor.artist.clone_from(&self.key);
    }
}

/// The first artist that a record credits, other than a featured one, with its
/// artist record.
pub(crate) async fn credit(
    client: &Client,
    record: Uuid,
) -> heya_metadata_client::Result<Option<(Option<Uuid>, String)>> {
    let query = LinkQuery {
        relation: Some("artist_credit".into()),
        ..Default::default()
    };
    let page = client.links(record, &query).await?;
    Ok(page
        .links
        .into_iter()
        .find(|link| {
            !link
                .role
                .as_deref()
                .is_some_and(|role| role.eq_ignore_ascii_case("featured"))
        })
        .map(|link| (link.entity_id, link.title)))
}

/// An artist of this library that a person picked.
pub(crate) async fn local(pool: &PgPool, library: Uuid, id: Uuid) -> sqlx::Result<Artist> {
    let (name, key): (String, String) = sqlx::query_as(
        "SELECT title,entity_key FROM entities WHERE id=$1 AND library_id=$2 AND kind='artist'",
    )
    .bind(id)
    .bind(library)
    .fetch_one(pool)
    .await?;
    Ok(Artist {
        key: Some(key),
        name,
        record: None,
    })
}

/// The artist for an artist record: the one that already has it, else the one
/// of that name without a match, else a new one.
pub(crate) async fn of_record(
    pool: &PgPool,
    library: Uuid,
    record: Uuid,
    name: String,
) -> sqlx::Result<Artist> {
    let matched: Option<(String, String)> = sqlx::query_as(
        "SELECT e.title,e.entity_key FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.library_id=$1 AND e.kind='artist'
           AND (m.provider_entity_key=$2 OR m.review_choice_key=$3)
         ORDER BY e.available DESC,e.id LIMIT 1",
    )
    .bind(library)
    .bind(record)
    .bind(format!("entity:{record}"))
    .fetch_optional(pool)
    .await?;
    if let Some((title, key)) = matched {
        return Ok(Artist {
            key: Some(key),
            name: title,
            record: Some(record),
        });
    }
    // An artist without a match comes first, then the one the name alone
    // leads to.
    let namesake: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT e.title,e.entity_key,
             m.provider_entity_key IS NOT NULL OR m.review_choice_key IS NOT NULL AS matched
         FROM entities e LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.library_id=$1 AND e.kind='artist' AND e.available
           AND lower(btrim(e.title))=lower(btrim($2))
         ORDER BY matched,e.entity_key<>$3,e.id LIMIT 1",
    )
    .bind(library)
    .bind(&name)
    .bind(artist_key(&name))
    .fetch_optional(pool)
    .await?;
    let (key, name) = match namesake {
        None => (None, name),
        Some((title, key, false)) => (Some(key), title),
        Some((_, _, true)) => (Some(namesake_key(&name, record)), name),
    };
    Ok(Artist {
        key,
        name,
        record: Some(record),
    })
}

/// Whether this library file can be assigned: a video in a video library or a
/// song in a music library.
pub(crate) fn assignable(kind: Kind, path: &str) -> bool {
    inventory::classify(kind, Path::new(path)).is_some_and(|(class, _)| class == "primary")
}
