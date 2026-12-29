//! Credit the performers of songs that the scan could not name.
use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{alike, artist_key, changes, plan, project, visible};

/// A performer as a tag or a record names it.
pub struct Performer {
    pub name: String,
    pub mbid: Option<Uuid>,
    /// The artist's own record at the metadata service.
    pub record: Option<Uuid>,
}

pub struct Performed {
    pub song: Uuid,
    /// The record that names them, or nothing when the tags do.
    pub source: Option<Uuid>,
    /// None at all takes back what an earlier record said.
    pub performers: Vec<Performer>,
}

struct Artist {
    id: Uuid,
    mbids: BTreeSet<Uuid>,
}

/// The artists of a library, to find a performer among them.
pub struct Artists {
    library: Uuid,
    all: Vec<Artist>,
    names: HashMap<String, BTreeSet<usize>>,
    keys: HashMap<String, usize>,
    records: HashMap<Uuid, usize>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    entity_key: String,
    title: String,
    display_title: String,
    record: Option<Uuid>,
    mbids: Vec<String>,
}

enum Found {
    Here(Uuid),
    New,
    /// Several could be meant, so none is taken.
    Unclear,
}

impl Artists {
    pub async fn load(pool: &PgPool, library: Uuid) -> sqlx::Result<Self> {
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT e.id,e.entity_key,e.title,e.display_title,
                 CASE WHEN m.match_state='ready' THEN m.provider_entity_key END AS record,
                 ARRAY(SELECT d.value FROM entity_fields d
                       WHERE d.field_type='detail' AND d.entity_id=e.id AND d.key='musicbrainz') AS mbids
             FROM entities e LEFT JOIN entity_metadata m ON m.entity_id=e.id
             WHERE e.library_id=$1 AND e.kind='artist' ORDER BY e.available,e.id DESC",
        )
        .bind(library)
        .fetch_all(pool)
        .await?;
        let mut artists = Self {
            library,
            all: Vec::new(),
            names: HashMap::new(),
            keys: HashMap::new(),
            records: HashMap::new(),
        };
        for row in rows {
            let mbids = row
                .mbids
                .iter()
                .filter_map(|id| crate::metadata::tag_mbid(id));
            artists.add(
                row.id,
                row.entity_key,
                [&row.title, &row.display_title],
                mbids.collect(),
                row.record,
            );
        }
        Ok(artists)
    }

    fn add(
        &mut self,
        id: Uuid,
        key: String,
        names: [&str; 2],
        mbids: BTreeSet<Uuid>,
        record: Option<Uuid>,
    ) {
        let at = self.all.len();
        self.all.push(Artist { id, mbids });
        self.keys.insert(key, at);
        for name in names {
            self.names.entry(alike(name)).or_default().insert(at);
        }
        if let Some(record) = record {
            self.records.insert(record, at);
        }
    }

    /// An ID or a record decides. A name alone must mean one artist, and not one
    /// with another ID.
    fn find(&self, performer: &Performer) -> Found {
        if let Some(mbid) = performer.mbid
            && let Some(artist) = self.all.iter().rfind(|a| a.mbids.contains(&mbid))
        {
            return Found::Here(artist.id);
        }
        if let Some(at) = performer.record.and_then(|id| self.records.get(&id)) {
            return Found::Here(self.all[*at].id);
        }
        let named = self.names.get(&alike(&performer.name));
        let mut fitting = named
            .into_iter()
            .flatten()
            .filter(|at| performer.mbid.is_none() || self.all[**at].mbids.is_empty());
        match (fitting.next(), fitting.next()) {
            (Some(at), None) => Found::Here(self.all[*at].id),
            (None, _) if !self.keys.contains_key(&artist_key(&performer.name)) => Found::New,
            _ => Found::Unclear,
        }
    }

    async fn create(&mut self, conn: &mut PgConnection, performer: &Performer) -> Result<Uuid> {
        let title = plan::bounded(&performer.name);
        let key = artist_key(title);
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO entities(library_id,entity_key,kind,title,display_title,sort_title,
                 search_terms,available)
             VALUES($1,$2,'artist',$3,$3,$4,heya_search_fold($3),false) RETURNING id",
        )
        .bind(self.library)
        .bind(&key)
        .bind(title)
        .bind(plan::sort_title(title))
        .fetch_one(&mut *conn)
        .await?;
        sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1) ON CONFLICT DO NOTHING")
            .bind(id)
            .execute(&mut *conn)
            .await?;
        if let Some(mbid) = performer.mbid {
            sqlx::query(
                "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
                 VALUES('detail',$1,'musicbrainz',0,$2)",
            )
            .bind(id)
            .bind(mbid.to_string())
            .execute(conn)
            .await?;
        }
        self.add(
            id,
            key,
            [title, title],
            performer.mbid.into_iter().collect(),
            performer.record,
        );
        Ok(id)
    }
}

/// Write these performers, in place of any that an earlier record gave. Gives
/// the songs left alone, as an artist of theirs is not clear.
pub async fn perform(
    conn: &mut PgConnection,
    artists: &mut Artists,
    songs: &[Performed],
) -> Result<Vec<Uuid>> {
    let mut left = Vec::new();
    let mut rows = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut written = Vec::new();
    let mut made = Vec::new();
    for song in songs {
        if song
            .performers
            .iter()
            .any(|one| matches!(artists.find(one), Found::Unclear))
        {
            left.push(song.song);
            continue;
        }
        written.push(song.song);
        for (position, performer) in song.performers.iter().enumerate() {
            let artist = match artists.find(performer) {
                Found::Here(id) => id,
                // One that this song names twice is made once.
                _ => {
                    let id = artists.create(conn, performer).await?;
                    made.push((id, performer));
                    id
                }
            };
            rows.0.push(song.song);
            rows.1.push(artist);
            rows.2.push(song.source);
            rows.3.push(position as i32);
        }
    }
    let gone: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM item_credits WHERE credit_type='artist' AND entity_id=ANY($1) AND record IS NOT NULL
         RETURNING artist_id",
    )
    .bind(&written)
    .fetch_all(&mut *conn)
    .await?;
    let affected: Vec<Uuid> = written
        .iter()
        .chain(&rows.1)
        .chain(&gone)
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let before = visible(conn, artists.library, &affected).await?;
    // A song can be gone since it was read.
    sqlx::query(
        "INSERT INTO item_credits(credit_type,entity_id,artist_id,role,record,position)
         SELECT 'artist',v.song,v.artist,'performer',v.record,v.position
         FROM unnest($1::uuid[],$2::uuid[],$3::uuid[],$4::integer[]) v(song,artist,record,position)
         JOIN entities e ON e.id=v.song
         ORDER BY v.song,v.position ON CONFLICT DO NOTHING",
    )
    .bind(rows.0)
    .bind(rows.1)
    .bind(rows.2)
    .bind(rows.3)
    .execute(&mut *conn)
    .await?;
    sqlx::query("UPDATE entities SET changed_at=clock_timestamp() WHERE id=ANY($1)")
        .bind(&written)
        .execute(&mut *conn)
        .await?;
    project::refresh(conn, artists.library, &affected).await?;
    let after = visible(conn, artists.library, &affected).await?;
    let events = changes(before, after, false);
    crate::http::notify_catalog_batch(conn, artists.library, events).await?;
    let lookups = made
        .into_iter()
        .filter_map(|(id, performer)| Some((id, plan::artist(performer)?)))
        .collect();
    crate::metadata::enqueue_library(conn, lookups).await?;
    Ok(left)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn performer(name: &str, mbid: Option<u128>) -> Performer {
        Performer {
            name: name.into(),
            mbid: mbid.map(Uuid::from_u128),
            record: None,
        }
    }

    #[test]
    fn a_name_must_mean_one_artist_and_not_one_with_another_id() {
        let mut artists = Artists {
            library: Uuid::nil(),
            all: Vec::new(),
            names: HashMap::new(),
            keys: HashMap::new(),
            records: HashMap::new(),
        };
        let mut add = |id: u128, key: &str, name: &str, mbid: Option<u128>| {
            let mbids = mbid.map(Uuid::from_u128).into_iter().collect();
            artists.add(Uuid::from_u128(id), key.into(), [name, name], mbids, None);
        };
        add(1, &artist_key("The Swimmers"), "The Swimmers", Some(11));
        add(2, &artist_key("Echo"), "Echo", None);
        add(3, "another echo", "Echo", None);
        let found = |name: &str, mbid| match artists.find(&performer(name, mbid)) {
            Found::Here(id) => Some(id.as_u128()),
            Found::New => Some(0),
            Found::Unclear => None,
        };
        // The ID wins over the name.
        assert_eq!(found("Swimmers", Some(11)), Some(1));
        assert_eq!(found("the swimmers", None), Some(1));
        // A namesake with another ID.
        assert_eq!(found("The Swimmers", Some(12)), None);
        assert_eq!(found("Echo", None), None);
        assert_eq!(found("Nobody Yet", None), Some(0));
    }
}
