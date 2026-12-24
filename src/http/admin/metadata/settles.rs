/// Why an item without a match needs no choice of its own, as SQL over its ID,
/// its parent's ID and its kind: `album` for a song whose album has no match,
/// `open_work` for an artist with albums or songs that have none, `guest` for
/// an artist with no album here, and null otherwise. The review list and the
/// dashboard count with this one condition.
pub(in crate::http::admin) fn settles(id: &str, parent: &str, kind: &str) -> String {
    // The two IN lists are read once for a statement, however many rows ask.
    // An EXISTS for each artist took half a second for a large library.
    const OPEN: &str = "om.match_state<>'ready' AND om.dismissed_fingerprint IS NULL";
    format!(
        "CASE {kind}
         WHEN 'track' THEN CASE WHEN {parent} IN (SELECT om.entity_id FROM entity_metadata om
             WHERE {OPEN}) THEN 'album' END
         WHEN 'artist' THEN CASE
             WHEN {id} IN (
                     SELECT ma.primary_artist_id FROM entity_metadata om
                     JOIN music_albums ma ON ma.id=om.entity_id WHERE {OPEN}
                     UNION ALL SELECT mc.artist_id FROM entity_metadata om
                     JOIN music_credits mc ON mc.entity_id=om.entity_id WHERE {OPEN})
                 THEN 'open_work'
             WHEN NOT EXISTS (SELECT FROM music_albums ma WHERE ma.primary_artist_id={id})
                 AND EXISTS (SELECT FROM music_credits mc WHERE mc.artist_id={id})
                 THEN 'guest' END
         END"
    )
}
