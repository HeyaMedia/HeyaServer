//! What Heya writes into the NFO of a title. Nothing about people who use Heya
//! is in it.
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

use heya_media::nfo::Facts;
pub use heya_media::nfo::{Nfo, document, ours};

/// Everything that Heya knows about a title. `None` for kinds without NFO
/// and for titles without a match, which have nothing to say.
pub async fn load(pool: &PgPool, id: Uuid) -> Result<Option<Nfo>> {
    let Some(row) = sqlx::query_as::<_, Row>(
        "SELECT e.kind,e.display_title AS title,e.year,
                to_char(e.release_date,'YYYY-MM-DD') AS date,
                coalesce(se.season_number,ps.season_number) AS season,ep.episode_number AS episode,
                CASE e.kind WHEN 'season' THEN p.display_title WHEN 'episode' THEN g.display_title
                            WHEN 'album' THEN p.display_title END AS above,
                s.status,
                EXISTS(SELECT FROM audit_log a WHERE a.action='metadata.selected'
                       AND a.object_key=e.id::text) AS confirmed
         FROM entities e
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
         LEFT JOIN entities p ON p.id=e.parent_id
         LEFT JOIN entities g ON g.id=p.parent_id
         LEFT JOIN entity_specs s ON s.kind='series' AND s.id=e.id
         LEFT JOIN entity_specs se ON se.kind='season' AND se.id=e.id
         LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id=e.id
         LEFT JOIN entity_specs ps ON ps.kind='season' AND ps.id=e.parent_id
         WHERE e.id=$1 AND e.available",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    // Values that a person set in Heya come first, as on the page.
    let details: Vec<(String, String)> = sqlx::query_as(
        "SELECT key,value FROM (
             SELECT key,value,ordinal FROM entity_fields WHERE field_type='detail' AND entity_id=$1
             -- An edited description has no row among the details.
             UNION ALL SELECT key,value,-1 FROM entity_fields
             WHERE field_type='edit' AND entity_id=$1 AND key='overview') d
         WHERE octet_length(value)<=16384 ORDER BY key,ordinal",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let Some(mut nfo) = Facts::from(row).nfo(&details) else {
        return Ok(None);
    };
    let people: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT p.name,c.role,c.character,c.job FROM item_credits c JOIN people p ON p.id=c.person_id
         WHERE c.credit_type='person' AND c.entity_id=$1 AND (c.role='cast' OR c.job IN ('Director','Writer','Screenplay'))
         ORDER BY c.ordinal,p.name,p.id",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    nfo.people(people);
    // Pictures are saved beside the file, and their choice with them.
    nfo.edited = sqlx::query_scalar(
        "SELECT key FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND NOT starts_with(key,'artwork_')
         AND key~'^[a-z_]+$' ORDER BY key",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(Some(nfo))
}

#[derive(sqlx::FromRow)]
struct Row {
    kind: String,
    title: String,
    year: Option<i32>,
    date: Option<String>,
    season: Option<i32>,
    episode: Option<i32>,
    /// The show of a season or episode, or the artist of an album.
    above: Option<String>,
    status: Option<String>,
    confirmed: bool,
}

impl From<Row> for Facts {
    fn from(row: Row) -> Self {
        Self {
            kind: row.kind,
            title: row.title,
            year: row.year,
            date: row.date,
            season: row.season,
            episode: row.episode,
            above: row.above,
            status: row.status,
            confirmed: row.confirmed,
        }
    }
}
