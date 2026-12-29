# Database

This page gives contributors an overview of the PostgreSQL tables. The exact columns are in [`migrations/`](../migrations/).

Heya needs a PostgreSQL database of its own. The `vector` extension is optional and makes the search for similar songs faster.
Two groups of tables belong to others: River owns `river_*`, and SQLx owns `_sqlx_migrations`. Do not write to them directly.

## Core

| Tables | Contents |
| --- | --- |
| `accounts`, `account_sessions`, `app_passwords`, `library_access` | People, their sign-ins, passwords for other apps, and the libraries that each may open |
| `config`, `libraries_config` | Settings of the server and of an account, and settings of a library or one of its folders |
| `libraries`, `library_paths` | Libraries and their folders |
| `library_files`, `library_files_details`, `file_streams`, `file_segments` | Files, their tags, their picture and sound tracks, and their parts such as chapters and intros |
| `entities`, `entities_details`, `entity_files` | Films, series, seasons, episodes, artists, albums, songs and books, and the files of each |
| `tv_series`, `tv_seasons`, `tv_episodes`, `music_artists`, `music_albums`, `music_tracks`, `music_credits` | Columns that only one kind of entity has |
| `people`, `credits` | Cast and crew |
| `entity_metadata`, `entity_overrides`, `metadata_sync` | The state of matching, edits by hand, and the position in the change feed of the metadata service |
| `entity_progress`, `play_events` | Position, favorite and rating of each account, and its history |
| `lists`, `list_items`, `list_members` | Playlists, collections and queues, and the people who share them |
| `playback_sessions` | Current playback |
| `task_runs`, `scan_checkpoints`, `audit_log`, `service_status` | Scans and other runs, their saved positions, the activity of administrators, and the heartbeat of each role |

An entity points to its parent with `parent_id`: an episode to its season, and a song to its album.

## Tables of single features

| Feature | Tables |
| --- | --- |
| Music analysis | `file_steps`, `file_step_versions`, `file_steps_fill`, `sonic_analysis`, `unmeasured_songs`, `song_edges`, `song_beats`, `file_tempo`, `music_mix_lists`, `music_mix_songs`, `music_blends`, `smart_rounds` |
| Musicians and editions | `music_contributors`, `music_works`, `music_places`, `music_labels`, `music_covers`, `album_editions`, `music_credit_names`, `music_collections`, `artist_releases` |
| Lyrics and subtitles | `song_lyrics`, `lyrics_translations`, `subtitle_downloads` |
| People on screen | `on_screen_files`, `on_screen_times`, `on_screen_groups`, `on_screen_faces`, `known_faces`, `named_faces` |
| Prepared media | `video_made`, `trickplay_sets`, `saved_files`, `playback_plans` |
| Rooms | `rooms`, `room_items`, `room_members`, `room_outputs`, `room_messages` |
| Radio and podcasts | `radio_stations`, `radio_directory`, `podcast_feeds`, `podcast_episodes`, `podcast_state` |
| Other services | `service_connections`, `list_links`, `outside_listens`, `play_imports` |
| Network | `network_ranges`, `server_addresses`, `server_certificates`, `server_domain`, `stream_limits`, `device_abilities` |
| Assistant and radio host | `ai_use`, `ai_months`, `host_samples` |
| Trash and clean-up | `trashed_files`, `unused_data`, `scan_missing` |

## Kept lists and counts

Some answers cost too much to compute for each page. Triggers and background jobs keep them in tables, such as `list_orders`, `library_counts`, `genre_counts`, `title_streams` and `season_counts`.
A table whose name ends in `_due` lists the rows that need an update.

Never write to a kept table by hand. Change the source, and let the trigger note it.

## Rules

- [Migrations](develop.md#migrations) says how to change the schema.
- Settings are rows, not columns. `crates/base/src/keys.rs` defines each key and checks its value.
- Pictures, metadata documents and prepared media are files in the data directory. The database holds only their keys.
- Paths of media files are relative to their library folder. Passwords of shares are sealed with a key that is not in the database.
