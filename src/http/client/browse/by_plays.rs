//! A page of songs, albums or artists by plays, found from what was played.
//!
//! The usual statement gives every title its plays and sorts them all. A
//! listener has heard a small part of a library, and a page needs the first few.

use super::*;

/// The titles from `offset`, one more than `limit`, most played first, and
/// after them those without plays, newest first. `None` for a page that begins
/// among the latter: the whole list knows where that is.
pub async fn page(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    kind: &str,
    copies: &copies::Copies,
    offset: u32,
    limit: u32,
) -> Result<Option<Vec<Uuid>>, ApiError> {
    let heard = match kind {
        "track" => {
            "SELECT entity_id AS id,play_count::bigint AS plays FROM account_items
             WHERE position_unit IS NOT NULL AND of_song AND play_count>0 AND account_id="
        }
        "album" => {
            "SELECT album_id AS id,plays FROM account_album_plays
             WHERE plays>0 AND account_id="
        }
        "artist" => {
            "SELECT a.parent_id AS id,sum(h.plays) AS plays FROM account_album_plays h
             JOIN entities a ON a.id=h.album_id AND a.kind='album' AND a.available
             WHERE h.plays>0 AND h.account_id="
        }
        _ => return Ok(None),
    };
    if kind != "track" {
        media::fold_plays(pool, user).await?;
    }
    let mut sql = QueryBuilder::new("SELECT heard.id FROM (SELECT * FROM (");
    sql.push(heard).push_bind(user);
    if kind == "artist" {
        sql.push(" GROUP BY 1");
    }
    sql.push(") h WHERE id NOT IN (SELECT unnest(")
        .push_bind(copies.hidden())
        .push(
            "::uuid[])) ORDER BY plays DESC,id DESC OFFSET 0) heard
             CROSS JOIN LATERAL (SELECT FROM entities b",
        );
    scope(&mut sql, libs, &[kind], copies);
    sql.push(
        " AND b.id=heard.id OFFSET 0) b
         ORDER BY heard.plays DESC,heard.id DESC LIMIT ",
    )
    .push_bind(i64::from(limit) + 1)
    .push(" OFFSET ")
    .push_bind(i64::from(offset));
    let mut ids: Vec<Uuid> = sql.build_query_scalar().fetch_all(pool).await?;
    let wanted = limit as usize + 1;
    if ids.len() < wanted {
        if ids.is_empty() && offset > 0 {
            return Ok(None);
        }
        let mut sql = QueryBuilder::new("SELECT b.id FROM entities b");
        scope(&mut sql, libs, &[kind], copies);
        sql.push(" AND b.id NOT IN (SELECT unnest(")
            .push_bind(copies.hidden())
            .push("::uuid[])) AND b.id NOT IN (SELECT h.id FROM (")
            .push(heard)
            .push_bind(user);
        if kind == "artist" {
            sql.push(" GROUP BY 1");
        }
        sql.push(") h WHERE h.id IS NOT NULL) ORDER BY b.id DESC LIMIT ")
            .push_bind((wanted - ids.len()) as i64);
        ids.extend(sql.build_query_scalar::<Uuid>().fetch_all(pool).await?);
    }
    Ok(Some(ids))
}
