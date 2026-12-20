-- Start with this listener's progress. Follow only visible same-library parents.
SELECT membership.id,
       sum((p.reading_state#>>'{music,play_count}')::bigint)::bigint AS plays,
       max((p.reading_state#>>'{music,last_played_at}')::timestamptz) AS last_played_at
FROM viewer v
JOIN media_progress p ON p.account_id=v.account_id
JOIN browse_item track ON track.id=p.item_id AND track.kind='track'
JOIN library_access grant_row ON grant_row.library_id=track.library_id AND grant_row.account_id=v.account_id
LEFT JOIN browse_item album ON album.id=track.parent_id AND album.library_id=track.library_id AND album.kind='album'
LEFT JOIN browse_item artist ON artist.id=album.parent_id AND artist.library_id=track.library_id AND artist.kind='artist'
CROSS JOIN LATERAL unnest(ARRAY[track.id,album.id,artist.id]) AS membership(id)
WHERE membership.id IS NOT NULL AND p.reading_state#>'{music,play_count}' IS NOT NULL
GROUP BY membership.id
