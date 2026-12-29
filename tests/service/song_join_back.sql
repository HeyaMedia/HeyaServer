-- Take back the joins of one album:
--   BEGIN; SET LOCAL heya.album='<album id>'; <this file> COMMIT;
-- then scan the library. The songs are never joined again (undone_at).

INSERT INTO entities(id,library_id,entity_key,kind,parent_id,title,sort_title,display_title,search_terms,year,release_date,duration_ms,rating,critic_rating,audience_rating,added_at,changed_at,available,uhd,hdr,lossless,several_files,min_age)
SELECT r.id,r.library_id,r.entity_key,r.kind,r.parent_id,r.title,r.sort_title,r.display_title,r.search_terms,r.year,r.release_date,r.duration_ms,r.rating,r.critic_rating,r.audience_rating,r.added_at,r.changed_at,r.available,r.uhd,r.hdr,r.lossless,r.several_files,r.min_age FROM song_joins j,
    jsonb_populate_record(NULL::entities,j.kept->'entity') r
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ON CONFLICT DO NOTHING;

INSERT INTO entity_specs(kind,id,disc_number,track_number)
SELECT 'track',r.id,r.disc_number,r.track_number FROM song_joins j,
    jsonb_populate_record(NULL::entity_specs,j.kept->'track') r
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ON CONFLICT DO NOTHING;

INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state,language,refreshed_at,attempts,next_retry_at,last_error,review_choice_key,dismissed_fingerprint,season_order,document_key,lookup_request_key,refresh_request_key,lookup_retry_key,evidence_fingerprint,acoustid_entity,acoustid_receipt,acoustid_score,acoustid_delta_ms,acoustid_agreed,acoustid_alternatives,kind,review_group,review_group_key)
SELECT r.entity_id,r.provider_entity_key,r.match_state,r.language,r.refreshed_at,r.attempts,r.next_retry_at,r.last_error,r.review_choice_key,r.dismissed_fingerprint,r.season_order,r.document_key,r.lookup_request_key,r.refresh_request_key,r.lookup_retry_key,r.evidence_fingerprint,r.acoustid_entity,r.acoustid_receipt,r.acoustid_score,r.acoustid_delta_ms,r.acoustid_agreed,r.acoustid_alternatives,r.kind,r.review_group,r.review_group_key FROM song_joins j,
    jsonb_populate_record(NULL::entity_metadata,j.kept->'metadata') r
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ON CONFLICT DO NOTHING;

INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
SELECT 'detail',d.entity_id,d.key,d.ordinal,d.value FROM song_joins j,
    jsonb_populate_recordset(NULL::entity_fields,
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
    jsonb_populate_recordset(NULL::account_items,
        coalesce(nullif(j.kept->'progress','null'),'[]')) p
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
    AND p.position_unit IS NOT NULL
ORDER BY p.account_id,p.entity_id,j.joined_at;

DELETE FROM account_items p USING song_joins j
WHERE p.position_unit IS NOT NULL AND p.shift_ms IS NULL AND j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
    AND p.entity_id IN (j.into_id,j.gone_id);

-- Keep a lyric choice even where there was no progress before the join.
UPDATE account_items p SET
    position=NULL,position_unit=NULL,finished=NULL,play_count=NULL,
    last_played_at=NULL,preferred_file_id=NULL,continue_hidden=NULL,reading_file_id=NULL,
    reading_spine_item=NULL,reading_page=NULL,reading_progression=NULL,audiobook_chapter_id=NULL,
    undo_expires_at=NULL,previous_position=NULL,previous_position_unit=NULL,previous_finished=NULL,
    previous_play_count=NULL,previous_last_played_at=NULL,previous_preferred_file_id=NULL,previous_continue_hidden=NULL,
    previous_reading_file_id=NULL,previous_reading_spine_item=NULL,previous_reading_page=NULL,previous_reading_progression=NULL,
    previous_audiobook_chapter_id=NULL,updated_at=NULL,last_observed_at=NULL,shelf_changed_at=NULL,
    position_unknown=NULL,previous_position_unknown=NULL,undo_token=NULL,undo_root_id=NULL,
    undo_total=NULL,of_song=NULL,season_id=NULL
FROM song_joins j
WHERE p.position_unit IS NOT NULL AND p.shift_ms IS NOT NULL
    AND j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
    AND p.entity_id IN (j.into_id,j.gone_id);

INSERT INTO account_items(
    account_id,entity_id,position,position_unit,
    finished,play_count,last_played_at,preferred_file_id,
    continue_hidden,reading_file_id,reading_spine_item,reading_page,
    reading_progression,audiobook_chapter_id,undo_expires_at,previous_position,
    previous_position_unit,previous_finished,previous_play_count,previous_last_played_at,
    previous_preferred_file_id,previous_continue_hidden,previous_reading_file_id,previous_reading_spine_item,
    previous_reading_page,previous_reading_progression,previous_audiobook_chapter_id,updated_at,
    last_observed_at,shelf_changed_at,position_unknown,previous_position_unknown,
    undo_token,undo_root_id,undo_total,of_song,
    season_id)
SELECT account_id,entity_id,position,position_unit,
    finished,play_count,last_played_at,preferred_file_id,
    continue_hidden,reading_file_id,reading_spine_item,reading_page,
    reading_progression,audiobook_chapter_id,undo_expires_at,previous_position,
    previous_position_unit,previous_finished,previous_play_count,previous_last_played_at,
    previous_preferred_file_id,previous_continue_hidden,previous_reading_file_id,previous_reading_spine_item,
    previous_reading_page,previous_reading_progression,previous_audiobook_chapter_id,updated_at,
    last_observed_at,shelf_changed_at,position_unknown,previous_position_unknown,
    undo_token,undo_root_id,undo_total,of_song,
    season_id FROM song_progress
ON CONFLICT (account_id,entity_id) DO UPDATE SET
    position=excluded.position,position_unit=excluded.position_unit,finished=excluded.finished,play_count=excluded.play_count,
    last_played_at=excluded.last_played_at,preferred_file_id=excluded.preferred_file_id,continue_hidden=excluded.continue_hidden,reading_file_id=excluded.reading_file_id,
    reading_spine_item=excluded.reading_spine_item,reading_page=excluded.reading_page,reading_progression=excluded.reading_progression,audiobook_chapter_id=excluded.audiobook_chapter_id,
    undo_expires_at=excluded.undo_expires_at,previous_position=excluded.previous_position,previous_position_unit=excluded.previous_position_unit,previous_finished=excluded.previous_finished,
    previous_play_count=excluded.previous_play_count,previous_last_played_at=excluded.previous_last_played_at,previous_preferred_file_id=excluded.previous_preferred_file_id,previous_continue_hidden=excluded.previous_continue_hidden,
    previous_reading_file_id=excluded.previous_reading_file_id,previous_reading_spine_item=excluded.previous_reading_spine_item,previous_reading_page=excluded.previous_reading_page,previous_reading_progression=excluded.previous_reading_progression,
    previous_audiobook_chapter_id=excluded.previous_audiobook_chapter_id,updated_at=excluded.updated_at,last_observed_at=excluded.last_observed_at,shelf_changed_at=excluded.shelf_changed_at,
    position_unknown=excluded.position_unknown,previous_position_unknown=excluded.previous_position_unknown,undo_token=excluded.undo_token,undo_root_id=excluded.undo_root_id,
    undo_total=excluded.undo_total,of_song=excluded.of_song,season_id=excluded.season_id;

UPDATE play_events e SET entity_id=j.gone_id FROM song_joins j
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL AND e.id IN (SELECT value::uuid FROM jsonb_array_elements_text(
    coalesce(nullif(j.kept->'plays','null'),'[]')));

-- List and queue entries: those that moved point back, those that were
-- dropped as doubles return.
INSERT INTO list_items(origin,id,list_id,entity_id,position,
    original_position,offset_ms,note,queue_removed,
    queue_shuffle_added,bookmark_chapter_id,bookmark_page,queue_dj_added,
    bookmark_file_id)
SELECT 'saved',i.id,i.list_id,i.entity_id,i.position,
    i.original_position,i.offset_ms,i.note,i.queue_removed,
    i.queue_shuffle_added,i.bookmark_chapter_id,i.bookmark_page,i.queue_dj_added,
    i.bookmark_file_id FROM song_joins j,
    jsonb_populate_recordset(NULL::list_items,
        coalesce(nullif(j.kept->'lists','null'),'[]')) i
    JOIN lists l ON coalesce(i.origin,'saved')='saved' AND l.origin='saved' AND l.id=i.list_id
WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL
ON CONFLICT (id) DO UPDATE SET entity_id=excluded.entity_id WHERE list_items.origin='saved';

UPDATE song_joins j SET undone_at=now() WHERE j.album_id=current_setting('heya.album')::uuid AND j.undone_at IS NULL;
