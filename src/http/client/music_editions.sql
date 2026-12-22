-- Narrow by indexed catalogue identity or local key before reading file tags.
-- A local key alone never proves that two albums are the same release group.
-- Match tag_mbid's version and variant checks. Padded store numbers can
-- look like UUIDs without corresponding to any MusicBrainz release.
WITH groups AS NOT MATERIALIZED (
    SELECT entity_id,lower(value) AS mb_group FROM entities_details
    WHERE key='musicbrainz' AND ordinal=0
      AND left(replace(lower(value),'-',''),20)<>repeat(lower(left(value,1)),20)
      AND value ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$'
), requested AS MATERIALIZED (
    SELECT a.id,a.entity_key,m.provider_entity_key,d.mb_group
    FROM entities a
    JOIN library_access g ON g.library_id=a.library_id AND g.account_id=$1
    JOIN libraries l ON l.id=a.library_id AND l.removed_at IS NULL
    LEFT JOIN entity_metadata m ON m.entity_id=a.id AND m.match_state='ready'
    LEFT JOIN groups d ON d.entity_id=a.id
    WHERE a.id=$2 AND a.kind='album' AND a.available
), candidates AS (
    SELECT id FROM requested
    UNION
    SELECT m.entity_id FROM requested r
    JOIN entity_metadata m ON m.provider_entity_key=r.provider_entity_key AND m.match_state='ready'
    UNION
    SELECT a.id FROM requested r
    JOIN library_access g ON g.account_id=$1
    JOIN entities a ON a.library_id=g.library_id AND a.entity_key=r.entity_key
    JOIN groups d ON d.entity_id=a.id AND d.mb_group=r.mb_group
), albums AS MATERIALIZED (
    SELECT a.id,a.library_id,a.display_title,a.year
    FROM requested r CROSS JOIN candidates c
    JOIN entities a ON a.id=c.id AND a.kind='album' AND a.available
    JOIN library_access g ON g.library_id=a.library_id AND g.account_id=$1
    JOIN libraries l ON l.id=a.library_id AND l.removed_at IS NULL
    LEFT JOIN groups d ON d.entity_id=a.id
    LEFT JOIN entity_metadata m ON m.entity_id=a.id AND m.match_state='ready'
    WHERE (r.mb_group IS NULL OR d.mb_group IS NULL OR r.mb_group=d.mb_group)
      AND (r.provider_entity_key IS NULL OR m.provider_entity_key IS NULL
           OR r.provider_entity_key=m.provider_entity_key)
), sources AS (
    SELECT a.id AS album_id,a.display_title AS title,a.year,t.id AS track_id,f.id AS file_id,
           tr.disc_number,tr.track_number,s.codec,s.bitrate_bps,
           coalesce(s.codec IN ('flac','alac','ape','tak','tta','truehd','mlp')
                    OR starts_with(s.codec,'pcm_'),false) AS lossless,
           p.preferred_file_id=f.id AS chosen,tags.*
    FROM albums a
    JOIN entities t ON t.parent_id=a.id AND t.library_id=a.library_id AND t.available AND t.kind='track'
    JOIN music_tracks tr ON tr.id=t.id
    JOIN entity_files x ON x.entity_id=t.id AND x.library_id=a.library_id
    JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
    JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=a.library_id
    LEFT JOIN entity_progress p ON p.entity_id=t.id AND p.account_id=$1
    JOIN LATERAL (
        SELECT codec,stream_index,bitrate_bps FROM file_streams
        WHERE file_id=f.id AND kind='audio' ORDER BY is_default DESC,stream_index LIMIT 1
    ) s ON true
    CROSS JOIN LATERAL (
        SELECT CASE WHEN count(DISTINCT lower(value)) FILTER (WHERE key='probe_music_tag_musicbrainz_albumid')=1
                   THEN (min(value) FILTER (WHERE key='probe_music_tag_musicbrainz_albumid'
                       AND left(replace(lower(value),'-',''),20)<>repeat(lower(left(value,1)),20)
                       AND value ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$'))::uuid
               END AS release_id,
               max(value) FILTER (WHERE key='probe_music_tag_label') AS label,
               max(value) FILTER (WHERE key='probe_music_tag_media') AS media,
               max(value::int) FILTER (WHERE key='probe_stream_sample_rate' AND ordinal=s.stream_index
                   AND value ~ '^[1-9][0-9]{0,6}$') AS sample_rate,
               max(value::int) FILTER (WHERE key IN ('probe_stream_bits_per_raw_sample','probe_stream_bits_per_sample')
                   AND ordinal=s.stream_index AND value ~ '^[1-9][0-9]?$') AS bit_depth
        FROM library_files_details WHERE file_id=f.id AND key IN ('probe_music_tag_musicbrainz_albumid',
            'probe_music_tag_label','probe_music_tag_media','probe_stream_sample_rate',
            'probe_stream_bits_per_raw_sample','probe_stream_bits_per_sample')
    ) tags
), best AS (
    SELECT DISTINCT ON (album_id,release_id,track_id) * FROM sources
    ORDER BY album_id,release_id,track_id,chosen DESC NULLS LAST,lossless DESC,
             bit_depth DESC NULLS LAST,sample_rate DESC NULLS LAST,bitrate_bps DESC NULLS LAST,file_id
), editions AS (
    SELECT album_id,release_id,title,year,min(label) AS label,
           string_agg(DISTINCT media,' / ' ORDER BY media) AS media,
           string_agg(DISTINCT codec,' / ' ORDER BY codec) AS codec,
           bool_and(lossless) AS lossless,bool_or(chosen) IS TRUE AS chosen,
           CASE WHEN count(sample_rate)=count(*) THEN min(sample_rate) END AS sample_rate,
           CASE WHEN count(bit_depth)=count(*) THEN min(bit_depth) END AS bit_depth,
           count(*) AS track_count,
           jsonb_agg(jsonb_build_object('track_id',track_id,'file_id',file_id)
                     ORDER BY disc_number,track_number,track_id) AS tracks
    FROM best GROUP BY album_id,release_id,title,year
), ranked AS (
    SELECT *,row_number() OVER (ORDER BY chosen DESC,lossless DESC,track_count DESC,
           bit_depth DESC NULLS LAST,sample_rate DESC NULLS LAST,(album_id=$2) DESC,album_id,release_id) AS rank
    FROM editions
), copies AS (
    SELECT DISTINCT ON (release_id,CASE WHEN release_id IS NULL THEN album_id END) * FROM ranked
    ORDER BY release_id,CASE WHEN release_id IS NULL THEN album_id END,rank
)
SELECT *,rank=1 AS preferred FROM copies ORDER BY rank
