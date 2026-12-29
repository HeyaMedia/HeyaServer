SELECT l.album_id AS id FROM music_labels l JOIN fact_input f ON f.kind='label' AND l.label=f.id
UNION ALL
SELECT p.entity_id FROM music_places p JOIN fact_input f ON f.kind='place' AND p.place=f.id
UNION ALL
SELECT c.entity_id FROM music_contributors c
JOIN fact_input f ON f.kind='person' AND c.musicbrainz_key=f.id AND c.role=f.role
UNION ALL
SELECT c.track_id FROM music_covers c
JOIN entities cover ON cover.id=c.track_id AND cover.available
JOIN entity_specs album ON album.kind='album' AND album.id=cover.parent_id
JOIN fact_input f ON f.kind='covers_owned'
WHERE EXISTS (
    SELECT FROM music_works w
    JOIN entities song ON song.id=w.entity_id AND song.available
    JOIN library_access a ON a.library_id=song.library_id AND a.account_id=f.account
    JOIN libraries l ON l.id=song.library_id AND l.removed_at IS NULL
    JOIN entity_specs owned ON owned.kind='album' AND owned.id=song.parent_id
    WHERE w.musicbrainz_key=c.work AND owned.primary_artist_id<>album.primary_artist_id
        AND coalesce(song.min_age,age_unrated(f.account))<=age_ceiling(f.account)
        AND NOT EXISTS (
            SELECT FROM entity_fields d
            JOIN entity_fields other ON d.field_type='detail' AND other.field_type='detail' AND other.entity_id=owned.primary_artist_id
                AND other.key='musicbrainz' AND lower(other.value)=lower(d.value)
            WHERE d.entity_id=album.primary_artist_id AND d.key='musicbrainz'
        )
)
