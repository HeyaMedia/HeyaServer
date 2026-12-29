-- Verification only. Reconstruct the old rows, including generated fields, for the hash checks.
-- Legacy playlist_links must be empty. The transfer checks River separately.
CREATE SCHEMA check_0217;

CREATE VIEW check_0217.accounts AS
SELECT id, username, password_hash, is_admin, disabled, profile_revision, all_libraries, max_video_height,
       max_video_kbps, max_music_kbps, may_convert_video, max_streams, may_download, may_edit_metadata,
       may_see_activity, max_age, show_unrated, may_translate, may_fetch_subtitles, may_share_playing,
       room_invitations, outside_max_streams, outside_max_video_height, outside_max_video_kbps,
       outside_max_music_kbps, may_use_mcp, mcp_off, may_use_ai, ai_off, ai_history, may_request
FROM heya_server.accounts;

CREATE VIEW check_0217.account_sessions AS
SELECT id, account_id, token_hash, device_name, created_at, last_seen_at, expires_at, revoked_at, api_token, app,
       read_only, used_by
FROM heya_server.account_sessions;

CREATE VIEW check_0217.app_passwords AS
SELECT session_id, sealed
FROM heya_server.app_passwords;

CREATE VIEW check_0217.app_settings AS
SELECT account_id, app, page, key, value
FROM heya_server.app_settings;

CREATE VIEW check_0217.device_abilities AS
SELECT account_id, app, device_name, av1, hevc, ten_bit, hdr, dts, truehd, max_height, updated_at
FROM heya_server.device_abilities;

CREATE VIEW check_0217.library_access AS
SELECT account_id, library_id
FROM heya_server.library_access;

CREATE VIEW check_0217.config AS
SELECT account_id, key, value, updated_at
FROM heya_server.config;

CREATE VIEW check_0217.libraries_config AS
SELECT library_id, library_path_id, key, value, updated_at
FROM heya_server.libraries_config;

CREATE VIEW check_0217.profile_marks AS
SELECT account_id, section, revision
FROM heya_server.revisions WHERE scope = 'profile';

CREATE VIEW check_0217.change_marks AS
SELECT account_id, revision
FROM heya_server.revisions WHERE scope = 'changes';

CREATE VIEW check_0217.profile_pending AS
SELECT tx, account_id, section
FROM heya_server.profile_pending;

CREATE VIEW check_0217.translation_shares AS
SELECT account_id, day, characters
FROM heya_server.usage_buckets WHERE unit = 'account_characters';

CREATE VIEW check_0217.subtitle_downloads AS
SELECT account_id, day, downloads
FROM heya_server.usage_buckets WHERE unit = 'downloads';

CREATE VIEW check_0217.translation_use AS
SELECT maker, month, characters
FROM heya_server.usage_buckets WHERE unit = 'provider_characters';

CREATE VIEW check_0217.ai_months AS
SELECT month, micros
FROM heya_server.usage_buckets WHERE unit = 'ai_micros';

CREATE VIEW check_0217.ai_use AS
SELECT month, task, model, micros, requests, input_tokens, output_tokens
FROM heya_server.ai_use;

CREATE VIEW check_0217.libraries AS
SELECT id, name, kind, removed_at
FROM heya_server.libraries;

CREATE VIEW check_0217.library_paths AS
SELECT id, library_id, path, local_path, answered_at
FROM heya_server.library_paths;

CREATE VIEW check_0217.library_files AS
SELECT id, library_path_id, path, size_bytes, modified_at, class, status, probed_at, container, duration_ms,
       content_stamp, inspection_pending, rescan_needed, verification_needed, retry_count, last_error,
       primary_file_id, library_id, primary_scope, markers_checked_at, markers_check_failed, markers_detected_stamp,
       created_at, arrived_at, missing_since
FROM heya_server.library_files;

CREATE VIEW check_0217.file_streams AS
SELECT id, file_id, kind, source, stream_index, codec, language, title, channels, width, height, bitrate_bps, hdr,
       color_transfer, color_primaries, is_default, is_forced, external_path, gapless_delay_samples,
       gapless_padding_samples, track_gain_db, album_gain_db, downloaded_by, provider, hearing_impaired,
       provider_file
FROM heya_server.file_streams;

CREATE VIEW check_0217.file_tempo AS
SELECT file_id, bpm
FROM heya_server.file_tempo;

CREATE VIEW check_0217.file_segments AS
SELECT id, file_id, kind, title, start_ms, end_ms, ordinal, detection_signature, chapter_ref, source
FROM heya_server.segments WHERE owner = 'file';

CREATE VIEW check_0217.podcast_chapters AS
SELECT episode_id, episode_start_ms AS start_ms, title
FROM heya_server.segments WHERE owner = 'podcast';

CREATE VIEW check_0217.saved_files AS
SELECT id, library_path_id, path, kind, entity_id, source, original_sha256, size_bytes, sha256, before_sha256,
       finished_at, file_id
FROM heya_server.file_operations WHERE operation = 'save';

CREATE VIEW check_0217.trashed_files AS
SELECT id, removal_id, library_path_id, file_id, path, size_bytes, modified_us, removed_by, removed_at, moved_at
FROM heya_server.file_operations WHERE operation = 'trash';

CREATE VIEW check_0217.entity_files AS
SELECT entity_id, file_id, part_number, edition_label, library_id
FROM heya_server.entity_files;

CREATE VIEW check_0217.scan_checkpoints AS
SELECT library_path_id, branch_path, relative_path, branch_fingerprint, size_bytes, modified_at, content_stamp,
       skip_reason, settled_job, settled_at
FROM heya_server.scan_checkpoints;

CREATE VIEW check_0217.scan_missing AS
SELECT file_id, library_path_id, job_id, reason, found_at
FROM heya_server.scan_missing;

CREATE VIEW check_0217.preview_names AS
SELECT file_id, stamp, format, name
FROM heya_server.preview_names;

CREATE VIEW check_0217.trickplay_sets AS
SELECT file_id, folder, columns, rows, interval_ms, pictures, video_stamp, sheets_stamp
FROM heya_server.trickplay_sets;

CREATE VIEW check_0217.entities AS
SELECT id, library_id, entity_key, kind, parent_id, title, sort_title, display_title, search_terms, year,
       release_date, duration_ms, rating, critic_rating, audience_rating, added_at, changed_at, available, uhd, hdr,
       lossless, parent_kind, search_title, search_loose, several_files, min_age, dolby_vision, hdr10_plus, atmos
FROM heya_server.entities;

CREATE VIEW check_0217.tv_series AS
SELECT id, anime, status, episode_order, kind, order_choice
FROM heya_server.entity_specs WHERE kind = 'series';

CREATE VIEW check_0217.tv_seasons AS
SELECT id, season_number, kind
FROM heya_server.entity_specs WHERE kind = 'season';

CREATE VIEW check_0217.tv_episodes AS
SELECT id, episode_number, absolute_number, kind, tvdb_season, tvdb_number
FROM heya_server.entity_specs WHERE kind = 'episode';

CREATE VIEW check_0217.music_artists AS
SELECT id, artist_type, kind
FROM heya_server.entity_specs WHERE kind = 'artist';

CREATE VIEW check_0217.music_albums AS
SELECT id, release_type, primary_artist_id, kind, loudness_lufs, true_peak_dbtp, loudness_key
FROM heya_server.entity_specs WHERE kind = 'album';

CREATE VIEW check_0217.music_tracks AS
SELECT id, disc_number, track_number, kind
FROM heya_server.entity_specs WHERE kind = 'track';

CREATE VIEW check_0217.entities_details AS
SELECT entity_id, key, ordinal, value
FROM heya_server.entity_fields WHERE field_type = 'detail';

CREATE VIEW check_0217.entity_names AS
SELECT entity_id, "position", name, search_name, language, source
FROM heya_server.entity_fields WHERE field_type = 'name';

CREATE VIEW check_0217.entity_overrides AS
SELECT entity_id, key, value, original
FROM heya_server.entity_fields WHERE field_type = 'edit';

CREATE VIEW check_0217.title_streams AS
SELECT entity_id AS title_id, field, value
FROM heya_server.entity_facets WHERE facet = 'stream';

CREATE VIEW check_0217.item_audio_codecs AS
SELECT entity_id, codec
FROM heya_server.entity_facets WHERE facet = 'codec';

CREATE VIEW check_0217.album_labels AS
SELECT entity_id AS album_id, label, name, main
FROM heya_server.entity_facets WHERE facet = 'label';

CREATE VIEW check_0217.entity_copies AS
SELECT entity_id, group_id, library_id, kind, available, lossless, documented
FROM heya_server.entity_copies;

CREATE VIEW check_0217.entity_metadata AS
SELECT entity_id, provider_entity_key, match_state, language, refreshed_at, attempts, next_retry_at, last_error,
       review_choice_key, dismissed_fingerprint, season_order, document_key, lookup_request_key, refresh_request_key,
       lookup_retry_key, evidence_fingerprint, acoustid_entity, acoustid_receipt, acoustid_score, acoustid_delta_ms,
       acoustid_agreed, acoustid_alternatives, kind, review_group, review_group_key, names_for
FROM heya_server.entity_metadata;

CREATE VIEW check_0217.metadata_undo AS
SELECT batch_id, root_id, entity_id, account_id, rule, accepted_at, undone_at, choice_key, had_row, match_state,
       provider_entity_key, language, refreshed_at, attempts, next_retry_at, last_error, review_choice_key,
       dismissed_fingerprint, document_key, lookup_request_key, refresh_request_key, evidence_fingerprint,
       review_group, review_group_key, no_year, year
FROM heya_server.metadata_undo;

CREATE VIEW check_0217.review_fixes AS
SELECT id, library_id, kind, account_id, state, paused, created_at, finished_at, asking, ai_trouble
FROM heya_server.review_fixes;

CREATE VIEW check_0217.review_fix_items AS
SELECT fix_id, entity_id, lookup_request_key, rule, reason, record_id, record_title, record_artist, record_year,
       result, asked, why, chosen
FROM heya_server.review_fix_items;

CREATE VIEW check_0217.rating_ages AS
SELECT country, kind, rating, age
FROM heya_server.rating_ages;

CREATE VIEW check_0217.age_due AS
SELECT entity_id
FROM heya_server.age_due;

CREATE VIEW check_0217.explicit_songs AS
SELECT entity_id, source
FROM heya_server.explicit_songs;

CREATE VIEW check_0217.genres AS
SELECT key, name
FROM heya_server.genres;

CREATE VIEW check_0217.library_counts AS
SELECT id, library_id, kind, items, roots
FROM heya_server.library_deltas WHERE measure = 'titles';

CREATE VIEW check_0217.library_sizes AS
SELECT id, library_id, files, bytes
FROM heya_server.library_deltas WHERE measure = 'files';

CREATE VIEW check_0217.genre_counts AS
SELECT id, library_id, kind, genre, items
FROM heya_server.library_deltas WHERE measure = 'genre';

CREATE VIEW check_0217.letter_counts AS
SELECT id, library_id, kind, first, items
FROM heya_server.library_deltas WHERE measure = 'letter';

CREATE VIEW check_0217.season_counts AS
SELECT season_id, episodes, newest_at
FROM heya_server.season_counts;

CREATE VIEW check_0217.video_embeddings AS
SELECT entity_id, model, fingerprint, terms, embedding
FROM heya_server.video_embeddings;

CREATE VIEW check_0217.artwork_colors AS
SELECT version, colors
FROM heya_server.artwork_colors;

CREATE VIEW check_0217.people AS
SELECT id, name, photo, external_keys, details, search_name
FROM heya_server.people;

CREATE VIEW check_0217.credits AS
SELECT entity_id, person_id, role, "character", job, department, ordinal
FROM heya_server.item_credits WHERE credit_type = 'person';

CREATE VIEW check_0217.music_credits AS
SELECT entity_id, artist_id, role, record, "position"
FROM heya_server.item_credits WHERE credit_type = 'artist';

CREATE VIEW check_0217.artist_credit_reads AS
SELECT record, entity_id
FROM heya_server.artist_credit_reads;

CREATE VIEW check_0217.artist_credits AS
SELECT record, "position", artist_record, name, mbid, featured
FROM heya_server.artist_credits;

CREATE VIEW check_0217.music_person_credits AS
SELECT entity_id, n, album_id, library_id, role, name, folded, mbid, artist_id
FROM heya_server.credit_entries WHERE entry_type = 'person';

CREATE VIEW check_0217.music_work_credits AS
SELECT entity_id, n, album_id, library_id, mbid, title, folded, movement, number
FROM heya_server.credit_entries WHERE entry_type = 'work';

CREATE VIEW check_0217.music_role_people AS
SELECT library_id, fingerprint, role, key, name, spellings, mbid, artist_id, tracks, albums
FROM heya_server.credit_totals WHERE entry_type = 'person';

CREATE VIEW check_0217.music_work_titles AS
SELECT library_id, fingerprint, key, title, spellings, mbid, composer_keys, composers, recordings, movements
FROM heya_server.credit_totals WHERE entry_type = 'work';

CREATE VIEW check_0217.credit_guests AS
SELECT library_id, credit, name, seen, checked_at
FROM heya_server.credit_guests;

CREATE VIEW check_0217.music_contributors AS
SELECT id, entity_id, source, ordinal, role, label, name, join_phrase, instrument, artist_id, musicbrainz_key
FROM heya_server.music_contributors;

CREATE VIEW check_0217.music_works AS
SELECT id, entity_id, source, ordinal, musicbrainz_key, title, movement, movement_number, movement_total
FROM heya_server.music_works;

CREATE VIEW check_0217.music_name_people AS
SELECT library_id, scope_id, folded, mbid
FROM heya_server.music_name_people;

CREATE VIEW check_0217.music_artist_names AS
SELECT name, mbid, title, checked_at, tried_at
FROM heya_server.music_artist_names;

CREATE VIEW check_0217.music_cover_choices AS
SELECT entity_id, library_path_id, path, url, instead_of, decided_at
FROM heya_server.music_cover_choices;

CREATE VIEW check_0217.music_picture_marks AS
SELECT source, width, height, mark, trimmed, colour, sharpness
FROM heya_server.music_picture_marks;

CREATE VIEW check_0217.music_places AS
SELECT entity_id, role, place, name, area, city
FROM heya_server.music_places;

CREATE VIEW check_0217.music_labels AS
SELECT album_id, label, ordinal, name, catalog_number
FROM heya_server.music_labels;

CREATE VIEW check_0217.music_covers AS
SELECT track_id, work
FROM heya_server.music_covers;

CREATE VIEW check_0217.album_editions AS
SELECT album_id, record_id, record_title, deezer, apple, barcode, songs, fitting, record_songs, tied, state,
       files_version, checked_at, searched_at, editions_hash
FROM heya_server.album_editions;

CREATE VIEW check_0217.artist_releases AS
SELECT artist_id, release_id, kind, title, released_on, cover
FROM heya_server.artist_releases;

CREATE VIEW check_0217.song_joins AS
SELECT gone_id, gone_key, library_id, into_id, album_id, kept, joined_at, undone_at
FROM heya_server.song_joins;

CREATE VIEW check_0217.song_lyrics AS
SELECT entity_id, source, remote_id, place, timing, format, body, etag, matched_title, matched_duration_ms,
       credit_name, credit_url, song_url, asked_for, asked_at, due_at
FROM heya_server.song_lyrics;

CREATE VIEW check_0217.lyrics_translations AS
SELECT text_digest, language, maker, lines, source_language, made_at
FROM heya_server.lyrics_translations;

CREATE VIEW check_0217.on_screen_files AS
SELECT file_id, stamp, state, at
FROM heya_server.on_screen_files;

CREATE VIEW check_0217.on_screen_groups AS
SELECT file_id, face_group, person_id, face
FROM heya_server.on_screen_groups;

CREATE VIEW check_0217.known_faces AS
SELECT id, series_id, person_id, model, face
FROM heya_server.face_examples WHERE example_type = 'automatic';

CREATE VIEW check_0217.named_faces AS
SELECT id, entity_id, person_id, model, face, named_at
FROM heya_server.face_examples WHERE example_type = 'manual';

CREATE VIEW check_0217.on_screen_times AS
SELECT file_id, person_id, from_ms, to_ms, x, face_group
FROM heya_server.face_intervals WHERE interval_type = 'display';

CREATE VIEW check_0217.on_screen_faces AS
SELECT file_id, observed_group AS face_group, from_ms, to_ms, x
FROM heya_server.face_intervals WHERE interval_type = 'observation';

CREATE VIEW check_0217.album_labels_due AS
SELECT id, album_id
FROM heya_server.work WHERE queue = 'labels';

CREATE VIEW check_0217.album_plays_due AS
SELECT id, account_id, album_id
FROM heya_server.work WHERE queue = 'plays';

CREATE VIEW check_0217.barcode_due AS
SELECT entity_id
FROM heya_server.work WHERE queue = 'barcode';

CREATE VIEW check_0217.entity_copies_due AS
SELECT changed_id AS entity_id
FROM heya_server.work WHERE queue = 'copies';

CREATE VIEW check_0217.music_collections_due AS
SELECT id, artist_id
FROM heya_server.work WHERE queue = 'collections';

CREATE VIEW check_0217.music_credits_due AS
SELECT entity_id
FROM heya_server.work WHERE queue = 'credits';

CREATE VIEW check_0217.music_names_due AS
SELECT id, folded
FROM heya_server.work WHERE queue = 'names';

CREATE VIEW check_0217.preview_names_due AS
SELECT file_id, changes
FROM heya_server.work WHERE queue = 'previews';

CREATE VIEW check_0217.title_streams_due AS
SELECT id, changed_id AS entity_id
FROM heya_server.work WHERE queue = 'streams';

CREATE VIEW check_0217.music_credit_names AS
SELECT id, work, folded, mbid
FROM heya_server.work WHERE queue = 'credit_names';

CREATE VIEW check_0217.entities_unlisted AS
SELECT entity_id
FROM heya_server.work WHERE queue = 'unlisted';

CREATE VIEW check_0217.library_files_untitled AS
SELECT file_id
FROM heya_server.work WHERE queue = 'untitled';

CREATE VIEW check_0217.file_steps AS
SELECT file_id, step, version, stamp, state, tries, retry_at, reason, request_key, done_at
FROM heya_server.file_steps;

CREATE VIEW check_0217.background_checks AS
SELECT step AS job, entity_id, input_state AS state, due_at, waited
FROM heya_server.steps WHERE family = 'check';

CREATE VIEW check_0217.saved_titles AS
SELECT entity_id, done_at AS looked_at
FROM heya_server.steps WHERE family = 'sidecar';

CREATE VIEW check_0217.artist_releases_read AS
SELECT entity_id AS artist_id, document_key
FROM heya_server.steps WHERE family = 'releases';

CREATE VIEW check_0217.video_made AS
SELECT file_id, step AS kind, stamp, outcome, done_at AS at
FROM heya_server.steps WHERE family = 'video';

CREATE VIEW check_0217.unmeasured_songs AS
SELECT file_id, stamp, result, parts, decoded_ms, reason, done_at AS noted_at
FROM heya_server.steps WHERE family = 'diagnosis';

CREATE VIEW check_0217.background_rounds AS
SELECT job, marked_at, sweep_started_at, sweep_after, changes
FROM heya_server.passes WHERE pass_type = 'round';

CREATE VIEW check_0217.metadata_sync AS
SELECT feed_key, cursor, last_sync_at, stream_key
FROM heya_server.passes WHERE pass_type = 'feed';

CREATE VIEW check_0217.radio_directory AS
SELECT single, due_at, read_at, "position"
FROM heya_server.passes WHERE pass_type = 'radio';

CREATE VIEW check_0217.file_steps_fill AS
SELECT only_one, filled_to, done_at
FROM heya_server.passes WHERE pass_type = 'fill';

CREATE VIEW check_0217.file_step_versions AS
SELECT step, version, since
FROM heya_server.file_step_versions;

CREATE VIEW check_0217.sonic_analysis AS
SELECT file_id, model_version, fingerprint, tempo_bpm, musical_key, loudness_lufs, waveform_summary, embedding, tags,
       tag_scores, styles, style_scores, analyzed_at, analyzed_ms, active_start_ms, active_end_ms, mono_lufs,
       mono_true_peak, true_peak_dbtp, elapsed_ms, provider_name, timing_providers, timing_verified, timing_us,
       timing_cosine, timing_errors, projection_bands, clap_embedding, acoustid_stamp, acoustid_outcome,
       acoustid_key, acoustid_attempts, acoustid_retry_at, acoustid_checked_at, acoustid_error, loudness_blocks,
       clap_version
FROM heya_server.sonic_analysis;

CREATE VIEW check_0217.song_edges AS
SELECT m.file_id, a.version::smallint AS version, length_ms, sound_start_ms, sound_end_ms, fade_in_end_ms,
       fade_out_start_ms, opening, ending, ending_start_ms
FROM heya_server.file_mix m
LEFT JOIN heya_server.file_steps a ON a.file_id=m.file_id AND a.step='edges'
WHERE length_ms IS NOT NULL;

CREATE VIEW check_0217.song_beats AS
SELECT m.file_id, a.version::smallint AS version, tempo_bpm, start_beat_ms, start_bar_ms, start_from_ms, start_low,
       start_all, end_beat_ms, end_bar_ms, end_to_ms, end_low, end_all, a.done_at AS measured_at
FROM heya_server.file_mix m
LEFT JOIN heya_server.file_steps a ON a.file_id=m.file_id AND a.step='beats'
WHERE has_beats;

CREATE VIEW check_0217.acoustid_answers AS
SELECT file_id, stamp, receipt, candidates, asked_at
FROM heya_server.acoustid_answers;

CREATE VIEW check_0217.acoustid_connection AS
SELECT id, state, sealed_key, link, code, expires_at, connected_at, checked_at
FROM heya_server.acoustid_connection;

CREATE VIEW check_0217.entity_progress AS
SELECT account_id, entity_id, "position", position_unit, finished, play_count, last_played_at, preferred_file_id,
       continue_hidden, reading_file_id, reading_spine_item, reading_page, reading_progression, audiobook_chapter_id,
       undo_expires_at, previous_position, previous_position_unit, previous_finished, previous_play_count,
       previous_last_played_at, previous_preferred_file_id, previous_continue_hidden, previous_reading_file_id,
       previous_reading_spine_item, previous_reading_page, previous_reading_progression,
       previous_audiobook_chapter_id, updated_at, last_observed_at, shelf_changed_at, position_unknown,
       previous_position_unknown, undo_token, undo_root_id, undo_total, of_song, season_id
FROM heya_server.account_items WHERE position_unit IS NOT NULL;

CREATE VIEW check_0217.song_lyrics_choices AS
SELECT account_id, entity_id, chosen, hidden, shift_ms
FROM heya_server.account_items WHERE shift_ms IS NOT NULL;

CREATE VIEW check_0217.account_album_plays AS
SELECT account_id, album_id, plays, taste, last_played_at
FROM heya_server.account_album_plays;

CREATE VIEW check_0217.play_events AS
SELECT id, account_id, entity_id, playback_id, started_at, last_at, last_position_ms, played_ms, completed,
       device_name, scrobbled_at, lastfm_sent_at, source, kind
FROM heya_server.play_events;

CREATE VIEW check_0217.outside_listens AS
SELECT id, account_id, source, artist, album, title, artist_key, title_key, started_at, played_ms, recording
FROM heya_server.outside_listens;

CREATE VIEW check_0217.outside_seen AS
SELECT account_id, song, open
FROM heya_server.outside_seen;

CREATE VIEW check_0217.account_imports AS
SELECT account_id, source, id, state, error, wanted, place, counts, starts, started_at, updated_at
FROM heya_server.account_imports;

CREATE VIEW check_0217.play_imports AS
SELECT account_id, at, undone_at
FROM heya_server.play_imports;

CREATE VIEW check_0217.play_import_items AS
SELECT account_id, entity_id, had_row, before_position, before_unit, before_finished, before_count, before_last,
       before_updated, after_position, after_unit, after_finished, after_count, after_last
FROM heya_server.play_import_items;

CREATE VIEW check_0217.play_import_kinds AS
SELECT account_id, kind, found, unsure, missing, left_out, watched, resume, plays_dated, plays_only_counted,
       already_here, newer_here
FROM heya_server.play_import_kinds;

CREATE VIEW check_0217.playback_sessions AS
SELECT id, account_id, account_session_id, file_id, ticket_hash, file_stamp, created_at, expires_at, last_read_at,
       mode, container, video_codec, audio_codec, subtitle_codec, quality, video_stream_id, audio_stream_id,
       subtitle_stream_id, next_entity_id, entity_id, counted_at, last_observed_at, listened_ms, part_start_ms,
       part_duration_ms, video_stream_kind, audio_stream_kind, subtitle_stream_kind, heard_at, paused, outside,
       paused_at
FROM heya_server.playbacks;

CREATE VIEW check_0217.playback_plans AS
SELECT id AS playback_id, state, boundaries, song_copy
FROM heya_server.playbacks WHERE state IS NOT NULL;

CREATE VIEW check_0217.cast_devices AS
SELECT id, device_key, name, model, address, port, shows_video, by_hand, everyone, seen_at
FROM heya_server.cast_devices;

CREATE VIEW check_0217.cast_device_seen AS
SELECT account_id, device_id, seen_at
FROM heya_server.cast_device_seen;

CREATE VIEW check_0217.cast_device_accounts AS
SELECT device_id, account_id
FROM heya_server.cast_device_accounts;

CREATE VIEW check_0217.cast_playbacks AS
SELECT session_id, device_key, model, address, port, shows_video, server_url, app_session, entity_id, file_id,
       playback_id, is_video, start_ms, duration_ms, play_id, started_at, repeats, audio_track, subtitle_track,
       stream_ms, dj_mixing
FROM heya_server.cast_playbacks;

CREATE VIEW check_0217.rooms AS
SELECT id, host_id, name, link_hash, entry_id, entry_position, playing, place_ms, place_at, waits_until, revision,
       created_at, empty_since
FROM heya_server.rooms;

CREATE VIEW check_0217.room_items AS
SELECT id, room_id, "position", entity_id, edition_label, duration_ms, added_by, added_at
FROM heya_server.room_items;

CREATE VIEW check_0217.room_members AS
SELECT room_id, account_id, state, invited_by, joined_at, last_seen_at
FROM heya_server.room_members;

CREATE VIEW check_0217.room_messages AS
SELECT id, room_id, account_id, kind, text, entry_id, place_ms, sent_at
FROM heya_server.room_messages;

CREATE VIEW check_0217.room_outputs AS
SELECT room_id, account_id, device_id, kind, delay_ms
FROM heya_server.room_outputs;

CREATE VIEW check_0217.lists AS
SELECT id, account_id, type, name, current_item_id, shuffle, repeat_mode, collection_key, seed_key, queue_purpose,
       queue_shuffle_seed, queue_music_seed_id, queue_music_remaining, queue_music_approximate, queue_page_view,
       queue_page_library_id, queue_page_entity_id, queue_page_list_id, queue_page_sort, queue_page_order,
       queue_page_limit, queue_page_offset, updated_at, queue_dj, rules, pin_position, cover, description, tags,
       unlearned, mix
FROM heya_server.lists WHERE origin = 'saved';

CREATE VIEW check_0217.smart_rounds AS
SELECT id AS list_id, round, round_rules AS rules, until
FROM heya_server.lists WHERE round IS NOT NULL;

CREATE VIEW check_0217.music_mix_lists AS
SELECT account_id, mix_key AS mix, kind, title, mix_description AS description, made_at, expires_at, renew_at,
       revision, turn, libraries, place, about, personal
FROM heya_server.lists WHERE origin = 'mix';

CREATE VIEW check_0217.list_items AS
SELECT id, list_id, entity_id, "position", original_position, offset_ms, note, queue_removed, queue_shuffle_added,
       bookmark_chapter_id, bookmark_page, queue_dj_added, bookmark_file_id
FROM heya_server.list_items WHERE origin = 'saved';

CREATE VIEW check_0217.smart_round_songs AS
SELECT round_list_id AS list_id, round, round_position AS "position", entity_id AS song_id
FROM heya_server.list_items WHERE origin = 'round';

CREATE VIEW check_0217.music_mix_songs AS
SELECT account_id, mix_key AS mix, mix_position AS "position", entity_id AS song_id, reason, reason_values
FROM heya_server.list_items WHERE origin = 'mix';

CREATE VIEW check_0217.list_members AS
SELECT list_id, account_id, may_change, pin_position, added_at
FROM heya_server.list_members;

CREATE VIEW check_0217.list_additions AS
SELECT list_id, entity_id, account_id
FROM heya_server.list_additions;

CREATE VIEW check_0217.list_links AS
SELECT id, list_id, connection_id, remote_id, direction, generated, series, remote_name, agreed_name,
       agreed_description, remote_changed_at, synced_at, attempted_at, error, waiting, waiting_token, waiting_added,
       waiting_removed
FROM heya_server.list_links;

CREATE VIEW check_0217.service_writes AS
SELECT id AS link_id, plan, started_at
FROM heya_server.list_links WHERE plan IS NOT NULL;

CREATE VIEW check_0217.list_link_items AS
SELECT link_id, "position", remote_item, remote_entry, entity_id, kind, title, artist, album, season_number,
       episode_number, duration_ms, path, size_bytes, mbid, imdb, tmdb, tvdb, state, proof
FROM heya_server.list_link_items;

CREATE VIEW check_0217.list_orders AS
SELECT id, list_id, "position", name, description
FROM heya_server.collection_orders WHERE category = 'viewing';

CREATE VIEW check_0217.music_collections AS
SELECT id, title, artist, artist_key, title_key, musicbrainz_id
FROM heya_server.collection_orders WHERE category = 'series';

CREATE VIEW check_0217.list_order_items AS
SELECT view_order_id AS order_id, "position", record, kind, title, year, first_episode, last_episode
FROM heya_server.collection_slots WHERE category = 'viewing';

CREATE VIEW check_0217.music_collection_places AS
SELECT collection_id, place, special, volume_number AS "position", label, title, year, musicbrainz_id
FROM heya_server.collection_slots WHERE category = 'series';

CREATE VIEW check_0217.music_collection_albums AS
SELECT collection_id, place, album_id
FROM heya_server.music_collection_albums;

CREATE VIEW check_0217.music_blends AS
SELECT id, asked_by, asked, created_at, agreed_at
FROM heya_server.music_blends;

CREATE VIEW check_0217.service_servers AS
SELECT id, service, url, machine_id, name
FROM heya_server.service_servers;

CREATE VIEW check_0217.service_roots AS
SELECT server_id, remote_root, library_path_id, agreed, by_hand, example_remote, example_local
FROM heya_server.service_roots;

CREATE VIEW check_0217.service_connections AS
SELECT id, account_id, service, server_id, remote_user, remote_name, secret, secret_scheme, connected_at, checked_at,
       error
FROM heya_server.service_connections;

CREATE VIEW check_0217.service_originals AS
SELECT account_id, server_id, remote_id, name, items, titles, artists, albums, taken_at
FROM heya_server.service_originals;

CREATE VIEW check_0217.radio_catalog AS
SELECT id, name, search, listed_url, stream_url, homepage, image_url, country, country_name, place, languages,
       genres, codec, bitrate_kbps, votes, clicks, working, same_as, missed, https_wanted, https_asked_at
FROM heya_server.radio_catalog;

CREATE VIEW check_0217.radio_icons AS
SELECT homepage, image_url, due_at
FROM heya_server.radio_icons;

CREATE VIEW check_0217.radio_names AS
SELECT station_id, name
FROM heya_server.radio_names;

CREATE VIEW check_0217.radio_plays AS
SELECT account_id, station_id, station_uuid, name, stream_url, image_url, played_at
FROM heya_server.radio_plays;

CREATE VIEW check_0217.radio_stations AS
SELECT id, account_id, station_key, name, stream_url, favorite, genre, description, image_url, country
FROM heya_server.radio_stations;

CREATE VIEW check_0217.podcast_feeds AS
SELECT feed_key, feed_url, title, publisher, summary, website, image_url, language, categories, explicit, checked_at,
       whole_at, due_at, failures
FROM heya_server.podcast_feeds;

CREATE VIEW check_0217.podcast_episodes AS
SELECT id, feed_key, episode_key, title, summary, published_at, duration_seconds, audio_url, explicit, found_at,
       chapters_url, chapters_at
FROM heya_server.podcast_episodes;

CREATE VIEW check_0217.podcast_state AS
SELECT account_id, feed_key, feed_url, episode_key, subscribed, position_ms, played, updated_at, last_played_at,
       undo_token, undo_expires_at, undo_total, previous_position_ms, previous_played, previous_updated_at,
       previous_last_played_at, bookmark_offsets_ms, bookmark_notes, followed_at
FROM heya_server.podcast_state;

CREATE VIEW check_0217.task_runs AS
SELECT id, task, library_id, started_at, finished_at, outcome, added_count, changed_count, missing_count,
       failed_count, summary, job_key, queued_at, manual, processed_count, reused_count, detected_count,
       online_count, titles, files, bytes_freed, size_before, size_after
FROM heya_server.task_runs WHERE record_type = 'task';

CREATE VIEW check_0217.backups AS
SELECT finished_at
FROM heya_server.task_runs WHERE record_type = 'backup';

CREATE VIEW check_0217.unused_data AS
SELECT kind, files, bytes, counted_at
FROM heya_server.unused_data;

CREATE VIEW check_0217.audit_log AS
SELECT id, account_id, action, object_type, object_key, created_at, summary
FROM heya_server.audit_log;

CREATE VIEW check_0217.service_status AS
SELECT id, role, started_at, last_heartbeat_at, cpu_percent, resident_bytes, total_bytes, available_bytes,
       video_jobs, version, metadata_configured
FROM heya_server.service_status;

CREATE VIEW check_0217.server_history AS
SELECT step_minutes, at, cpu_percent, memory_used_bytes, memory_total_bytes, network_in_rate, network_out_rate,
       disk_read_rate, disk_write_rate, streams, conversions, requests, answer_steps
FROM heya_server.server_history;

CREATE VIEW check_0217.server_job_hours AS
SELECT hour, queue, done, failed
FROM heya_server.server_job_hours;

CREATE VIEW check_0217.host_samples AS
SELECT voice, language, model, request, said, duration_ms, sound, made_at, "character"
FROM heya_server.host_samples;

CREATE VIEW check_0217.stream_limits AS
SELECT only_one, max_streams, max_video_height, max_video_kbps, max_music_kbps, pause_minutes
FROM heya_server.stream_limits;

CREATE VIEW check_0217.network_ranges AS
SELECT kind, range, created_at
FROM heya_server.network_ranges;

CREATE VIEW check_0217.server_addresses AS
SELECT url, place, created_at
FROM heya_server.server_addresses;

CREATE VIEW check_0217.router_port AS
SELECT only_one, enabled, outside_port, inside_address, inside_port, nonce, problem, tried_at, made_way,
       made_inside_address, made_inside_port, made_asked_port, made_outside_port, made_address, made_until
FROM heya_server.router_port;

CREATE VIEW check_0217.server_certificates AS
SELECT source, chain, sealed_key, changed_at
FROM heya_server.server_certificates;

CREATE VIEW check_0217.server_domain AS
SELECT only_one, name, directory, sealed_account, proof, next_at, busy_until, failures, problem, detail, changed_at
FROM heya_server.server_domain;

CREATE VIEW check_0217.server_cloudflare AS
SELECT only_one, zone_id, zone_name, sealed_token, home_address, proxied, proxy_ranges, take_over, address, next_at,
       busy_until, problem, detail, changed_at
FROM heya_server.server_cloudflare;

CREATE VIEW check_0217.server_dns_records AS
SELECT name, kind, zone_id, record_id, content
FROM heya_server.server_dns_records;

CREATE VIEW check_0217._sqlx_migrations AS
SELECT version, description, installed_on, success, checksum, execution_time
FROM heya_server._sqlx_migrations;

CREATE VIEW check_0217.library_files_details AS
SELECT file_id, key, ordinal, value FROM heya_server.file_details
UNION ALL
SELECT f.file_id, v.key, f.ordinal, v.value
FROM heya_server.file_companions f CROSS JOIN LATERAL (VALUES
    ('companion_path', f.path),
    ('companion_stamp', f.stamp)) v(key, value) WHERE v.value IS NOT NULL
UNION ALL
SELECT f.file_id, v.key, f.ordinal, v.value
FROM heya_server.file_stream_facts f CROSS JOIN LATERAL (VALUES
    ('probe_stream_attached_pic', f.attached_pic),
    ('probe_stream_avg_frame_rate', f.avg_frame_rate),
    ('probe_stream_bits_per_raw_sample', f.bits_per_raw_sample),
    ('probe_stream_bits_per_sample', f.bits_per_sample),
    ('probe_stream_channel_layout', f.channel_layout),
    ('probe_stream_codec_tag_string', f.codec_tag_string),
    ('probe_stream_color_range', f.color_range),
    ('probe_stream_color_space', f.color_space),
    ('probe_stream_display_aspect_ratio', f.display_aspect_ratio),
    ('probe_stream_duration', f.duration),
    ('probe_stream_dv_level', f.dv_level),
    ('probe_stream_dv_profile', f.dv_profile),
    ('probe_stream_field_order', f.field_order),
    ('probe_stream_level', f.level),
    ('probe_stream_pix_fmt', f.pix_fmt),
    ('probe_stream_profile', f.profile),
    ('probe_stream_r_frame_rate', f.r_frame_rate),
    ('probe_stream_sample_aspect_ratio', f.sample_aspect_ratio),
    ('probe_stream_sample_fmt', f.sample_fmt),
    ('probe_stream_sample_rate', f.sample_rate),
    ('probe_stream_tag_title', f.tag_title),
    ('probe_stream_hdr10plus', f.hdr10plus)) v(key, value) WHERE v.value IS NOT NULL;
