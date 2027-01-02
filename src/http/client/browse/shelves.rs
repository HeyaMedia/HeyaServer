use super::*;

pub fn start_history(sql: &mut QueryBuilder<Postgres>, user: Uuid, libs: &[Uuid], kinds: &[&str]) {
    const SHOWS: &str = "SELECT root,CASE WHEN watched=total THEN 'watched' ELSE 'in_progress' END,
            fraction,viewed FROM episode_summary WHERE viewed IS NOT NULL";
    let show = |kind: &&str| matches!(*kind, "tv" | "anime");
    let series = kinds.iter().any(show);
    sql.push("WITH viewer AS (SELECT ")
        .push_bind(user)
        .push("::uuid account_id,")
        .push_bind(libs)
        .push("::uuid[] AS libraries), ");
    if series {
        sql.push(include_str!("shows_watched.sql")).push(", ");
    }
    // A list of shows alone needs no episode for itself.
    if series && kinds.iter().all(show) {
        sql.push("history(item_id,state,progress,viewed) AS (")
            .push(SHOWS)
            .push(") ");
        return;
    }
    sql.push("activity AS (SELECT p.entity_id AS item_id, b.parent_id,b.kind,b.library_id,
        CASE WHEN p.finished OR b.kind='track' THEN 'watched' ELSE 'in_progress' END state,
        CASE WHEN p.finished OR b.kind='track' THEN 1.0
        WHEN p.position_unit='percent' THEN p.position::double precision/100
        WHEN p.position_unit='page' THEN (
            SELECT least(1.0,p.position::double precision/nullif(d.value::bigint,0))
            FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=b.id AND d.key='pages' AND d.value ~ '^[1-9][0-9]{0,9}$'
            ORDER BY d.ordinal LIMIT 1)
        WHEN p.position_unit='ms' AND b.duration_ms>0 THEN
            least(1.0,p.position::double precision/b.duration_ms)
        END progress, CASE WHEN b.kind='track' THEN coalesce(p.last_played_at,p.updated_at)
            ELSE p.updated_at END viewed
        FROM account_items p JOIN entities b ON p.position_unit IS NOT NULL AND b.id=p.entity_id CROSS JOIN viewer v
        WHERE p.account_id=v.account_id AND b.available AND b.kind<>'series'")
        // Asked once, not for each place.
        .push(crate::rights::age_open!("b", "(SELECT account_id FROM viewer)"))
        .push("
        -- A song has no place; its history is that it was played.
        AND (p.finished OR p.reading_progression>0
            OR CASE WHEN b.kind='track' THEN p.play_count>0 ELSE p.position>0 END)
        AND b.library_id=ANY(")
        .push_bind(libs).push(")");
    // A long listening history is nearly all songs, each of which would be
    // looked up only to be left out again.
    if !kinds.is_empty() && !kinds.contains(&"track") {
        // Said as the index `entity_progress_watched` says it.
        sql.push(" AND NOT p.of_song AND (p.finished OR p.position>0 OR p.reading_progression>0)");
        // So are the episodes for a list of films or books.
        if !kinds.contains(&"episode") && !kinds.contains(&"season") {
            sql.push(" AND p.season_id IS NULL");
        }
    }
    sql.push("), history AS (SELECT item_id,state,progress,viewed FROM activity");
    if series {
        sql.push(" UNION ALL ").push(SHOWS);
    }
    if kinds.contains(&"season") {
        sql.push(
            " UNION ALL SELECT s.id,
            CASE WHEN count(*) FILTER(WHERE a.state='watched')=n.total THEN 'watched' ELSE 'in_progress' END,
            sum(a.progress)/n.total,max(a.viewed)
            FROM activity a JOIN entities s ON s.id=a.parent_id AND s.available AND s.kind='season'
            CROSS JOIN LATERAL (SELECT count(*) total FROM entities e
                WHERE e.parent_id=s.id AND e.available AND e.kind='episode') n
            WHERE a.kind='episode' GROUP BY s.id,n.total",
        );
    }
    sql.push(") ");
}

pub fn row_type(id: &str) -> Option<(&'static [&'static str], &'static str)> {
    Some(match id {
        "movies" => (&["movie"], "Movies"),
        "music_videos" => (&["music_video"], "Music videos"),
        "shows" => (&["tv", "anime"], "Shows"),
        "artists" => (&["artist"], "Artists"),
        "albums" => (&["album"], "Albums"),
        "songs" => (&["track"], "Songs"),
        "books" => (&["book"], "Books"),
        "audiobooks" => (&["audiobook"], "Audiobooks"),
        _ => return None,
    })
}
