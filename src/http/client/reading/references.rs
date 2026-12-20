use std::collections::{HashMap, HashSet};

use futures_util::TryStreamExt;
use serde_json::Value;
use sqlx::{PgConnection, QueryBuilder};
use uuid::Uuid;

// Embedded chapter UUIDs keep the source's first six bytes. A prefix only
// narrows the primary-key lookup. Always validate the full ID from the probe.
fn chapter_range(id: Uuid) -> (Uuid, Uuid) {
    const SUFFIX: u128 = (1 << 80) - 1;
    let start = id.as_u128() & !SUFFIX;
    (Uuid::from_u128(start), Uuid::from_u128(start | SUFFIX))
}

pub(in crate::http) async fn resolve_chapters(
    conn: &mut PgConnection,
    account: Uuid,
    requested: HashSet<Uuid>,
    lock: bool,
) -> sqlx::Result<HashMap<Uuid, Uuid>> {
    let mut chapters = HashMap::new();
    if requested.is_empty() {
        return Ok(chapters);
    }
    // A book with hundreds of queued chapters still needs one source probe.
    let ranges: HashSet<_> = requested
        .iter()
        .map(|&id| {
            if id.get_version_num() == 8 {
                chapter_range(id)
            } else {
                (id, id)
            }
        })
        .collect();
    let (lower, upper): (Vec<_>, Vec<_>) = ranges.into_iter().unzip();
    // PostgreSQL overestimates the size of a UUID range from unnest. Keep
    // each lookup parameterized so a page of bookmarks uses the three
    // indexes instead of scanning the catalog and all source associations.
    let mut query = QueryBuilder::new(
        "SELECT f.id, i.id, jsonb_build_object('chapters',f.probe->'chapters',
            'format',jsonb_build_object('duration',f.probe#>'{format,duration}'))
         FROM unnest(",
    );
    query.push_bind(lower).push("::uuid[], ").push_bind(upper);
    query.push(
        "::uuid[]) AS r(lo,hi)
         CROSS JOIN LATERAL (
             SELECT id, library_id, probe FROM library_file
             WHERE id BETWEEN r.lo AND r.hi AND NOT retired AND missing_since IS NULL
               AND NOT (probe ? 'error') AND probe->>'encrypted' IS DISTINCT FROM 'true'
             OFFSET 0
         ) f
         CROSS JOIN LATERAL (
             SELECT item_id FROM media_source WHERE file_id=f.id OFFSET 0
         ) s
         CROSS JOIN LATERAL (
             SELECT id, library_id FROM media_item
             WHERE id=s.item_id AND library_id=f.library_id AND kind='audiobook' AND available OFFSET 0
         ) i
         JOIN library_access a ON a.library_id = i.library_id
         WHERE a.account_id = ",
    );
    query
        .push_bind(account)
        .push(" ORDER BY a.library_id, f.id, i.id");
    if lock {
        query.push(" FOR SHARE OF a");
    }
    let mut rows = query.build_query_as::<(Uuid, Uuid, Value)>().fetch(conn);
    while let Some((file, book, probe)) = rows.try_next().await? {
        for chapter in super::audio::file_chapters(file, &probe) {
            if requested.contains(&chapter.id) {
                chapters.entry(chapter.id).or_insert(book);
            }
        }
    }
    Ok(chapters)
}
