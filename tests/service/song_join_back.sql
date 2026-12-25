-- Take back the joins of one album:
--   BEGIN; SET LOCAL heya.album='<album id>'; <this file> COMMIT;
-- then scan the library. The songs are never joined again (undone_at).

INSERT INTO entities(id,library_id,entity_key,kind,parent_id,title,sort_title,display_title,search_terms,year,release_date,duration_ms,rating,critic_rating,audience_rating,added_at,changed_at,available,uhd,hdr,lossless,several_files,min_age)
SELECT r.id,r.library_id,r.entity_key,r.kind,r.parent_id,r.title,r.sort_title,r.display_title,r.search_terms,r.year,r.release_date,r.duration_ms,r.rating,r.critic_rating,r.audience_rating,r.added_at,r.changed_at,r.available,r.uhd,r.hdr,r.lossless,r.several_files,r.min_age FROM song_joins j,
    jsonb_populate_record(NULL::entities,j.kept->'entity') r
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ON CONFLICT DO NOTHING;

INSERT INTO music_tracks(id,disc_number,track_number)
SELECT r.id,r.disc_number,r.track_number FROM song_joins j,
    jsonb_populate_record(NULL::music_tracks,j.kept->'track') r
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ON CONFLICT DO NOTHING;

INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state,language,refreshed_at,attempts,next_retry_at,last_error,review_choice_key,dismissed_fingerprint,season_order,document_key,lookup_request_key,refresh_request_key,lookup_retry_key,evidence_fingerprint,acoustid_entity,acoustid_receipt,acoustid_score,acoustid_delta_ms,acoustid_agreed,acoustid_alternatives,kind,review_group,review_group_key)
SELECT r.entity_id,r.provider_entity_key,r.match_state,r.language,r.refreshed_at,r.attempts,r.next_retry_at,r.last_error,r.review_choice_key,r.dismissed_fingerprint,r.season_order,r.document_key,r.lookup_request_key,r.refresh_request_key,r.lookup_retry_key,r.evidence_fingerprint,r.acoustid_entity,r.acoustid_receipt,r.acoustid_score,r.acoustid_delta_ms,r.acoustid_agreed,r.acoustid_alternatives,r.kind,r.review_group,r.review_group_key FROM song_joins j,
    jsonb_populate_record(NULL::entity_metadata,j.kept->'metadata') r
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ON CONFLICT DO NOTHING;

INSERT INTO entities_details(entity_id,key,ordinal,value)
SELECT d.entity_id,d.key,d.ordinal,d.value FROM song_joins j,
    jsonb_populate_recordset(NULL::entities_details,
        coalesce(nullif(j.kept->'details','null'),'[]')) d
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ON CONFLICT DO NOTHING;

UPDATE entity_files f SET entity_id=j.gone_id FROM song_joins j,
    jsonb_populate_recordset(NULL::entity_files,
        coalesce(nullif(j.kept->'files','null'),'[]')) k
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL AND f.entity_id=j.into_id AND f.file_id=k.file_id;

-- Progress of both as it was before the first join onto the song that stayed.
-- Plays since then stay in play_events.
CREATE TEMPORARY TABLE song_progress ON COMMIT DROP AS
SELECT DISTINCT ON (p.account_id,p.entity_id) p.* FROM song_joins j,
    jsonb_populate_recordset(NULL::entity_progress,
        coalesce(nullif(j.kept->'progress','null'),'[]')) p
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ORDER BY p.account_id,p.entity_id,j.joined_at;

DELETE FROM entity_progress p USING song_joins j
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
    AND p.entity_id IN (j.into_id,j.gone_id);

INSERT INTO entity_progress SELECT * FROM song_progress;

UPDATE play_events e SET entity_id=j.gone_id FROM song_joins j
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL AND e.id IN (SELECT value::uuid FROM jsonb_array_elements_text(
    coalesce(nullif(j.kept->'plays','null'),'[]')));

-- List and queue entries: those that moved point back, those that were
-- dropped as doubles return.
INSERT INTO list_items
SELECT i.* FROM song_joins j,
    jsonb_populate_recordset(NULL::list_items,
        coalesce(nullif(j.kept->'lists','null'),'[]')) i
    JOIN lists l ON l.id=i.list_id
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ON CONFLICT (id) DO UPDATE SET entity_id=excluded.entity_id;

UPDATE song_joins j SET undone_at=now() WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL;
