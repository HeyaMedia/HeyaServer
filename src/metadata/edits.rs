//! Keep hand edits in front of the values that scans and refreshes write.
//!
//! `entity_overrides` holds each edit. Readers of `entities`, `music_albums`
//! and `entities_details` need no knowledge of it: this module writes the edit
//! into the place that they read. Detail rows of an edited key move to
//! `<key>_source`, so a reset returns them without a new scan or download.
use std::collections::BTreeMap;

use anyhow::Result;
use chrono::NaiveDate;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{documents, writer};

/// Edited detail rows start here, above scanner, NFO and provider rows.
pub const EDIT_ORDINAL: i32 = 20_000;
/// Override keys that are also `entities_details` keys. `genre` and `keyword`
/// hold a JSON array.
pub const DETAIL_KEYS: [&str; 6] = [
    "genre",
    "keyword",
    "tagline",
    "original_title",
    "language",
    "content_rating",
];
/// The record label is a detail key that only albums use.
const LABEL: &str = "label";

fn detail_keys() -> Vec<String> {
    DETAIL_KEYS
        .iter()
        .chain([&LABEL])
        .map(|key| (*key).to_owned())
        .collect()
}

/// Apply every edit of these items again. Call this in the transaction that
/// wrote their rows. Items without edits do not change.
pub async fn apply_edits(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<()> {
    let edited: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT entity_id FROM entity_fields WHERE field_type='edit' AND entity_id=ANY($1)
         AND (key=ANY($2) OR key IN ('sort_title','release_date','release_type'))",
    )
    .bind(ids)
    .bind(detail_keys())
    .fetch_all(&mut *conn)
    .await?;
    if edited.is_empty() {
        return Ok(());
    }
    let keys = detail_keys();
    // A new source row replaces the saved row at the same position.
    sqlx::query(
        "DELETE FROM entity_fields s USING entity_fields d, entity_fields o
         WHERE s.field_type='detail' AND d.field_type='detail' AND o.field_type='edit' AND o.entity_id=ANY($1) AND o.key=ANY($2) AND d.entity_id=o.entity_id AND d.key=o.key
           AND d.ordinal<$3 AND s.entity_id=d.entity_id AND s.key=d.key||'_source'
           AND s.ordinal=d.ordinal",
    )
    .bind(&edited)
    .bind(&keys)
    .bind(EDIT_ORDINAL)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE entity_fields d SET key=d.key||'_source' FROM entity_fields o
         WHERE o.field_type='edit' AND d.field_type='detail' AND o.entity_id=ANY($1) AND o.key=ANY($2) AND d.entity_id=o.entity_id AND d.key=o.key
           AND d.ordinal<$3",
    )
    .bind(&edited)
    .bind(&keys)
    .bind(EDIT_ORDINAL)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM entity_fields d USING entity_fields o
         WHERE d.field_type='detail' AND o.field_type='edit' AND o.entity_id=ANY($1) AND o.key=ANY($2) AND d.entity_id=o.entity_id AND d.key=o.key
           AND d.ordinal>=$3",
    )
    .bind(&edited)
    .bind(&keys)
    .bind(EDIT_ORDINAL)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',o.entity_id,o.key,$3+v.n::integer-1,v.value FROM (SELECT * FROM entity_fields WHERE field_type='edit') o
         CROSS JOIN LATERAL jsonb_array_elements_text(
             CASE WHEN o.key IN ('genre','keyword') THEN o.value::jsonb ELSE jsonb_build_array(o.value) END
         ) WITH ORDINALITY v(value,n)
         WHERE o.entity_id=ANY($1) AND o.key=ANY($2)",
    )
    .bind(&edited)
    .bind(&keys)
    .bind(EDIT_ORDINAL)
    .execute(&mut *conn)
    .await?;
    writer::drop_superseded_nfo(conn, &edited).await?;
    sqlx::query(
        "UPDATE entities e SET sort_title=heya_search_fold(o.value),changed_at=now()
         FROM entity_fields o WHERE o.field_type='edit' AND o.entity_id=e.id AND o.key='sort_title' AND e.id=ANY($1)
           AND heya_search_fold(o.value)<>'' AND e.sort_title<>heya_search_fold(o.value)",
    )
    .bind(&edited)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE entities e SET release_date=o.value::date,changed_at=now() FROM entity_fields o
         WHERE o.field_type='edit' AND o.entity_id=e.id AND o.key='release_date' AND e.id=ANY($1)
           AND e.release_date IS DISTINCT FROM o.value::date",
    )
    .bind(&edited)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE entity_specs a SET release_type=o.value FROM entity_fields o
         WHERE o.field_type='edit' AND a.kind='album' AND o.entity_id=a.id AND o.key='release_type' AND a.id=ANY($1)
           AND a.release_type IS DISTINCT FROM o.value",
    )
    .bind(&edited)
    .execute(conn)
    .await?;
    Ok(())
}

/// The downloaded record of an item, or null when it has none.
pub async fn record(conn: &mut PgConnection, id: Uuid) -> Result<Value> {
    let key = sqlx::query_scalar::<_, Option<String>>(
        "SELECT document_key FROM entity_metadata WHERE entity_id=$1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?
    .flatten();
    Ok(match key {
        Some(key) => documents::document(&key).await?["record"].take(),
        None => Value::Null,
    })
}

pub fn record_date(record: &Value) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(record["date"].as_str()?, "%Y-%m-%d").ok()
}

/// Lists sort and filter by `entities.year`, so an edited year goes there. The
/// edit remembers the year it replaced.
async fn set_year(conn: &mut PgConnection, id: Uuid, value: Option<&str>) -> sqlx::Result<()> {
    if let Some(value) = value {
        sqlx::query(
            "INSERT INTO entity_fields(field_type,entity_id,key,value,original)
             SELECT 'edit',id,'year',$2,year::text FROM entities WHERE id=$1
             ON CONFLICT(entity_id,key) WHERE field_type='edit' DO UPDATE SET value=excluded.value",
        )
        .bind(id)
        .bind(value)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "UPDATE entities e SET year=CASE WHEN $2 THEN o.value::integer
             WHEN e.kind IN ('album','track') AND e.release_date IS NOT NULL
             THEN least(o.original::integer,extract(year FROM e.release_date)::integer,
                 (SELECT extract(year FROM a.release_date)::integer FROM entities a
                  WHERE a.id=e.parent_id AND e.kind='track'))
             ELSE o.original::integer END
         FROM entity_fields o WHERE o.field_type='edit' AND e.id=$1 AND o.entity_id=e.id AND o.key='year'",
    )
    .bind(id)
    .bind(value.is_some())
    .execute(&mut *conn)
    .await?;
    if value.is_none() {
        sqlx::query(
            "DELETE FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key='year'",
        )
        .bind(id)
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// This row says that the edits beside the media were read once.
const RESTORED: &str = "edits_restored";

/// Bring back the edits that Heya wrote beside the media, in a database that
/// knows none of them. Only once for a title, so that an edit that somebody
/// takes back later stays away. Call `apply_edits` afterwards.
pub async fn restore_edits(conn: &mut PgConnection, id: Uuid, edits: &[String]) -> Result<()> {
    let first = sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',$1,$2,0,'true' WHERE NOT EXISTS (SELECT FROM entity_fields
             WHERE field_type='edit' AND entity_id=$1 AND NOT starts_with(key,'artwork_'))
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(RESTORED)
    .execute(&mut *conn)
    .await?
    .rows_affected()
        != 0;
    if !first {
        return Ok(());
    }
    let mut values: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (key, value) in edits.iter().filter_map(|edit| edit.split_once('=')) {
        values.entry(key).or_default().push(value);
    }
    for (key, all) in values {
        if key == "title" {
            // `set_title` is for a title that people can open. The scan shows
            // this one only after it.
            sqlx::query("INSERT INTO entity_fields(field_type,entity_id,key,value) VALUES('edit',$1,'title',$2)")
                .bind(id)
                .bind(all[0])
                .execute(&mut *conn)
                .await?;
            writer::refresh_title(conn, id).await?;
            continue;
        }
        let value = match key {
            "genre" | "keyword" => serde_json::to_string(&all)?,
            "year" if all[0].parse::<i32>().is_err() => continue,
            "release_date" if NaiveDate::parse_from_str(all[0], "%Y-%m-%d").is_err() => continue,
            _ => all[0].to_owned(),
        };
        set_edit(conn, id, key, Some(&value)).await?;
    }
    Ok(())
}

/// Save one edit, or remove it with `None`. `name` is the override key. Call
/// `apply_edits` after the last change. Titles use `set_title`.
pub async fn set_edit(
    conn: &mut PgConnection,
    id: Uuid,
    name: &str,
    value: Option<&str>,
) -> Result<()> {
    crate::library::look_again(conn, id).await?;
    if name == "year" {
        return Ok(set_year(conn, id, value).await?);
    }
    if let Some(value) = value {
        sqlx::query(
            "INSERT INTO entity_fields(field_type,entity_id,key,value) VALUES('edit',$1,$2,$3)
             ON CONFLICT(entity_id,key) WHERE field_type='edit' DO UPDATE SET value=excluded.value",
        )
        .bind(id)
        .bind(name)
        .bind(value)
        .execute(&mut *conn)
        .await?;
    } else {
        let removed = sqlx::query(
            "DELETE FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key=$2",
        )
        .bind(id)
        .bind(name)
        .execute(&mut *conn)
        .await?
        .rows_affected()
            != 0;
        if !removed {
            return Ok(());
        }
        if name == LABEL || DETAIL_KEYS.contains(&name) {
            sqlx::query(
                "DELETE FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key=$2 AND ordinal>=$3",
            )
            .bind(id)
            .bind(name)
            .bind(EDIT_ORDINAL)
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "UPDATE entity_fields SET key=$2 WHERE field_type='detail' AND entity_id=$1 AND key=$2||'_source'",
            )
            .bind(id)
            .bind(name)
            .execute(&mut *conn)
            .await?;
        }
    }
    match name {
        "sort_title" | "original_title" => writer::refresh_title(conn, id).await?,
        "release_date" if value.is_none() => {
            let date = record_date(&record(conn, id).await?);
            sqlx::query("UPDATE entities SET release_date=$2 WHERE id=$1")
                .bind(id)
                .bind(date)
                .execute(conn)
                .await?;
        }
        "release_type" if value.is_none() => {
            let record = record(conn, id).await?;
            sqlx::query("UPDATE entity_specs SET release_type=$2 WHERE kind='album' AND id=$1")
                .bind(id)
                .bind(record["detail"]["data"]["primary_type"].as_str())
                .execute(conn)
                .await?;
        }
        _ => {}
    }
    Ok(())
}
