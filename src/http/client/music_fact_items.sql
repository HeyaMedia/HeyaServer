SELECT album_id AS id FROM music_labels WHERE $10='label' AND label=$11
UNION ALL
SELECT entity_id FROM music_places WHERE $10='place' AND place=$11
UNION ALL
SELECT entity_id FROM music_contributors WHERE $10='person' AND musicbrainz_key=$11 AND role=$12
UNION ALL
SELECT c.track_id FROM music_covers c
JOIN entities cover ON cover.id=c.track_id AND cover.available
JOIN music_albums album ON album.id=cover.parent_id
WHERE $10='covers_owned' AND EXISTS (
    SELECT FROM music_works w
    JOIN entities song ON song.id=w.entity_id AND song.available
    JOIN library_access a ON a.library_id=song.library_id AND a.account_id=$1
    JOIN libraries l ON l.id=song.library_id AND l.removed_at IS NULL
    JOIN music_albums owned ON owned.id=song.parent_id
    WHERE w.musicbrainz_key=c.work AND owned.primary_artist_id<>album.primary_artist_id
        AND coalesce(song.min_age,age_unrated($1))<=age_ceiling($1)
        AND NOT EXISTS (
            SELECT FROM entities_details d
            JOIN entities_details other ON other.entity_id=owned.primary_artist_id
                AND other.key='musicbrainz' AND lower(other.value)=lower(d.value)
            WHERE d.entity_id=album.primary_artist_id AND d.key='musicbrainz'
        )
)
