use std::collections::{HashMap, HashSet};

use sqlx::{PgConnection, QueryBuilder};
use uuid::Uuid;

pub async fn resolve_chapters(
    conn: &mut PgConnection,
    account: Uuid,
    requested: HashSet<Uuid>,
    lock: bool,
) -> sqlx::Result<HashMap<Uuid, Uuid>> {
    if requested.is_empty() {
        return Ok(HashMap::new());
    }
    let mut query = QueryBuilder::new(
        "WITH requested(id) AS (SELECT unnest($2::uuid[])), chapter_files AS (
            SELECT segment.id, segment.file_id FROM requested r
            JOIN segments segment ON segment.owner='file' AND segment.chapter_ref=r.id
            JOIN library_files file ON file.id=segment.file_id
            WHERE segment.start_ms<coalesce(nullif(file.duration_ms,0),segment.end_ms)
              AND (segment.kind='audiobook_chapter' OR NOT EXISTS (
                SELECT FROM segments newer WHERE newer.owner='file' AND newer.file_id=segment.file_id AND newer.kind='audiobook_chapter'
                  AND newer.start_ms<coalesce(nullif(file.duration_ms,0),newer.end_ms)
              ))
            UNION ALL
            SELECT file.id, file.id FROM requested r JOIN library_files file ON file.id=r.id
            WHERE NOT EXISTS (SELECT FROM segments segment WHERE segment.owner='file' AND segment.file_id=file.id
                AND segment.kind IN ('audiobook_chapter','chapter')
                AND segment.start_ms<coalesce(nullif(file.duration_ms,0),segment.end_ms))
         )
         SELECT chapter.id, i.id FROM chapter_files chapter
         JOIN library_files f ON f.id=chapter.file_id
         JOIN library_paths root ON root.id=f.library_path_id
         JOIN libraries l ON l.id=root.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
         JOIN entity_files s ON s.file_id=f.id
         JOIN entities i ON i.id=s.entity_id AND i.library_id=l.id AND i.kind='audiobook' AND i.available
         WHERE f.class='primary' AND f.status='ok' AND f.probed_at IS NOT NULL
         ORDER BY chapter.id,i.id",
    );
    if lock {
        query.push(" FOR SHARE OF l,a,s,i,f");
    }
    let ids: Vec<_> = requested.into_iter().collect();
    let rows = query
        .build_query_as::<(Uuid, Uuid)>()
        .bind(account)
        .bind(ids)
        .fetch_all(conn)
        .await?;
    let mut chapters = HashMap::new();
    for (chapter, book) in rows {
        chapters.entry(chapter).or_insert(book);
    }
    Ok(chapters)
}
