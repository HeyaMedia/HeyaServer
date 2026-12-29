/// Why an item without a match is not asked about, as SQL over its ID, its
/// parent's ID, its kind and whether it has a choice to make:
/// - `album`, a song whose album waits for a match or a lookup;
/// - `album_not_found`, a song whose album no provider knows;
/// - `open_work`, an artist with an album or song that waits;
/// - `guest`, an artist with a choice to make and no album here;
/// - otherwise null.
///
/// The review list, the approval and the dashboard count with this one
/// condition. An item that a person took back still waits (`undone` in
/// `dismissed_fingerprint`), and a rejected one does not.
pub fn settles(id: &str, parent: &str, kind: &str, chooses: &str) -> String {
    // The IN lists are read once for a statement, however many rows ask.
    // An EXISTS for each artist took half a second for a large library.
    const KEPT: &str = "coalesce(om.dismissed_fingerprint,'undone')='undone'";
    // An album or song that no provider knows settles nothing.
    const WAITS: &str = "om.match_state IN ('needs_review','queued','pending')";
    const UNKNOWN: &str = "om.match_state IN ('no_match','failed')";
    format!(
        "CASE {kind}
         WHEN 'track' THEN CASE
             WHEN {parent} IN (SELECT om.entity_id FROM entity_metadata om
                 WHERE {WAITS} AND {KEPT}) THEN 'album'
             WHEN {parent} IN (SELECT om.entity_id FROM entity_metadata om
                 WHERE {UNKNOWN} AND {KEPT}) THEN 'album_not_found' END
         WHEN 'artist' THEN CASE
             WHEN {id} IN (
                     SELECT ma.primary_artist_id FROM entity_metadata om
                     JOIN entity_specs ma ON ma.kind='album' AND ma.id=om.entity_id WHERE {WAITS} AND {KEPT}
                     UNION ALL SELECT mc.artist_id FROM entity_metadata om
                     JOIN item_credits mc ON mc.credit_type='artist' AND mc.entity_id=om.entity_id WHERE {WAITS} AND {KEPT})
                 THEN 'open_work'
             WHEN {chooses}
                 AND NOT EXISTS (SELECT FROM entity_specs ma WHERE ma.kind='album' AND ma.primary_artist_id={id})
                 AND EXISTS (SELECT FROM item_credits mc WHERE mc.credit_type='artist' AND mc.artist_id={id})
                 THEN 'guest' END
         END"
    )
}
