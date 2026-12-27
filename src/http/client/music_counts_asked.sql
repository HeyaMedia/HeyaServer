-- Plays of the asked albums and artists alone. `$1` is the account, `$2` the
-- titles. It adds up the kept plays of each album, not those of every song.
WITH asked AS (
    SELECT e.id,e.kind,e.library_id FROM unnest($2::uuid[]) AS x(id)
    CROSS JOIN LATERAL (SELECT * FROM entities e WHERE e.id=x.id AND e.available
        AND e.kind IN ('album','artist') OFFSET 0) e
    JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
    JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
), album AS (
    SELECT id AS member,id FROM asked WHERE kind='album'
    UNION ALL
    -- An album counts for its artist only while it can be seen.
    SELECT a.id,al.id FROM asked a JOIN entities al ON al.parent_id=a.id AND al.kind='album'
        AND al.available AND al.library_id=a.library_id
    WHERE a.kind='artist'
)
SELECT m.member AS id,sum(h.plays)::bigint AS plays,max(h.last_played_at) AS last_played_at
FROM album m JOIN account_album_plays h ON h.account_id=$1 AND h.album_id=m.id
GROUP BY m.member
