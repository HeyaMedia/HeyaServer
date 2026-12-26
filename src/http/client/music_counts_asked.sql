-- Plays of the asked titles alone. It starts from them, so a long history costs
-- a page nothing. `$1` is the account, `$2` the titles.
WITH asked AS (SELECT unnest($2::uuid[]) AS id),
member AS (
    SELECT id AS member,id AS track FROM asked
    UNION ALL
    SELECT a.id,t.id FROM asked a JOIN entities t ON t.parent_id=a.id AND t.kind='track'
    UNION ALL
    SELECT a.id,t.id FROM asked a
    JOIN entities al ON al.parent_id=a.id AND al.kind='album'
    JOIN entities t ON t.parent_id=al.id AND t.kind='track'
), heard AS MATERIALIZED (
    SELECT m.member,p.entity_id,p.play_count,p.last_played_at FROM member m
    JOIN entity_progress p ON p.account_id=$1 AND p.entity_id=m.track
    WHERE p.play_count>0 OR p.last_played_at IS NOT NULL
)
SELECT h.member AS id,sum(h.play_count) AS plays,max(h.last_played_at) AS last_played_at
FROM heard h
-- One song at a time. A join would read every album and artist for a few songs.
CROSS JOIN LATERAL (
    SELECT track.id,album.id AS album,artist.id AS artist
    FROM entities track
    JOIN library_access grant_row ON grant_row.library_id=track.library_id AND grant_row.account_id=$1
    JOIN libraries lib ON lib.id=track.library_id AND lib.removed_at IS NULL
    LEFT JOIN entities album ON album.id=track.parent_id AND album.library_id=track.library_id
        AND album.kind='album' AND album.available
    LEFT JOIN entities artist ON artist.id=album.parent_id AND artist.library_id=track.library_id
        AND artist.kind='artist' AND artist.available
    WHERE track.id=h.entity_id AND track.kind='track' AND track.available OFFSET 0
) way
-- A title counts for an album or artist only while the way up to it is visible.
WHERE h.member IN (way.id,way.album,way.artist)
GROUP BY h.member
