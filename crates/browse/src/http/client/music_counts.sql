-- Start with this listener's progress. Follow only visible same-library parents.
SELECT membership.id,
       sum(p.play_count) AS plays,
       max(p.last_played_at) AS last_played_at
FROM viewer v
JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id=v.account_id
JOIN entities track ON track.id=p.entity_id AND track.kind='track' AND track.available
JOIN library_access grant_row ON grant_row.library_id=track.library_id AND grant_row.account_id=v.account_id
JOIN libraries lib ON lib.id=track.library_id AND lib.removed_at IS NULL
LEFT JOIN entities album ON album.id=track.parent_id AND album.library_id=track.library_id
    AND album.kind='album' AND album.available
LEFT JOIN entities artist ON artist.id=album.parent_id AND artist.library_id=track.library_id
    AND artist.kind='artist' AND artist.available
CROSS JOIN LATERAL unnest(ARRAY[track.id,album.id,artist.id]) AS membership(id)
WHERE membership.id IS NOT NULL AND (p.play_count>0 OR p.last_played_at IS NOT NULL)
GROUP BY membership.id
