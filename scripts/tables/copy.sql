-- Copy one named part per transaction. Keep generated columns out of INSERT lists.
-- The source must stay unchanged until the last verification completes.
-- part file_details
INSERT INTO heya_server.file_details (file_id, key, ordinal, value)
SELECT file_id, key, ordinal, value FROM public.library_files_details
WHERE key NOT IN ('companion_path', 'companion_stamp', 'probe_stream_attached_pic', 'probe_stream_avg_frame_rate', 'probe_stream_bits_per_raw_sample', 'probe_stream_bits_per_sample', 'probe_stream_channel_layout', 'probe_stream_codec_tag_string', 'probe_stream_color_range', 'probe_stream_color_space', 'probe_stream_display_aspect_ratio', 'probe_stream_duration', 'probe_stream_dv_level', 'probe_stream_dv_profile', 'probe_stream_field_order', 'probe_stream_level', 'probe_stream_pix_fmt', 'probe_stream_profile', 'probe_stream_r_frame_rate', 'probe_stream_sample_aspect_ratio', 'probe_stream_sample_fmt', 'probe_stream_sample_rate', 'probe_stream_tag_title', 'probe_stream_hdr10plus');
-- part accounts
INSERT INTO heya_server.accounts (id, username, password_hash, is_admin, disabled, profile_revision, all_libraries,
       max_video_height, max_video_kbps, max_music_kbps, may_convert_video, max_streams, may_download,
       may_edit_metadata, may_see_activity, max_age, show_unrated, may_translate, may_fetch_subtitles,
       may_share_playing, room_invitations, outside_max_streams, outside_max_video_height, outside_max_video_kbps,
       outside_max_music_kbps, may_use_mcp, mcp_off, may_use_ai, ai_off, ai_history, may_request)
SELECT a.id, a.username, a.password_hash, a.is_admin, a.disabled, a.profile_revision, a.all_libraries,
       a.max_video_height, a.max_video_kbps, a.max_music_kbps, a.may_convert_video, a.max_streams, a.may_download,
       a.may_edit_metadata, a.may_see_activity, a.max_age, a.show_unrated, a.may_translate, a.may_fetch_subtitles,
       a.may_share_playing, a.room_invitations, a.outside_max_streams, a.outside_max_video_height,
       a.outside_max_video_kbps, a.outside_max_music_kbps, a.may_use_mcp, a.mcp_off, a.may_use_ai, a.ai_off,
       a.ai_history, a.may_request
FROM public.accounts a;
-- part account_sessions
INSERT INTO heya_server.account_sessions (id, account_id, token_hash, device_name, created_at, last_seen_at,
       expires_at, revoked_at, api_token, app, read_only, used_by)
SELECT a.id, a.account_id, a.token_hash, a.device_name, a.created_at, a.last_seen_at, a.expires_at, a.revoked_at,
       a.api_token, a.app, a.read_only, a.used_by
FROM public.account_sessions a;
-- part app_passwords
INSERT INTO heya_server.app_passwords (session_id, sealed)
SELECT a.session_id, a.sealed
FROM public.app_passwords a;
-- part app_settings
INSERT INTO heya_server.app_settings (account_id, app, page, key, value)
SELECT a.account_id, a.app, a.page, a.key, a.value
FROM public.app_settings a;
-- part device_abilities
INSERT INTO heya_server.device_abilities (account_id, app, device_name, av1, hevc, ten_bit, hdr, dts, truehd,
       max_height, updated_at)
SELECT a.account_id, a.app, a.device_name, a.av1, a.hevc, a.ten_bit, a.hdr, a.dts, a.truehd, a.max_height,
       a.updated_at
FROM public.device_abilities a;
-- part library_access
INSERT INTO heya_server.library_access (account_id, library_id)
SELECT a.account_id, a.library_id
FROM public.library_access a;
-- part config
INSERT INTO heya_server.config (account_id, key, value, updated_at)
SELECT a.account_id, a.key, a.value, a.updated_at
FROM public.config a;
-- part libraries_config
INSERT INTO heya_server.libraries_config (library_id, library_path_id, key, value, updated_at)
SELECT a.library_id, a.library_path_id, a.key, a.value, a.updated_at
FROM public.libraries_config a;
-- part profile_marks
INSERT INTO heya_server.revisions (scope, account_id, section, revision)
SELECT 'profile', a.account_id, a.section, a.revision
FROM public.profile_marks a;
-- part change_marks
INSERT INTO heya_server.revisions (scope, account_id, revision)
SELECT 'changes', a.account_id, a.revision
FROM public.change_marks a;
-- part profile_pending
INSERT INTO heya_server.profile_pending (tx, account_id, section)
SELECT a.tx, a.account_id, a.section
FROM public.profile_pending a;
-- part translation_shares
INSERT INTO heya_server.usage_buckets (unit, account_id, day, characters)
SELECT 'account_characters', a.account_id, a.day, a.characters
FROM public.translation_shares a;
-- part subtitle_downloads
INSERT INTO heya_server.usage_buckets (unit, account_id, day, downloads)
SELECT 'downloads', a.account_id, a.day, a.downloads
FROM public.subtitle_downloads a;
-- part translation_use
INSERT INTO heya_server.usage_buckets (unit, maker, month, characters)
SELECT 'provider_characters', a.maker, a.month, a.characters
FROM public.translation_use a;
-- part ai_months
INSERT INTO heya_server.usage_buckets (unit, month, micros)
SELECT 'ai_micros', a.month, a.micros
FROM public.ai_months a;
-- part ai_use
INSERT INTO heya_server.ai_use (month, task, model, micros, requests, input_tokens, output_tokens)
SELECT a.month, a.task, a.model, a.micros, a.requests, a.input_tokens, a.output_tokens
FROM public.ai_use a;
-- part libraries
INSERT INTO heya_server.libraries (id, name, kind, removed_at)
SELECT a.id, a.name, a.kind, a.removed_at
FROM public.libraries a;
-- part library_paths
INSERT INTO heya_server.library_paths (id, library_id, path, local_path, answered_at)
SELECT a.id, a.library_id, a.path, a.local_path, a.answered_at
FROM public.library_paths a;
-- part library_files
INSERT INTO heya_server.library_files (id, library_path_id, path, size_bytes, modified_at, class, status, probed_at,
       container, duration_ms, content_stamp, inspection_pending, rescan_needed, verification_needed, retry_count,
       last_error, primary_file_id, library_id, markers_checked_at, markers_check_failed, markers_detected_stamp,
       created_at, arrived_at, missing_since)
SELECT a.id, a.library_path_id, a.path, a.size_bytes, a.modified_at, a.class, a.status, a.probed_at, a.container,
       a.duration_ms, a.content_stamp, a.inspection_pending, a.rescan_needed, a.verification_needed, a.retry_count,
       a.last_error, a.primary_file_id, a.library_id, a.markers_checked_at, a.markers_check_failed,
       a.markers_detected_stamp, a.created_at, a.arrived_at, a.missing_since
FROM public.library_files a;
-- part file_companions
INSERT INTO heya_server.file_companions (file_id, ordinal, path, stamp)
SELECT file_id, ordinal,
       max(value) FILTER (WHERE key = 'companion_path'),
       max(value) FILTER (WHERE key = 'companion_stamp')
FROM public.library_files_details
WHERE key IN ('companion_path', 'companion_stamp')
GROUP BY file_id, ordinal;
-- part file_stream_facts
INSERT INTO heya_server.file_stream_facts (file_id, ordinal, attached_pic, avg_frame_rate, bits_per_raw_sample,
       bits_per_sample, channel_layout, codec_tag_string, color_range, color_space, display_aspect_ratio, duration,
       dv_level, dv_profile, field_order, level, pix_fmt, profile, r_frame_rate, sample_aspect_ratio, sample_fmt,
       sample_rate, tag_title, hdr10plus)
SELECT file_id, ordinal,
       max(value) FILTER (WHERE key = 'probe_stream_attached_pic'),
       max(value) FILTER (WHERE key = 'probe_stream_avg_frame_rate'),
       max(value) FILTER (WHERE key = 'probe_stream_bits_per_raw_sample'),
       max(value) FILTER (WHERE key = 'probe_stream_bits_per_sample'),
       max(value) FILTER (WHERE key = 'probe_stream_channel_layout'),
       max(value) FILTER (WHERE key = 'probe_stream_codec_tag_string'),
       max(value) FILTER (WHERE key = 'probe_stream_color_range'),
       max(value) FILTER (WHERE key = 'probe_stream_color_space'),
       max(value) FILTER (WHERE key = 'probe_stream_display_aspect_ratio'),
       max(value) FILTER (WHERE key = 'probe_stream_duration'),
       max(value) FILTER (WHERE key = 'probe_stream_dv_level'),
       max(value) FILTER (WHERE key = 'probe_stream_dv_profile'),
       max(value) FILTER (WHERE key = 'probe_stream_field_order'),
       max(value) FILTER (WHERE key = 'probe_stream_level'),
       max(value) FILTER (WHERE key = 'probe_stream_pix_fmt'),
       max(value) FILTER (WHERE key = 'probe_stream_profile'),
       max(value) FILTER (WHERE key = 'probe_stream_r_frame_rate'),
       max(value) FILTER (WHERE key = 'probe_stream_sample_aspect_ratio'),
       max(value) FILTER (WHERE key = 'probe_stream_sample_fmt'),
       max(value) FILTER (WHERE key = 'probe_stream_sample_rate'),
       max(value) FILTER (WHERE key = 'probe_stream_tag_title'),
       max(value) FILTER (WHERE key = 'probe_stream_hdr10plus')
FROM public.library_files_details
WHERE key IN ('probe_stream_attached_pic', 'probe_stream_avg_frame_rate', 'probe_stream_bits_per_raw_sample', 'probe_stream_bits_per_sample', 'probe_stream_channel_layout', 'probe_stream_codec_tag_string', 'probe_stream_color_range', 'probe_stream_color_space', 'probe_stream_display_aspect_ratio', 'probe_stream_duration', 'probe_stream_dv_level', 'probe_stream_dv_profile', 'probe_stream_field_order', 'probe_stream_level', 'probe_stream_pix_fmt', 'probe_stream_profile', 'probe_stream_r_frame_rate', 'probe_stream_sample_aspect_ratio', 'probe_stream_sample_fmt', 'probe_stream_sample_rate', 'probe_stream_tag_title', 'probe_stream_hdr10plus')
GROUP BY file_id, ordinal;
-- part file_streams
INSERT INTO heya_server.file_streams (id, file_id, kind, source, stream_index, codec, language, title, channels, width,
       height, bitrate_bps, hdr, color_transfer, color_primaries, is_default, is_forced, external_path,
       gapless_delay_samples, gapless_padding_samples, track_gain_db, album_gain_db, downloaded_by, provider,
       hearing_impaired, provider_file)
SELECT a.id, a.file_id, a.kind, a.source, a.stream_index, a.codec, a.language, a.title, a.channels, a.width,
       a.height, a.bitrate_bps, a.hdr, a.color_transfer, a.color_primaries, a.is_default, a.is_forced,
       a.external_path, a.gapless_delay_samples, a.gapless_padding_samples, a.track_gain_db, a.album_gain_db,
       a.downloaded_by, a.provider, a.hearing_impaired, a.provider_file
FROM public.file_streams a;
-- part file_tempo
INSERT INTO heya_server.file_tempo (file_id, bpm)
SELECT a.file_id, a.bpm
FROM public.file_tempo a;
-- part file_segments
INSERT INTO heya_server.segments (owner, id, file_id, kind, title, start_ms, end_ms, ordinal, detection_signature,
       source)
SELECT 'file', a.id, a.file_id, a.kind, a.title, a.start_ms, a.end_ms, a.ordinal, a.detection_signature, a.source
FROM public.file_segments a;
-- part podcast_chapters
INSERT INTO heya_server.segments (owner, episode_id, episode_start_ms, title)
SELECT 'podcast', a.episode_id, a.start_ms, a.title
FROM public.podcast_chapters a;
-- part saved_files
INSERT INTO heya_server.file_operations (operation, id, library_path_id, path, kind, entity_id, source,
       original_sha256, size_bytes, sha256, before_sha256, finished_at, file_id)
SELECT 'save', a.id, a.library_path_id, a.path, a.kind, a.entity_id, a.source, a.original_sha256, a.size_bytes,
       a.sha256, a.before_sha256, a.finished_at, a.file_id
FROM public.saved_files a;
-- part trashed_files
INSERT INTO heya_server.file_operations (operation, id, removal_id, library_path_id, file_id, path, size_bytes,
       modified_us, removed_by, removed_at, moved_at)
SELECT 'trash', a.id, a.removal_id, a.library_path_id, a.file_id, a.path, a.size_bytes, a.modified_us, a.removed_by,
       a.removed_at, a.moved_at
FROM public.trashed_files a;
-- part entity_files
INSERT INTO heya_server.entity_files (entity_id, file_id, part_number, edition_label, library_id)
SELECT a.entity_id, a.file_id, a.part_number, a.edition_label, a.library_id
FROM public.entity_files a;
-- part scan_checkpoints
INSERT INTO heya_server.scan_checkpoints (library_path_id, branch_path, relative_path, branch_fingerprint, size_bytes,
       modified_at, content_stamp, skip_reason, settled_job, settled_at)
SELECT a.library_path_id, a.branch_path, a.relative_path, a.branch_fingerprint, a.size_bytes, a.modified_at,
       a.content_stamp, a.skip_reason, a.settled_job, a.settled_at
FROM public.scan_checkpoints a;
-- part scan_missing
INSERT INTO heya_server.scan_missing (file_id, library_path_id, job_id, reason, found_at)
SELECT a.file_id, a.library_path_id, a.job_id, a.reason, a.found_at
FROM public.scan_missing a;
-- part preview_names
INSERT INTO heya_server.preview_names (file_id, stamp, format, name)
SELECT a.file_id, a.stamp, a.format, a.name
FROM public.preview_names a;
-- part trickplay_sets
INSERT INTO heya_server.trickplay_sets (file_id, folder, columns, rows, interval_ms, pictures, video_stamp,
       sheets_stamp)
SELECT a.file_id, a.folder, a.columns, a.rows, a.interval_ms, a.pictures, a.video_stamp, a.sheets_stamp
FROM public.trickplay_sets a;
-- part entities
INSERT INTO heya_server.entities (id, library_id, entity_key, kind, parent_id, title, sort_title, display_title,
       search_terms, year, release_date, duration_ms, rating, critic_rating, audience_rating, added_at, changed_at,
       available, uhd, hdr, lossless, several_files, min_age, dolby_vision, hdr10_plus, atmos)
SELECT a.id, a.library_id, a.entity_key, a.kind, a.parent_id, a.title, a.sort_title, a.display_title, a.search_terms,
       a.year, a.release_date, a.duration_ms, a.rating, a.critic_rating, a.audience_rating, a.added_at, a.changed_at,
       a.available, a.uhd, a.hdr, a.lossless, a.several_files, a.min_age, a.dolby_vision, a.hdr10_plus, a.atmos
FROM public.entities a;
-- part tv_series
INSERT INTO heya_server.entity_specs (kind, id, anime, status, episode_order, order_choice)
SELECT 'series', a.id, a.anime, a.status, a.episode_order, a.order_choice
FROM public.tv_series a;
-- part tv_seasons
INSERT INTO heya_server.entity_specs (kind, id, season_number)
SELECT 'season', a.id, a.season_number
FROM public.tv_seasons a;
-- part tv_episodes
INSERT INTO heya_server.entity_specs (kind, id, episode_number, absolute_number, tvdb_season, tvdb_number)
SELECT 'episode', a.id, a.episode_number, a.absolute_number, a.tvdb_season, a.tvdb_number
FROM public.tv_episodes a;
-- part music_artists
INSERT INTO heya_server.entity_specs (kind, id, artist_type)
SELECT 'artist', a.id, a.artist_type
FROM public.music_artists a;
-- part music_albums
INSERT INTO heya_server.entity_specs (kind, id, release_type, primary_artist_id, loudness_lufs, true_peak_dbtp,
       loudness_key)
SELECT 'album', a.id, a.release_type, a.primary_artist_id, a.loudness_lufs, a.true_peak_dbtp, a.loudness_key
FROM public.music_albums a;
-- part music_tracks
INSERT INTO heya_server.entity_specs (kind, id, disc_number, track_number)
SELECT 'track', a.id, a.disc_number, a.track_number
FROM public.music_tracks a;
-- part entities_details
INSERT INTO heya_server.entity_fields (field_type, entity_id, key, ordinal, value)
SELECT 'detail', a.entity_id, a.key, a.ordinal, a.value
FROM public.entities_details a;
-- part entity_names
INSERT INTO heya_server.entity_fields (field_type, entity_id, "position", name, language, source)
SELECT 'name', a.entity_id, a."position", a.name, a.language, a.source
FROM public.entity_names a;
-- part entity_overrides
INSERT INTO heya_server.entity_fields (field_type, entity_id, key, value, original)
SELECT 'edit', a.entity_id, a.key, a.value, a.original
FROM public.entity_overrides a;
-- part title_streams
INSERT INTO heya_server.entity_facets (facet, entity_id, field, value)
SELECT 'stream', a.title_id, a.field, a.value
FROM public.title_streams a;
-- part item_audio_codecs
INSERT INTO heya_server.entity_facets (facet, entity_id, codec)
SELECT 'codec', a.entity_id, a.codec
FROM public.item_audio_codecs a;
-- part album_labels
INSERT INTO heya_server.entity_facets (facet, entity_id, label, name, main)
SELECT 'label', a.album_id, a.label, a.name, a.main
FROM public.album_labels a;
-- part entity_copies
INSERT INTO heya_server.entity_copies (entity_id, group_id, library_id, kind, available, lossless, documented)
SELECT a.entity_id, a.group_id, a.library_id, a.kind, a.available, a.lossless, a.documented
FROM public.entity_copies a;
-- part entity_metadata
INSERT INTO heya_server.entity_metadata (entity_id, provider_entity_key, match_state, language, refreshed_at, attempts,
       next_retry_at, last_error, review_choice_key, dismissed_fingerprint, season_order, document_key,
       lookup_request_key, refresh_request_key, lookup_retry_key, evidence_fingerprint, acoustid_entity,
       acoustid_receipt, acoustid_score, acoustid_delta_ms, acoustid_agreed, acoustid_alternatives, kind,
       review_group, review_group_key, names_for)
SELECT a.entity_id, a.provider_entity_key, a.match_state, a.language, a.refreshed_at, a.attempts, a.next_retry_at,
       a.last_error, a.review_choice_key, a.dismissed_fingerprint, a.season_order, a.document_key,
       a.lookup_request_key, a.refresh_request_key, a.lookup_retry_key, a.evidence_fingerprint, a.acoustid_entity,
       a.acoustid_receipt, a.acoustid_score, a.acoustid_delta_ms, a.acoustid_agreed, a.acoustid_alternatives, a.kind,
       a.review_group, a.review_group_key, a.names_for
FROM public.entity_metadata a;
-- part metadata_undo
INSERT INTO heya_server.metadata_undo (batch_id, root_id, entity_id, account_id, rule, accepted_at, undone_at,
       choice_key, had_row, match_state, provider_entity_key, language, refreshed_at, attempts, next_retry_at,
       last_error, review_choice_key, dismissed_fingerprint, document_key, lookup_request_key, refresh_request_key,
       evidence_fingerprint, review_group, review_group_key, no_year, year)
SELECT a.batch_id, a.root_id, a.entity_id, a.account_id, a.rule, a.accepted_at, a.undone_at, a.choice_key, a.had_row,
       a.match_state, a.provider_entity_key, a.language, a.refreshed_at, a.attempts, a.next_retry_at, a.last_error,
       a.review_choice_key, a.dismissed_fingerprint, a.document_key, a.lookup_request_key, a.refresh_request_key,
       a.evidence_fingerprint, a.review_group, a.review_group_key, a.no_year, a.year
FROM public.metadata_undo a;
-- part review_fixes
INSERT INTO heya_server.review_fixes (id, library_id, kind, account_id, state, paused, created_at, finished_at, asking,
       ai_trouble)
SELECT a.id, a.library_id, a.kind, a.account_id, a.state, a.paused, a.created_at, a.finished_at, a.asking,
       a.ai_trouble
FROM public.review_fixes a;
-- part review_fix_items
INSERT INTO heya_server.review_fix_items (fix_id, entity_id, lookup_request_key, rule, reason, record_id, record_title,
       record_artist, record_year, result, asked, why, chosen)
SELECT a.fix_id, a.entity_id, a.lookup_request_key, a.rule, a.reason, a.record_id, a.record_title, a.record_artist,
       a.record_year, a.result, a.asked, a.why, a.chosen
FROM public.review_fix_items a;
-- part rating_ages
INSERT INTO heya_server.rating_ages (country, kind, rating, age)
SELECT a.country, a.kind, a.rating, a.age
FROM public.rating_ages a;
-- part age_due
INSERT INTO heya_server.age_due (entity_id)
SELECT a.entity_id
FROM public.age_due a;
-- part explicit_songs
INSERT INTO heya_server.explicit_songs (entity_id, source)
SELECT a.entity_id, a.source
FROM public.explicit_songs a;
-- part genres
INSERT INTO heya_server.genres (key, name)
SELECT a.key, a.name
FROM public.genres a;
-- part library_counts
INSERT INTO heya_server.library_deltas (measure, id, library_id, kind, items, roots)
SELECT 'titles', a.id, a.library_id, a.kind, a.items, a.roots
FROM public.library_counts a;
-- part library_sizes
INSERT INTO heya_server.library_deltas (measure, id, library_id, files, bytes)
SELECT 'files', a.id, a.library_id, a.files, a.bytes
FROM public.library_sizes a;
-- part genre_counts
INSERT INTO heya_server.library_deltas (measure, id, library_id, kind, genre, items)
SELECT 'genre', a.id, a.library_id, a.kind, a.genre, a.items
FROM public.genre_counts a;
-- part letter_counts
INSERT INTO heya_server.library_deltas (measure, id, library_id, kind, first, items)
SELECT 'letter', a.id, a.library_id, a.kind, a.first, a.items
FROM public.letter_counts a;
-- part season_counts
INSERT INTO heya_server.season_counts (season_id, episodes, newest_at)
SELECT a.season_id, a.episodes, a.newest_at
FROM public.season_counts a;
-- part video_embeddings
INSERT INTO heya_server.video_embeddings (entity_id, model, fingerprint, terms, embedding)
SELECT a.entity_id, a.model, a.fingerprint, a.terms, a.embedding
FROM public.video_embeddings a;
-- part artwork_colors
INSERT INTO heya_server.artwork_colors (version, colors)
SELECT a.version, a.colors
FROM public.artwork_colors a;
-- part people
INSERT INTO heya_server.people (id, name, photo, external_keys, details)
SELECT a.id, a.name, a.photo, a.external_keys, a.details
FROM public.people a;
-- part credits
INSERT INTO heya_server.item_credits (credit_type, entity_id, person_id, role, "character", job, department, ordinal)
SELECT 'person', a.entity_id, a.person_id, a.role, a."character", a.job, a.department, a.ordinal
FROM public.credits a;
-- part music_credits
INSERT INTO heya_server.item_credits (credit_type, entity_id, artist_id, role, record, "position")
SELECT 'artist', a.entity_id, a.artist_id, a.role, a.record, a."position"
FROM public.music_credits a;
-- part artist_credit_reads
INSERT INTO heya_server.artist_credit_reads (record, entity_id)
SELECT a.record, a.entity_id
FROM public.artist_credit_reads a;
-- part artist_credits
INSERT INTO heya_server.artist_credits (record, "position", artist_record, name, mbid, featured)
SELECT a.record, a."position", a.artist_record, a.name, a.mbid, a.featured
FROM public.artist_credits a;
-- part music_person_credits
INSERT INTO heya_server.credit_entries (entry_type, entity_id, n, album_id, library_id, role, name, folded, mbid,
       artist_id)
SELECT 'person', a.entity_id, a.n, a.album_id, a.library_id, a.role, a.name, a.folded, a.mbid, a.artist_id
FROM public.music_person_credits a;
-- part music_work_credits
INSERT INTO heya_server.credit_entries (entry_type, entity_id, n, album_id, library_id, mbid, title, folded, movement,
       number)
SELECT 'work', a.entity_id, a.n, a.album_id, a.library_id, a.mbid, a.title, a.folded, a.movement, a.number
FROM public.music_work_credits a;
-- part music_role_people
INSERT INTO heya_server.credit_totals (entry_type, library_id, fingerprint, role, key, name, spellings, mbid,
       artist_id, tracks, albums)
SELECT 'person', a.library_id, a.fingerprint, a.role, a.key, a.name, a.spellings, a.mbid, a.artist_id, a.tracks,
       a.albums
FROM public.music_role_people a;
-- part music_work_titles
INSERT INTO heya_server.credit_totals (entry_type, library_id, fingerprint, key, title, spellings, mbid, composer_keys,
       composers, recordings, movements)
SELECT 'work', a.library_id, a.fingerprint, a.key, a.title, a.spellings, a.mbid, a.composer_keys, a.composers,
       a.recordings, a.movements
FROM public.music_work_titles a;
-- part credit_guests
INSERT INTO heya_server.credit_guests (library_id, credit, name, seen, checked_at)
SELECT a.library_id, a.credit, a.name, a.seen, a.checked_at
FROM public.credit_guests a;
-- part music_contributors
INSERT INTO heya_server.music_contributors (id, entity_id, source, ordinal, role, label, name, join_phrase, instrument,
       artist_id, musicbrainz_key)
SELECT a.id, a.entity_id, a.source, a.ordinal, a.role, a.label, a.name, a.join_phrase, a.instrument, a.artist_id,
       a.musicbrainz_key
FROM public.music_contributors a;
-- part music_works
INSERT INTO heya_server.music_works (id, entity_id, source, ordinal, musicbrainz_key, title, movement, movement_number,
       movement_total)
SELECT a.id, a.entity_id, a.source, a.ordinal, a.musicbrainz_key, a.title, a.movement, a.movement_number,
       a.movement_total
FROM public.music_works a;
-- part music_name_people
INSERT INTO heya_server.music_name_people (library_id, scope_id, folded, mbid)
SELECT a.library_id, a.scope_id, a.folded, a.mbid
FROM public.music_name_people a;
-- part music_artist_names
INSERT INTO heya_server.music_artist_names (name, mbid, title, checked_at, tried_at)
SELECT a.name, a.mbid, a.title, a.checked_at, a.tried_at
FROM public.music_artist_names a;
-- part music_cover_choices
INSERT INTO heya_server.music_cover_choices (entity_id, library_path_id, path, url, instead_of, decided_at)
SELECT a.entity_id, a.library_path_id, a.path, a.url, a.instead_of, a.decided_at
FROM public.music_cover_choices a;
-- part music_picture_marks
INSERT INTO heya_server.music_picture_marks (source, width, height, mark, trimmed, colour, sharpness)
SELECT a.source, a.width, a.height, a.mark, a.trimmed, a.colour, a.sharpness
FROM public.music_picture_marks a;
-- part music_places
INSERT INTO heya_server.music_places (entity_id, role, place, name, area, city)
SELECT a.entity_id, a.role, a.place, a.name, a.area, a.city
FROM public.music_places a;
-- part music_labels
INSERT INTO heya_server.music_labels (album_id, label, ordinal, name, catalog_number)
SELECT a.album_id, a.label, a.ordinal, a.name, a.catalog_number
FROM public.music_labels a;
-- part music_covers
INSERT INTO heya_server.music_covers (track_id, work)
SELECT a.track_id, a.work
FROM public.music_covers a;
-- part album_editions
INSERT INTO heya_server.album_editions (album_id, record_id, record_title, deezer, apple, barcode, songs, fitting,
       record_songs, tied, state, files_version, checked_at, searched_at, editions_hash)
SELECT a.album_id, a.record_id, a.record_title, a.deezer, a.apple, a.barcode, a.songs, a.fitting, a.record_songs,
       a.tied, a.state, a.files_version, a.checked_at, a.searched_at, a.editions_hash
FROM public.album_editions a;
-- part artist_releases
INSERT INTO heya_server.artist_releases (artist_id, release_id, kind, title, released_on, cover)
SELECT a.artist_id, a.release_id, a.kind, a.title, a.released_on, a.cover
FROM public.artist_releases a;
-- part song_joins
INSERT INTO heya_server.song_joins (gone_id, gone_key, library_id, into_id, album_id, kept, joined_at, undone_at)
SELECT a.gone_id, a.gone_key, a.library_id, a.into_id, a.album_id, a.kept, a.joined_at, a.undone_at
FROM public.song_joins a;
-- part song_lyrics
INSERT INTO heya_server.song_lyrics (entity_id, source, remote_id, place, timing, format, body, etag, matched_title,
       matched_duration_ms, credit_name, credit_url, song_url, asked_for, asked_at, due_at)
SELECT a.entity_id, a.source, a.remote_id, a.place, a.timing, a.format, a.body, a.etag, a.matched_title,
       a.matched_duration_ms, a.credit_name, a.credit_url, a.song_url, a.asked_for, a.asked_at, a.due_at
FROM public.song_lyrics a;
-- part lyrics_translations
INSERT INTO heya_server.lyrics_translations (text_digest, language, maker, lines, source_language, made_at)
SELECT a.text_digest, a.language, a.maker, a.lines, a.source_language, a.made_at
FROM public.lyrics_translations a;
-- part on_screen_files
INSERT INTO heya_server.on_screen_files (file_id, stamp, state, at)
SELECT a.file_id, a.stamp, a.state, a.at
FROM public.on_screen_files a;
-- part on_screen_groups
INSERT INTO heya_server.on_screen_groups (file_id, face_group, person_id, face)
SELECT a.file_id, a.face_group, a.person_id, a.face
FROM public.on_screen_groups a;
-- part known_faces
INSERT INTO heya_server.face_examples (example_type, id, series_id, person_id, model, face)
SELECT 'automatic', a.id, a.series_id, a.person_id, a.model, a.face
FROM public.known_faces a;
-- part named_faces
INSERT INTO heya_server.face_examples (example_type, id, entity_id, person_id, model, face, named_at)
SELECT 'manual', a.id, a.entity_id, a.person_id, a.model, a.face, a.named_at
FROM public.named_faces a;
-- part on_screen_times
INSERT INTO heya_server.face_intervals (interval_type, file_id, person_id, from_ms, to_ms, x, face_group)
SELECT 'display', a.file_id, a.person_id, a.from_ms, a.to_ms, a.x, a.face_group
FROM public.on_screen_times a;
-- part on_screen_faces
INSERT INTO heya_server.face_intervals (interval_type, file_id, observed_group, from_ms, to_ms, x)
SELECT 'observation', a.file_id, a.face_group, a.from_ms, a.to_ms, a.x
FROM public.on_screen_faces a;
-- part album_labels_due
INSERT INTO heya_server.work (queue, id, album_id)
SELECT 'labels', a.id, a.album_id
FROM public.album_labels_due a;
-- part album_plays_due
INSERT INTO heya_server.work (queue, id, account_id, album_id)
SELECT 'plays', a.id, a.account_id, a.album_id
FROM public.album_plays_due a;
-- part barcode_due
INSERT INTO heya_server.work (queue, entity_id)
SELECT 'barcode', a.entity_id
FROM public.barcode_due a;
-- part entity_copies_due
INSERT INTO heya_server.work (queue, changed_id)
SELECT 'copies', a.entity_id
FROM public.entity_copies_due a;
-- part music_collections_due
INSERT INTO heya_server.work (queue, id, artist_id)
SELECT 'collections', a.id, a.artist_id
FROM public.music_collections_due a;
-- part music_credits_due
INSERT INTO heya_server.work (queue, entity_id)
SELECT 'credits', a.entity_id
FROM public.music_credits_due a;
-- part music_names_due
INSERT INTO heya_server.work (queue, id, folded)
SELECT 'names', a.id, a.folded
FROM public.music_names_due a;
-- part preview_names_due
INSERT INTO heya_server.work (queue, file_id, changes)
SELECT 'previews', a.file_id, a.changes
FROM public.preview_names_due a;
-- part title_streams_due
INSERT INTO heya_server.work (queue, id, changed_id)
SELECT 'streams', a.id, a.entity_id
FROM public.title_streams_due a;
-- part music_credit_names
INSERT INTO heya_server.work (queue, id, work, folded, mbid)
SELECT 'credit_names', a.id, a.work, a.folded, a.mbid
FROM public.music_credit_names a;
-- part entities_unlisted
INSERT INTO heya_server.work (queue, entity_id)
SELECT 'unlisted', a.entity_id
FROM public.entities_unlisted a;
-- part library_files_untitled
INSERT INTO heya_server.work (queue, file_id)
SELECT 'untitled', a.file_id
FROM public.library_files_untitled a;
-- part file_steps
INSERT INTO heya_server.file_steps (file_id, step, version, stamp, state, tries, retry_at, reason, request_key, done_at)
SELECT a.file_id, a.step, a.version, a.stamp, a.state, a.tries, a.retry_at, a.reason, a.request_key, a.done_at
FROM public.file_steps a;
-- part background_checks
INSERT INTO heya_server.steps (family, step, entity_id, input_state, due_at, waited)
SELECT 'check', a.job, a.entity_id, a.state, a.due_at, a.waited
FROM public.background_checks a;
-- part saved_titles
INSERT INTO heya_server.steps (family, entity_id, done_at)
SELECT 'sidecar', a.entity_id, a.looked_at
FROM public.saved_titles a;
-- part artist_releases_read
INSERT INTO heya_server.steps (family, entity_id, document_key)
SELECT 'releases', a.artist_id, a.document_key
FROM public.artist_releases_read a;
-- part video_made
INSERT INTO heya_server.steps (family, file_id, step, stamp, outcome, done_at)
SELECT 'video', a.file_id, a.kind, a.stamp, a.outcome, a.at
FROM public.video_made a;
-- part unmeasured_songs
INSERT INTO heya_server.steps (family, file_id, stamp, result, parts, decoded_ms, reason, done_at)
SELECT 'diagnosis', a.file_id, a.stamp, a.result, a.parts, a.decoded_ms, a.reason, a.noted_at
FROM public.unmeasured_songs a;
-- part background_rounds
INSERT INTO heya_server.passes (pass_type, job, marked_at, sweep_started_at, sweep_after, changes)
SELECT 'round', a.job, a.marked_at, a.sweep_started_at, a.sweep_after, a.changes
FROM public.background_rounds a;
-- part metadata_sync
INSERT INTO heya_server.passes (pass_type, feed_key, cursor, last_sync_at, stream_key)
SELECT 'feed', a.feed_key, a.cursor, a.last_sync_at, a.stream_key
FROM public.metadata_sync a;
-- part radio_directory
INSERT INTO heya_server.passes (pass_type, single, due_at, read_at, "position")
SELECT 'radio', a.single, a.due_at, a.read_at, a."position"
FROM public.radio_directory a;
-- part file_steps_fill
INSERT INTO heya_server.passes (pass_type, only_one, filled_to, done_at)
SELECT 'fill', a.only_one, a.filled_to, a.done_at
FROM public.file_steps_fill a;
-- part file_step_versions
INSERT INTO heya_server.file_step_versions (step, version, since)
SELECT a.step, a.version, a.since
FROM public.file_step_versions a;
-- part sonic_analysis
INSERT INTO heya_server.sonic_analysis (file_id, model_version, fingerprint, tempo_bpm, musical_key, loudness_lufs,
       waveform_summary, embedding, tags, tag_scores, styles, style_scores, analyzed_at, analyzed_ms,
       active_start_ms, active_end_ms, mono_lufs, mono_true_peak, true_peak_dbtp, elapsed_ms, provider_name,
       timing_providers, timing_verified, timing_us, timing_cosine, timing_errors, projection_bands, clap_embedding,
       acoustid_stamp, acoustid_outcome, acoustid_key, acoustid_attempts, acoustid_retry_at, acoustid_checked_at,
       acoustid_error, loudness_blocks, clap_version)
SELECT a.file_id, a.model_version, a.fingerprint, a.tempo_bpm, a.musical_key, a.loudness_lufs, a.waveform_summary,
       a.embedding, a.tags, a.tag_scores, a.styles, a.style_scores, a.analyzed_at, a.analyzed_ms, a.active_start_ms,
       a.active_end_ms, a.mono_lufs, a.mono_true_peak, a.true_peak_dbtp, a.elapsed_ms, a.provider_name,
       a.timing_providers, a.timing_verified, a.timing_us, a.timing_cosine, a.timing_errors, a.projection_bands,
       a.clap_embedding, a.acoustid_stamp, a.acoustid_outcome, a.acoustid_key, a.acoustid_attempts,
       a.acoustid_retry_at, a.acoustid_checked_at, a.acoustid_error, a.loudness_blocks, a.clap_version
FROM public.sonic_analysis a;
-- part song_edges
INSERT INTO heya_server.file_mix (file_id, length_ms, sound_start_ms, sound_end_ms, fade_in_end_ms, fade_out_start_ms,
       opening, ending, ending_start_ms, has_beats, tempo_bpm, start_beat_ms, start_bar_ms, start_from_ms, start_low,
       start_all, end_beat_ms, end_bar_ms, end_to_ms, end_low, end_all)
SELECT coalesce(a.file_id, b.file_id), a.length_ms, a.sound_start_ms, a.sound_end_ms, a.fade_in_end_ms,
       a.fade_out_start_ms, a.opening, a.ending, a.ending_start_ms, b.file_id IS NOT NULL, b.tempo_bpm,
       b.start_beat_ms, b.start_bar_ms, b.start_from_ms, b.start_low, b.start_all, b.end_beat_ms, b.end_bar_ms,
       b.end_to_ms, b.end_low, b.end_all
FROM public.song_edges a
FULL JOIN public.song_beats b ON a.file_id = b.file_id;
-- part acoustid_answers
INSERT INTO heya_server.acoustid_answers (file_id, stamp, receipt, candidates, asked_at)
SELECT a.file_id, a.stamp, a.receipt, a.candidates, a.asked_at
FROM public.acoustid_answers a;
-- part acoustid_connection
INSERT INTO heya_server.acoustid_connection (id, state, sealed_key, link, code, expires_at, connected_at, checked_at)
SELECT a.id, a.state, a.sealed_key, a.link, a.code, a.expires_at, a.connected_at, a.checked_at
FROM public.acoustid_connection a;
-- part entity_progress
INSERT INTO heya_server.account_items (account_id, entity_id, "position", position_unit, finished, play_count,
       last_played_at, preferred_file_id, continue_hidden, reading_file_id, reading_spine_item, reading_page,
       reading_progression, audiobook_chapter_id, undo_expires_at, previous_position, previous_position_unit,
       previous_finished, previous_play_count, previous_last_played_at, previous_preferred_file_id,
       previous_continue_hidden, previous_reading_file_id, previous_reading_spine_item, previous_reading_page,
       previous_reading_progression, previous_audiobook_chapter_id, updated_at, last_observed_at, shelf_changed_at,
       position_unknown, previous_position_unknown, undo_token, undo_root_id, undo_total, of_song, season_id, chosen,
       hidden, shift_ms)
SELECT coalesce(a.account_id, b.account_id), coalesce(a.entity_id, b.entity_id), a."position", a.position_unit,
       a.finished, a.play_count, a.last_played_at, a.preferred_file_id, a.continue_hidden, a.reading_file_id,
       a.reading_spine_item, a.reading_page, a.reading_progression, a.audiobook_chapter_id, a.undo_expires_at,
       a.previous_position, a.previous_position_unit, a.previous_finished, a.previous_play_count,
       a.previous_last_played_at, a.previous_preferred_file_id, a.previous_continue_hidden,
       a.previous_reading_file_id, a.previous_reading_spine_item, a.previous_reading_page,
       a.previous_reading_progression, a.previous_audiobook_chapter_id, a.updated_at, a.last_observed_at,
       a.shelf_changed_at, a.position_unknown, a.previous_position_unknown, a.undo_token, a.undo_root_id,
       a.undo_total, a.of_song, a.season_id, b.chosen, b.hidden, b.shift_ms
FROM public.entity_progress a
FULL JOIN public.song_lyrics_choices b ON a.account_id = b.account_id AND a.entity_id = b.entity_id;
-- part account_album_plays
INSERT INTO heya_server.account_album_plays (account_id, album_id, plays, taste, last_played_at)
SELECT a.account_id, a.album_id, a.plays, a.taste, a.last_played_at
FROM public.account_album_plays a;
-- part play_events
INSERT INTO heya_server.play_events (id, account_id, entity_id, playback_id, started_at, last_at, last_position_ms,
       played_ms, completed, device_name, scrobbled_at, lastfm_sent_at, source, kind)
SELECT a.id, a.account_id, a.entity_id, a.playback_id, a.started_at, a.last_at, a.last_position_ms, a.played_ms,
       a.completed, a.device_name, a.scrobbled_at, a.lastfm_sent_at, a.source, a.kind
FROM public.play_events a;
-- part outside_listens
INSERT INTO heya_server.outside_listens (id, account_id, source, artist, album, title, artist_key, title_key,
       started_at, played_ms, recording)
SELECT a.id, a.account_id, a.source, a.artist, a.album, a.title, a.artist_key, a.title_key, a.started_at,
       a.played_ms, a.recording
FROM public.outside_listens a;
-- part outside_seen
INSERT INTO heya_server.outside_seen (account_id, song, open)
SELECT a.account_id, a.song, a.open
FROM public.outside_seen a;
-- part account_imports
INSERT INTO heya_server.account_imports (account_id, source, id, state, error, wanted, place, counts, starts,
       started_at, updated_at)
SELECT a.account_id, a.source, a.id, a.state, a.error, a.wanted, a.place, a.counts, a.starts, a.started_at,
       a.updated_at
FROM public.account_imports a;
-- part play_imports
INSERT INTO heya_server.play_imports (account_id, at, undone_at)
SELECT a.account_id, a.at, a.undone_at
FROM public.play_imports a;
-- part play_import_items
INSERT INTO heya_server.play_import_items (account_id, entity_id, had_row, before_position, before_unit,
       before_finished, before_count, before_last, before_updated, after_position, after_unit, after_finished,
       after_count, after_last)
SELECT a.account_id, a.entity_id, a.had_row, a.before_position, a.before_unit, a.before_finished, a.before_count,
       a.before_last, a.before_updated, a.after_position, a.after_unit, a.after_finished, a.after_count,
       a.after_last
FROM public.play_import_items a;
-- part play_import_kinds
INSERT INTO heya_server.play_import_kinds (account_id, kind, found, unsure, missing, left_out, watched, resume,
       plays_dated, plays_only_counted, already_here, newer_here)
SELECT a.account_id, a.kind, a.found, a.unsure, a.missing, a.left_out, a.watched, a.resume, a.plays_dated,
       a.plays_only_counted, a.already_here, a.newer_here
FROM public.play_import_kinds a;
-- part playback_sessions
INSERT INTO heya_server.playbacks (id, account_id, account_session_id, file_id, ticket_hash, file_stamp, created_at,
       expires_at, last_read_at, mode, container, video_codec, audio_codec, subtitle_codec, quality, video_stream_id,
       audio_stream_id, subtitle_stream_id, next_entity_id, entity_id, counted_at, last_observed_at, listened_ms,
       part_start_ms, part_duration_ms, heard_at, paused, outside, paused_at, state, boundaries, song_copy)
SELECT a.id, a.account_id, a.account_session_id, a.file_id, a.ticket_hash, a.file_stamp, a.created_at, a.expires_at,
       a.last_read_at, a.mode, a.container, a.video_codec, a.audio_codec, a.subtitle_codec, a.quality,
       a.video_stream_id, a.audio_stream_id, a.subtitle_stream_id, a.next_entity_id, a.entity_id, a.counted_at,
       a.last_observed_at, a.listened_ms, a.part_start_ms, a.part_duration_ms, a.heard_at, a.paused, a.outside,
       a.paused_at, b.state, b.boundaries, b.song_copy
FROM public.playback_sessions a
LEFT JOIN public.playback_plans b ON a.id = b.playback_id;
-- part cast_devices
INSERT INTO heya_server.cast_devices (id, device_key, name, model, address, port, shows_video, by_hand, everyone,
       seen_at)
SELECT a.id, a.device_key, a.name, a.model, a.address, a.port, a.shows_video, a.by_hand, a.everyone, a.seen_at
FROM public.cast_devices a;
-- part cast_device_seen
INSERT INTO heya_server.cast_device_seen (account_id, device_id, seen_at)
SELECT a.account_id, a.device_id, a.seen_at
FROM public.cast_device_seen a;
-- part cast_device_accounts
INSERT INTO heya_server.cast_device_accounts (device_id, account_id)
SELECT a.device_id, a.account_id
FROM public.cast_device_accounts a;
-- part cast_playbacks
INSERT INTO heya_server.cast_playbacks (session_id, device_key, model, address, port, shows_video, server_url,
       app_session, entity_id, file_id, playback_id, is_video, start_ms, duration_ms, play_id, started_at, repeats,
       audio_track, subtitle_track, stream_ms, dj_mixing)
SELECT a.session_id, a.device_key, a.model, a.address, a.port, a.shows_video, a.server_url, a.app_session,
       a.entity_id, a.file_id, a.playback_id, a.is_video, a.start_ms, a.duration_ms, a.play_id, a.started_at,
       a.repeats, a.audio_track, a.subtitle_track, a.stream_ms, a.dj_mixing
FROM public.cast_playbacks a;
-- part rooms
INSERT INTO heya_server.rooms (id, host_id, name, link_hash, entry_id, entry_position, playing, place_ms, place_at,
       waits_until, revision, created_at, empty_since)
SELECT a.id, a.host_id, a.name, a.link_hash, a.entry_id, a.entry_position, a.playing, a.place_ms, a.place_at,
       a.waits_until, a.revision, a.created_at, a.empty_since
FROM public.rooms a;
-- part room_items
INSERT INTO heya_server.room_items (id, room_id, "position", entity_id, edition_label, duration_ms, added_by, added_at)
SELECT a.id, a.room_id, a."position", a.entity_id, a.edition_label, a.duration_ms, a.added_by, a.added_at
FROM public.room_items a;
-- part room_members
INSERT INTO heya_server.room_members (room_id, account_id, state, invited_by, joined_at, last_seen_at)
SELECT a.room_id, a.account_id, a.state, a.invited_by, a.joined_at, a.last_seen_at
FROM public.room_members a;
-- part room_messages
INSERT INTO heya_server.room_messages (id, room_id, account_id, kind, text, entry_id, place_ms,
       sent_at) OVERRIDING SYSTEM VALUE
SELECT a.id, a.room_id, a.account_id, a.kind, a.text, a.entry_id, a.place_ms, a.sent_at
FROM public.room_messages a;
-- part room_outputs
INSERT INTO heya_server.room_outputs (room_id, account_id, device_id, kind, delay_ms)
SELECT a.room_id, a.account_id, a.device_id, a.kind, a.delay_ms
FROM public.room_outputs a;
-- part lists
INSERT INTO heya_server.lists (origin, id, account_id, type, name, current_item_id, shuffle, repeat_mode,
       collection_key, seed_key, queue_purpose, queue_shuffle_seed, queue_music_seed_id, queue_music_remaining,
       queue_music_approximate, queue_page_view, queue_page_library_id, queue_page_entity_id, queue_page_list_id,
       queue_page_sort, queue_page_order, queue_page_limit, queue_page_offset, updated_at, queue_dj, rules,
       pin_position, cover, description, tags, unlearned, mix, round, round_rules, until)
SELECT 'saved', a.id, a.account_id, a.type, a.name, a.current_item_id, a.shuffle, a.repeat_mode, a.collection_key,
       a.seed_key, a.queue_purpose, a.queue_shuffle_seed, a.queue_music_seed_id, a.queue_music_remaining,
       a.queue_music_approximate, a.queue_page_view, a.queue_page_library_id, a.queue_page_entity_id,
       a.queue_page_list_id, a.queue_page_sort, a.queue_page_order, a.queue_page_limit, a.queue_page_offset,
       a.updated_at, a.queue_dj, a.rules, a.pin_position, a.cover, a.description, a.tags, a.unlearned, a.mix,
       b.round, b.rules, b.until
FROM public.lists a
LEFT JOIN public.smart_rounds b ON a.id = b.list_id;
-- part music_mix_lists
INSERT INTO heya_server.lists (origin, account_id, mix_key, kind, title, mix_description, made_at, expires_at,
       renew_at, revision, turn, libraries, place, about, personal)
SELECT 'mix', a.account_id, a.mix, a.kind, a.title, a.description, a.made_at, a.expires_at, a.renew_at, a.revision,
       a.turn, a.libraries, a.place, a.about, a.personal
FROM public.music_mix_lists a;
-- part list_items
INSERT INTO heya_server.list_items (origin, id, list_id, entity_id, "position", original_position, offset_ms, note,
       queue_removed, queue_shuffle_added, bookmark_chapter_id, bookmark_page, queue_dj_added, bookmark_file_id)
SELECT 'saved', a.id, a.list_id, a.entity_id, a."position", a.original_position, a.offset_ms, a.note,
       a.queue_removed, a.queue_shuffle_added, a.bookmark_chapter_id, a.bookmark_page, a.queue_dj_added,
       a.bookmark_file_id
FROM public.list_items a;
-- part smart_round_songs
INSERT INTO heya_server.list_items (origin, round_list_id, round, round_position, entity_id)
SELECT 'round', a.list_id, a.round, a."position", a.song_id
FROM public.smart_round_songs a;
-- part music_mix_songs
INSERT INTO heya_server.list_items (origin, account_id, mix_key, mix_position, entity_id, reason, reason_values)
SELECT 'mix', a.account_id, a.mix, a."position", a.song_id, a.reason, a.reason_values
FROM public.music_mix_songs a;
-- part list_members
INSERT INTO heya_server.list_members (list_id, account_id, may_change, pin_position, added_at)
SELECT a.list_id, a.account_id, a.may_change, a.pin_position, a.added_at
FROM public.list_members a;
-- part list_additions
INSERT INTO heya_server.list_additions (list_id, entity_id, account_id)
SELECT a.list_id, a.entity_id, a.account_id
FROM public.list_additions a;
-- part list_links
INSERT INTO heya_server.list_links (id, list_id, connection_id, remote_id, direction, generated, series, remote_name,
       agreed_name, agreed_description, remote_changed_at, synced_at, attempted_at, error, waiting, waiting_token,
       waiting_added, waiting_removed, plan, started_at)
SELECT a.id, a.list_id, a.connection_id, a.remote_id, a.direction, a.generated, a.series, a.remote_name,
       a.agreed_name, a.agreed_description, a.remote_changed_at, a.synced_at, a.attempted_at, a.error, a.waiting,
       a.waiting_token, a.waiting_added, a.waiting_removed, b.plan, b.started_at
FROM public.list_links a
LEFT JOIN public.service_writes b ON a.id = b.link_id;
-- part list_link_items
INSERT INTO heya_server.list_link_items (link_id, "position", remote_item, remote_entry, entity_id, kind, title,
       artist, album, season_number, episode_number, duration_ms, path, size_bytes, mbid, imdb, tmdb, tvdb, state,
       proof)
SELECT a.link_id, a."position", a.remote_item, a.remote_entry, a.entity_id, a.kind, a.title, a.artist, a.album,
       a.season_number, a.episode_number, a.duration_ms, a.path, a.size_bytes, a.mbid, a.imdb, a.tmdb, a.tvdb,
       a.state, a.proof
FROM public.list_link_items a;
-- part list_orders
INSERT INTO heya_server.collection_orders (category, id, list_id, "position", name, description)
SELECT 'viewing', a.id, a.list_id, a."position", a.name, a.description
FROM public.list_orders a;
-- part music_collections
INSERT INTO heya_server.collection_orders (category, id, title, artist, artist_key, title_key, musicbrainz_id)
SELECT 'series', a.id, a.title, a.artist, a.artist_key, a.title_key, a.musicbrainz_id
FROM public.music_collections a;
-- part list_order_items
INSERT INTO heya_server.collection_slots (category, view_order_id, "position", record, kind, title, year,
       first_episode, last_episode)
SELECT 'viewing', a.order_id, a."position", a.record, a.kind, a.title, a.year, a.first_episode, a.last_episode
FROM public.list_order_items a;
-- part music_collection_places
INSERT INTO heya_server.collection_slots (category, collection_id, place, special, volume_number, label, title, year,
       musicbrainz_id)
SELECT 'series', a.collection_id, a.place, a.special, a."position", a.label, a.title, a.year, a.musicbrainz_id
FROM public.music_collection_places a;
-- part music_collection_albums
INSERT INTO heya_server.music_collection_albums (collection_id, place, album_id)
SELECT a.collection_id, a.place, a.album_id
FROM public.music_collection_albums a;
-- part music_blends
INSERT INTO heya_server.music_blends (id, asked_by, asked, created_at, agreed_at)
SELECT a.id, a.asked_by, a.asked, a.created_at, a.agreed_at
FROM public.music_blends a;
-- part service_servers
INSERT INTO heya_server.service_servers (id, service, url, machine_id, name)
SELECT a.id, a.service, a.url, a.machine_id, a.name
FROM public.service_servers a;
-- part service_roots
INSERT INTO heya_server.service_roots (server_id, remote_root, library_path_id, agreed, by_hand, example_remote,
       example_local)
SELECT a.server_id, a.remote_root, a.library_path_id, a.agreed, a.by_hand, a.example_remote, a.example_local
FROM public.service_roots a;
-- part service_connections
INSERT INTO heya_server.service_connections (id, account_id, service, server_id, remote_user, remote_name, secret,
       secret_scheme, connected_at, checked_at, error)
SELECT a.id, a.account_id, a.service, a.server_id, a.remote_user, a.remote_name, a.secret, a.secret_scheme,
       a.connected_at, a.checked_at, a.error
FROM public.service_connections a;
-- part service_originals
INSERT INTO heya_server.service_originals (account_id, server_id, remote_id, name, items, titles, artists, albums,
       taken_at)
SELECT a.account_id, a.server_id, a.remote_id, a.name, a.items, a.titles, a.artists, a.albums, a.taken_at
FROM public.service_originals a;
-- part radio_catalog
INSERT INTO heya_server.radio_catalog (id, name, search, listed_url, stream_url, homepage, image_url, country,
       country_name, place, languages, genres, codec, bitrate_kbps, votes, clicks, working, same_as, missed,
       https_wanted, https_asked_at)
SELECT a.id, a.name, a.search, a.listed_url, a.stream_url, a.homepage, a.image_url, a.country, a.country_name,
       a.place, a.languages, a.genres, a.codec, a.bitrate_kbps, a.votes, a.clicks, a.working, a.same_as, a.missed,
       a.https_wanted, a.https_asked_at
FROM public.radio_catalog a;
-- part radio_icons
INSERT INTO heya_server.radio_icons (homepage, image_url, due_at)
SELECT a.homepage, a.image_url, a.due_at
FROM public.radio_icons a;
-- part radio_names
INSERT INTO heya_server.radio_names (station_id, name)
SELECT a.station_id, a.name
FROM public.radio_names a;
-- part radio_plays
INSERT INTO heya_server.radio_plays (account_id, station_id, station_uuid, name, stream_url, image_url, played_at)
SELECT a.account_id, a.station_id, a.station_uuid, a.name, a.stream_url, a.image_url, a.played_at
FROM public.radio_plays a;
-- part radio_stations
INSERT INTO heya_server.radio_stations (id, account_id, station_key, name, stream_url, favorite, genre, description,
       image_url, country)
SELECT a.id, a.account_id, a.station_key, a.name, a.stream_url, a.favorite, a.genre, a.description, a.image_url,
       a.country
FROM public.radio_stations a;
-- part podcast_feeds
INSERT INTO heya_server.podcast_feeds (feed_key, feed_url, title, publisher, summary, website, image_url, language,
       categories, explicit, checked_at, whole_at, due_at, failures)
SELECT a.feed_key, a.feed_url, a.title, a.publisher, a.summary, a.website, a.image_url, a.language, a.categories,
       a.explicit, a.checked_at, a.whole_at, a.due_at, a.failures
FROM public.podcast_feeds a;
-- part podcast_episodes
INSERT INTO heya_server.podcast_episodes (id, feed_key, episode_key, title, summary, published_at, duration_seconds,
       audio_url, explicit, found_at, chapters_url, chapters_at)
SELECT a.id, a.feed_key, a.episode_key, a.title, a.summary, a.published_at, a.duration_seconds, a.audio_url,
       a.explicit, a.found_at, a.chapters_url, a.chapters_at
FROM public.podcast_episodes a;
-- part podcast_state
INSERT INTO heya_server.podcast_state (account_id, feed_key, feed_url, episode_key, subscribed, position_ms, played,
       updated_at, last_played_at, undo_token, undo_expires_at, undo_total, previous_position_ms, previous_played,
       previous_updated_at, previous_last_played_at, bookmark_offsets_ms, bookmark_notes, followed_at)
SELECT a.account_id, a.feed_key, a.feed_url, a.episode_key, a.subscribed, a.position_ms, a.played, a.updated_at,
       a.last_played_at, a.undo_token, a.undo_expires_at, a.undo_total, a.previous_position_ms, a.previous_played,
       a.previous_updated_at, a.previous_last_played_at, a.bookmark_offsets_ms, a.bookmark_notes, a.followed_at
FROM public.podcast_state a;
-- part task_runs
INSERT INTO heya_server.task_runs (record_type, id, task, library_id, started_at, finished_at, outcome, added_count,
       changed_count, missing_count, failed_count, summary, job_key, queued_at, manual, processed_count,
       reused_count, detected_count, online_count, titles, files, bytes_freed, size_before, size_after)
SELECT 'task', a.id, a.task, a.library_id, a.started_at, a.finished_at, a.outcome, a.added_count, a.changed_count,
       a.missing_count, a.failed_count, a.summary, a.job_key, a.queued_at, a.manual, a.processed_count,
       a.reused_count, a.detected_count, a.online_count, a.titles, a.files, a.bytes_freed, a.size_before,
       a.size_after
FROM public.task_runs a;
-- part backups
INSERT INTO heya_server.task_runs (record_type, finished_at)
SELECT 'backup', a.finished_at
FROM public.backups a;
-- part unused_data
INSERT INTO heya_server.unused_data (kind, files, bytes, counted_at)
SELECT a.kind, a.files, a.bytes, a.counted_at
FROM public.unused_data a;
-- part audit_log
INSERT INTO heya_server.audit_log (id, account_id, action, object_type, object_key, created_at, summary)
SELECT a.id, a.account_id, a.action, a.object_type, a.object_key, a.created_at, a.summary
FROM public.audit_log a;
-- part service_status
INSERT INTO heya_server.service_status (id, role, started_at, last_heartbeat_at, cpu_percent, resident_bytes,
       total_bytes, available_bytes, video_jobs, version, metadata_configured)
SELECT a.id, a.role, a.started_at, a.last_heartbeat_at, a.cpu_percent, a.resident_bytes, a.total_bytes,
       a.available_bytes, a.video_jobs, a.version, a.metadata_configured
FROM public.service_status a;
-- part server_history
INSERT INTO heya_server.server_history (step_minutes, at, cpu_percent, memory_used_bytes, memory_total_bytes,
       network_in_rate, network_out_rate, disk_read_rate, disk_write_rate, streams, conversions, requests,
       answer_steps)
SELECT a.step_minutes, a.at, a.cpu_percent, a.memory_used_bytes, a.memory_total_bytes, a.network_in_rate,
       a.network_out_rate, a.disk_read_rate, a.disk_write_rate, a.streams, a.conversions, a.requests, a.answer_steps
FROM public.server_history a;
-- part server_job_hours
INSERT INTO heya_server.server_job_hours (hour, queue, done, failed)
SELECT a.hour, a.queue, a.done, a.failed
FROM public.server_job_hours a;
-- part host_samples
INSERT INTO heya_server.host_samples (voice, language, model, request, said, duration_ms, sound, made_at, "character")
SELECT a.voice, a.language, a.model, a.request, a.said, a.duration_ms, a.sound, a.made_at, a."character"
FROM public.host_samples a;
-- part stream_limits
INSERT INTO heya_server.stream_limits (only_one, max_streams, max_video_height, max_video_kbps, max_music_kbps,
       pause_minutes)
SELECT a.only_one, a.max_streams, a.max_video_height, a.max_video_kbps, a.max_music_kbps, a.pause_minutes
FROM public.stream_limits a;
-- part network_ranges
INSERT INTO heya_server.network_ranges (kind, range, created_at)
SELECT a.kind, a.range, a.created_at
FROM public.network_ranges a;
-- part server_addresses
INSERT INTO heya_server.server_addresses (url, place, created_at)
SELECT a.url, a.place, a.created_at
FROM public.server_addresses a;
-- part router_port
INSERT INTO heya_server.router_port (only_one, enabled, outside_port, inside_address, inside_port, nonce, problem,
       tried_at, made_way, made_inside_address, made_inside_port, made_asked_port, made_outside_port, made_address,
       made_until)
SELECT a.only_one, a.enabled, a.outside_port, a.inside_address, a.inside_port, a.nonce, a.problem, a.tried_at,
       a.made_way, a.made_inside_address, a.made_inside_port, a.made_asked_port, a.made_outside_port, a.made_address,
       a.made_until
FROM public.router_port a;
-- part server_certificates
INSERT INTO heya_server.server_certificates (source, chain, sealed_key, changed_at)
SELECT a.source, a.chain, a.sealed_key, a.changed_at
FROM public.server_certificates a;
-- part server_domain
INSERT INTO heya_server.server_domain (only_one, name, directory, sealed_account, proof, next_at, busy_until, failures,
       problem, detail, changed_at)
SELECT a.only_one, a.name, a.directory, a.sealed_account, a.proof, a.next_at, a.busy_until, a.failures, a.problem,
       a.detail, a.changed_at
FROM public.server_domain a;
-- part server_cloudflare
INSERT INTO heya_server.server_cloudflare (only_one, zone_id, zone_name, sealed_token, home_address, proxied,
       proxy_ranges, take_over, address, next_at, busy_until, problem, detail, changed_at)
SELECT a.only_one, a.zone_id, a.zone_name, a.sealed_token, a.home_address, a.proxied, a.proxy_ranges, a.take_over,
       a.address, a.next_at, a.busy_until, a.problem, a.detail, a.changed_at
FROM public.server_cloudflare a;
-- part server_dns_records
INSERT INTO heya_server.server_dns_records (name, kind, zone_id, record_id, content)
SELECT a.name, a.kind, a.zone_id, a.record_id, a.content
FROM public.server_dns_records a;
-- part _sqlx_migrations
INSERT INTO heya_server._sqlx_migrations (version, description, installed_on, success, checksum, execution_time)
SELECT a.version, a.description, a.installed_on, a.success, a.checksum, a.execution_time
FROM public._sqlx_migrations a;
