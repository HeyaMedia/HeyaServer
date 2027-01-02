#![cfg(unix)]

#[path = "service/routes.rs"]
mod routes;

#[path = "service/accounts.rs"]
mod accounts;
#[path = "service/acme.rs"]
mod acme;
#[path = "service/acoustic.rs"]
mod acoustic;
#[path = "service/admin.rs"]
mod admin;
#[path = "service/ages.rs"]
mod ages;
#[path = "service/ai.rs"]
mod ai;
#[path = "service/ai_pictures.rs"]
mod ai_pictures;
#[path = "service/airplay.rs"]
mod airplay;
#[path = "service/airplay_video.rs"]
mod airplay_video;
#[path = "service/album_owner.rs"]
mod album_owner;
#[path = "service/analyze.rs"]
mod analyze;
#[path = "service/api_tokens.rs"]
mod api_tokens;
#[path = "service/artist_join.rs"]
mod artist_join;
#[path = "service/artwork.rs"]
mod artwork;
#[path = "service/artwork_jobs.rs"]
mod artwork_jobs;
#[path = "service/browse.rs"]
mod browse;
#[path = "service/cast_history.rs"]
mod cast_history;
#[path = "service/casting.rs"]
mod casting;
#[path = "service/client.rs"]
mod client;
#[path = "service/item_pages.rs"]
mod item_pages;
#[path = "service/watch_ai.rs"]
mod watch_ai;

#[path = "service/command_line.rs"]
mod command_line;
#[path = "service/counts.rs"]
mod counts;
#[path = "service/credit_guests.rs"]
mod credit_guests;
#[path = "service/credit_names.rs"]
mod credit_names;
#[path = "service/dashboard.rs"]
mod dashboard;

#[path = "service/chosen_pictures.rs"]
mod chosen_pictures;
#[path = "service/clean_up.rs"]
mod clean_up;
#[path = "service/device_code.rs"]
mod device_code;
#[path = "service/edition_queue.rs"]
mod edition_queue;
#[path = "service/explicit_songs.rs"]
mod explicit_songs;
#[path = "service/file_import.rs"]
mod file_import;
#[path = "service/first_start.rs"]
mod first_start;
#[path = "service/folder_albums.rs"]
mod folder_albums;
#[path = "service/genre_rule.rs"]
mod genre_rule;
#[path = "service/guests.rs"]
mod guests;
#[path = "service/hanging_disks.rs"]
mod hanging_disks;
#[cfg(target_os = "macos")]
#[path = "service/videotoolbox.rs"]
mod hardware;
#[path = "service/hierarchy.rs"]
mod hierarchy;
#[path = "service/history_resume.rs"]
mod history_resume;
#[path = "service/inventory_scale.rs"]
mod inventory_scale;
#[path = "service/item_files.rs"]
mod item_files;
#[path = "service/joins.rs"]
mod joins;
#[path = "service/library.rs"]
mod library;
#[path = "service/listed_releases.rs"]
mod listed_releases;
#[path = "service/listen.rs"]
mod listen;
#[path = "service/lyrics.rs"]
mod lyrics;
#[path = "service/markers.rs"]
mod markers;
#[path = "service/match_undo.rs"]
mod match_undo;
#[path = "service/mcp.rs"]
mod mcp;
#[path = "service/media_marks.rs"]
mod media_marks;
#[path = "service/metadata_tree.rs"]
mod metadata_tree;
#[path = "service/missing_films.rs"]
mod missing_films;
#[path = "service/music_collections.rs"]
mod music_collections;
#[path = "service/music_facts.rs"]
mod music_facts;
#[path = "service/music_people.rs"]
mod music_people;
#[path = "service/music_releases.rs"]
mod music_releases;
#[path = "service/music_videos.rs"]
mod music_videos;
#[path = "service/namesake_moves.rs"]
mod namesake_moves;
#[path = "service/network.rs"]
mod network;
#[path = "service/on_screen.rs"]
mod on_screen;
#[path = "service/other_names.rs"]
mod other_names;
#[path = "service/performers.rs"]
mod performers;
#[path = "service/person_redirect.rs"]
mod person_redirect;
#[path = "service/place_episodes.rs"]
mod place_episodes;
#[path = "service/play_audio.rs"]
mod play_audio;
#[path = "service/play_intent.rs"]
mod play_intent;
#[path = "service/play_memory.rs"]
mod play_memory;
#[path = "service/play_tracks.rs"]
mod play_tracks;
#[path = "service/playback.rs"]
mod playback;
#[path = "service/playback_control.rs"]
mod playback_control;
#[path = "service/playlist_sync.rs"]
mod playlist_sync;
#[path = "service/plex_import.rs"]
mod plex_import;
#[path = "service/profile.rs"]
mod profile;
#[path = "service/profile_events.rs"]
mod profile_events;
#[path = "service/progress.rs"]
mod progress;
#[path = "service/progressive.rs"]
mod progressive;
#[path = "service/provider_pause.rs"]
mod provider_pause;
#[path = "service/reading.rs"]
mod reading;
#[path = "service/reading_fixtures.rs"]
mod reading_fixtures;
#[path = "service/receipts.rs"]
mod receipts;
#[path = "service/remove_missing.rs"]
mod remove_missing;
#[path = "service/renamed_files.rs"]
mod renamed_files;
#[path = "service/renumbered_files.rs"]
mod renumbered_files;
#[path = "service/requests.rs"]
mod requests;
#[path = "service/retired_files.rs"]
mod retired_files;
#[path = "service/rights.rs"]
mod rights;
#[path = "service/rooms.rs"]
mod rooms;
#[path = "service/save_beside.rs"]
mod save_beside;
#[path = "service/scanner.rs"]
mod scanner;
#[path = "service/scheduler.rs"]
mod scheduler;
#[path = "service/scrobbling.rs"]
mod scrobbling;
#[path = "service/search.rs"]
mod search;
#[path = "service/search_start.rs"]
mod search_start;
#[cfg(target_os = "macos")]
#[path = "service/share.rs"]
mod share;
#[path = "service/shared_mixes.rs"]
mod shared_mixes;
#[path = "service/shared_playlists.rs"]
mod shared_playlists;
#[path = "service/skip_times.rs"]
mod skip_times;
#[path = "service/song_edges.rs"]
mod song_edges;
#[path = "service/song_join.rs"]
mod song_join;
#[path = "service/song_resume.rs"]
mod song_resume;
#[path = "service/sonic.rs"]
mod sonic;
#[path = "service/sonic_recommendations.rs"]
mod sonic_recommendations;
#[path = "service/storage.rs"]
mod storage;
#[path = "service/subtitles.rs"]
mod subtitles;
#[path = "service/support.rs"]
mod support;
#[path = "service/trash.rs"]
mod trash;
#[path = "service/unmeasured_songs.rs"]
mod unmeasured_songs;
#[path = "service/upcoming.rs"]
mod upcoming;
#[path = "service/video_made.rs"]
mod video_made;
#[path = "service/video_progress.rs"]
mod video_progress;
#[path = "service/work.rs"]
mod work;
#[path = "service/work_hours.rs"]
mod work_hours;
