//! Scalar settings and details stored by the media server.

use std::fmt;

use heya_metadata_client::api::BookIdentifiers;
use lofty::tag::{ItemKey, TagType};
use uuid::Uuid;

/// The detail names covered by the partial lookup index in the baseline migration.
pub(crate) const ENTITY_INDEXED_KEYS: &[&str] = &["genre", "tmdb", "imdb"];

// Leave room for the key, UUID and tuple overhead in a PostgreSQL btree entry.
const MAX_INDEXED_VALUE_BYTES: usize = 2_500;
const MAX_HOME_ROWS: u64 = 32;
const MAX_MUSIC_TAG_BYTES: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Server,
    Account,
    Library,
    Path,
    Entity,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValueKind {
    Text,
    PreferenceText(usize),
    Choice(&'static [&'static str]),
    SubtitleOrder,
    /// Workers of a job queue, from 1 to the limit.
    Workers(usize),
    MusicTag,
    Bool,
    Integer,
    NonnegativeInteger,
    Decimal,
    Port,
    Tmdb,
    Imdb,
    Tvdb,
    Tvmaze,
    Anidb,
    Apple,
    NumericProviderId,
    MusicBrainz,
    NfoId,
    NfoImdb,
    NfoNumber,
    Isbn,
    OpenLibrary,
    Asin,
    Year,
    Pages,
    ImdbRating,
    EqGain,
    Accent,
    HomeRowCount,
    HomeRowId,
    TextScale,
    Crossfade,
    Bass,
    LoudnessTarget,
    TextSize,
    Leading,
    ScanSchedule,
    MetadataRefreshDays,
    SubtitleSize,
    ShareType,
    CredentialScheme,
    Secret,
    VideoCacheBytes,
    VideoJobs,
    VideoEngine,
    SonicTracks,
    SonicMemory,
    /// Seconds that one run of a background task may take.
    RuntimeLimit,
    WorkWindow,
    Country,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Key<'name> {
    scope: Scope,
    name: &'name str,
    kind: ValueKind,
}

impl<'name> Key<'name> {
    pub(crate) fn lookup(scope: Scope, name: &'name str) -> Result<Self, KeyError> {
        use Scope::{Account, Entity, File, Library, Path, Server};
        use ValueKind::*;

        let unknown = KeyError::UnknownKey { scope };
        let kind = match (scope, name) {
            (
                Server,
                "scan_schedule" | "cleanup_schedule" | "clean_up_schedule" | "metadata_schedule"
                | "sonic_schedule" | "edges_schedule",
            ) => ScanSchedule,
            (
                Server,
                "scan_enabled" | "cleanup_enabled" | "clean_up_enabled" | "metadata_enabled"
                | "sonic_enabled" | "edges_enabled",
            ) => Bool,
            (Server, "video_cache_bytes") => VideoCacheBytes,
            (Server, "video_jobs") => VideoJobs,
            (Server, "video_engine") => VideoEngine,
            (Server, crate::metadata::RATING_COUNTRY) => Country,
            (Server, "video_prepare") => Choice(&["on_demand", "all"]),
            (Server, "secure_connections") => Choice(&["off", "preferred", "required"]),
            (
                Server,
                "online_markers" | "lan_announcement" | "lyrics_words_first" | "ai_enabled"
                | "ai_off_assistant" | "ai_off_titles" | "ai_off_tonight" | "ai_off_recap"
                | "ai_off_covers" | "ai_off_host" | "ai_off_host_words" | "ai_off_tidy",
            ) => Bool,
            (
                Server,
                "lyrics_sources"
                | "translators"
                | "cast_address"
                | "ai_address"
                | "ai_model_assistant"
                | "ai_model_titles"
                | "ai_model_tonight"
                | "ai_model_recap"
                | "ai_model_covers"
                | "ai_model_host"
                | "ai_model_host_words"
                | "ai_model_tidy"
                | "ai_voice_easy_going"
                | "ai_voice_cheeky"
                | "ai_voice_late_night"
                | "ai_voice_big_energy"
                | "ai_voice_just_the_facts",
            ) => Text,
            (
                Server,
                "translation_month"
                | "translation_day"
                | "subtitle_downloads_day"
                | "missing_days"
                | "ai_cents_per_month",
            ) => NonnegativeInteger,
            (Server, "sonic_tracks") => SonicTracks,
            (Server, "sonic_memory_gb") => SonicMemory,
            (Server, name)
                if let Some(queue) =
                    crate::jobs::settings::QUEUES.iter().find(|q| q.key == name) =>
            {
                Workers(queue.max)
            }
            (Server, name) if crate::jobs::settings::LIMITS.iter().any(|l| l.key == name) => {
                RuntimeLimit
            }
            (Server, name) if crate::scheduler::window::is_key(name) => WorkWindow,
            (Account, name) => account_kind(name).ok_or(unknown)?,
            (
                Library,
                "scheduled_scans" | "metadata_lookups" | "sonic_scheduled" | "watch"
                | "marker_detection" | "use_local_data" | "auto_collections" | "save_pictures"
                | "save_nfo" | "on_screen",
            ) => Bool,
            (Library, "metadata_refresh_days") => MetadataRefreshDays,
            (Library, "metadata_language") => Text,
            (Path, "share_type") => ShareType,
            (
                Path,
                "smb_host" | "smb_share" | "link_root" | "scan_root_identity"
                | "disks_silent_since" | "disks_silent_until",
            ) => Text,
            (Path, "smb_port") => Port,
            (Path, "smb_credential") => Secret,
            (Path, "smb_credential_scheme") => CredentialScheme,
            (
                Entity,
                "genre" | "keyword" | "tagline" | "network" | "content_rating" | "certification"
                | "publisher" | "label" | "language" | "lyrics" | "overview" | "original_title"
                | "country" | "studio" | "creator",
            ) => Text,
            (
                Entity,
                "artwork_poster" | "artwork_backdrop" | "artwork_logo" | "artwork_still"
                | "artwork_cover" | "artwork_portrait" | "artwork_cutout" | "artwork_clearart"
                | "artwork_banner" | "artwork_wide",
            ) => Text,
            (Entity, "tmdb") => Tmdb,
            (Entity, "imdb") => Imdb,
            (Entity, "tvdb") => Tvdb,
            (Entity, "tvmaze") => Tvmaze,
            (Entity, "anidb") => Anidb,
            (Entity, "apple") => Apple,
            (Entity, "anilist" | "mal" | "deezer") => NumericProviderId,
            (
                Entity,
                "musicbrainz"
                | "musicbrainz_release"
                | "musicbrainz_rejected"
                | "namesake_artist"
                | "namesake_from",
            ) => MusicBrainz,
            (Entity, "record_length_ms" | "rating_votes") => NonnegativeInteger,
            (Entity, "record_version" | "recording_choice") => Text,
            (Entity, "book_conflict" | "edits_restored") => Bool,
            (Entity, "book_edition" | "book_published" | "openlibrary_work") => Text,
            (Entity, "isbn") => Isbn,
            (Entity, "openlibrary") => OpenLibrary,
            (Entity, "asin") => Asin,
            (Entity, "rating_imdb") => ImdbRating,
            (Entity, "pages") => Pages,
            (File, name) => file_kind(name).ok_or(unknown)?,
            _ => return Err(unknown),
        };
        Ok(Self { scope, name, kind })
    }

    pub(crate) fn name(self) -> &'name str {
        self.name
    }

    pub(crate) fn is_indexed(self) -> bool {
        self.scope == Scope::Entity && ENTITY_INDEXED_KEYS.contains(&self.name)
    }

    pub(crate) fn parse<'value>(self, raw: &'value str) -> Result<Value<'value>, KeyError> {
        if self.is_indexed() && raw.len() > MAX_INDEXED_VALUE_BYTES {
            return Err(KeyError::IndexedValueTooLong {
                name: self.name.into(),
            });
        }
        if raw.contains('\0') {
            return Err(self.invalid_value());
        }
        let parsed = self.kind.parse(raw).ok_or_else(|| self.invalid_value())?;
        Ok(Value { raw, parsed })
    }

    fn invalid_value(self) -> KeyError {
        KeyError::InvalidValue {
            name: self.name.into(),
            kind: self.kind,
        }
    }
}

fn account_kind(name: &str) -> Option<ValueKind> {
    use ValueKind::*;

    Some(match name {
        "listenbrainz_token" | "lastfm_session" => Secret,
        "listenbrainz_token_scheme" | "lastfm_session_scheme" => CredentialScheme,
        "lastfm_user"
        | "lastfm_since"
        | "lastfm_last_sent"
        | "lastfm_error"
        | "listenbrainz_user"
        | "listenbrainz_since"
        | "listenbrainz_last_sent"
        | "listenbrainz_error" => Text,
        "compact_grid"
        | "ambient"
        | "banner_trailer"
        | "autoplay"
        | "radio_streams"
        | "normalize"
        | "skip_intros"
        | "skip_previews"
        | "lyrics_romaji"
        | "lyrics_translation"
        | "audio_commentary"
        | "subtitles_foreign_only"
        | "reduce_transparency"
        | "eq_on"
        | "host_on" => Bool,
        "host_from" | "host_to" => NonnegativeInteger,
        "host_voice" => PreferenceText(100),
        "host_character" | "host_place" | "host_place_spot" => PreferenceText(20),
        "host_place_name" | "host_place_region" | "host_place_country" => PreferenceText(80),
        "language" | "host_language" | "audio_language" | "subtitles" | "eq_preset" => {
            PreferenceText(40)
        }
        "audio_channels" | "audio_codec" => PreferenceText(40),
        "subtitles_kind" => Choice(&["full", "forced", "sdh"]),
        "preferred_edition" => PreferenceText(120),
        "subtitle_size" => SubtitleSize,
        "subtitle_format" => SubtitleOrder,
        "subtitle_style" => Choice(&["None", "Outline", "Box"]),
        "accent" => Accent,
        "home_banner" => Choice(&["mixed", "new", "for-you", "tonight", "music", "off"]),
        "ambient_strength" => Choice(&["soft", "normal", "strong"]),
        "banner_height" => Choice(&["low", "normal", "tall"]),
        "surface" => Choice(&["dark", "midnight", "dim", "light"]),
        "corners" => Choice(&["rounded", "square"]),
        "motion" => Choice(&["system", "reduced"]),
        "paper_name" => Choice(&["dark", "light", "sepia"]),
        "typeface" => Choice(&["serif", "sans"]),
        "flow" => Choice(&["paged", "scroll"]),
        "fit" => Choice(&["height", "width"]),
        "spread" => Choice(&["single", "double"]),
        "text_scale" => TextScale,
        "crossfade" => Crossfade,
        "bass" => Bass,
        "crossfeed" => Bool,
        "loudness_mode" => Choice(&["track", "album", "auto"]),
        "loudness_target" => LoudnessTarget,
        "text_size" => TextSize,
        "leading" => Leading,
        "eq_band_1" | "eq_band_2" | "eq_band_3" | "eq_band_4" | "eq_band_5" | "eq_band_6"
        | "eq_band_7" | "eq_band_8" | "eq_band_9" | "eq_band_10" => EqGain,
        "home_rows" => HomeRowCount,
        name => {
            let index = name.strip_prefix("home_row_")?;
            if let Some(index) = index.strip_suffix("_shown") {
                positive_integer(index, MAX_HOME_ROWS)?;
                Bool
            } else {
                positive_integer(index, MAX_HOME_ROWS)?;
                HomeRowId
            }
        }
    })
}

fn file_kind(name: &str) -> Option<ValueKind> {
    use ValueKind::*;

    Some(match name {
        "object_key" | "companion_path" | "companion_stamp" | "assigned" | "numbering_kept" => Text,
        "ending" | "ending_failed" | "short_hidden" => Text,
        "nfo_kind" | "nfo_title" | "nfo_original_title" | "nfo_show_title" | "nfo_artist"
        | "nfo_album_artist" | "nfo_plot" | "nfo_genre" | "nfo_edit" => Text,
        "nfo_ours" => Bool,
        "nfo_rating_imdb" => ImdbRating,
        "nfo_year" => Year,
        "nfo_season" | "nfo_episode" => NfoNumber,
        "nfo_tmdb" | "nfo_tvdb" | "nfo_tvmaze" | "nfo_anidb" | "nfo_itunes_album"
        | "nfo_itunes_artist" => NfoId,
        "nfo_imdb" => NfoImdb,
        "nfo_musicbrainz_album"
        | "nfo_musicbrainz_release_group"
        | "nfo_musicbrainz_artist"
        | "nfo_musicbrainz_track" => MusicBrainz,
        "book_format"
        | "book_version"
        | "book_reader"
        | "book_title"
        | "book_author"
        | "book_language"
        | "book_identifier"
        | "book_publisher"
        | "book_date"
        | "book_direction"
        | "book_series"
        | "book_issue"
        | "book_year"
        | "book_manga"
        | "book_subject"
        | "book_description"
        | "book_isbn10"
        | "book_isbn13"
        | "book_creator"
        | "book_reader_unavailable"
        | "book_narrator"
        | "book_edition"
        | "book_isbn"
        | "book_asin"
        | "book_openlibrary"
        | "book_openlibrary_work"
        | "book_identifiers"
        | "book_authors"
        | "book_image_formats"
        | "book_spine_href" => Text,
        "book_pages"
        | "book_sections"
        | "book_sampled_pages"
        | "book_characters"
        | "book_lines"
        | "book_text_bytes"
        | "book_spine_chars"
        | "book_first_page_pixels"
        | "book_largest_page_pixels" => NonnegativeInteger,
        "book_first_page_points" => Decimal,
        "book_encrypted" | "book_fixed_layout" => Bool,
        "probe_format_long_name"
        | "probe_error"
        | "probe_stream_codec_tag_string"
        | "probe_stream_profile"
        | "probe_stream_field_order"
        | "probe_stream_sample_aspect_ratio"
        | "probe_stream_display_aspect_ratio"
        | "probe_stream_pix_fmt"
        | "probe_stream_color_range"
        | "probe_stream_color_space"
        | "probe_stream_channel_layout"
        | "probe_stream_sample_rate"
        | "probe_stream_sample_fmt"
        | "probe_stream_avg_frame_rate"
        | "probe_stream_r_frame_rate"
        | "probe_stream_duration" => Text,
        "probe_format_start_time" => Decimal,
        "probe_format_bit_rate"
        | "probe_stream_bits_per_raw_sample"
        | "probe_stream_bits_per_sample"
        | "probe_stream_dv_profile"
        | "probe_stream_dv_level" => NonnegativeInteger,
        "probe_stream_level" | "probe_stream_rotation" | "probe_chapter_id" => Integer,
        "probe_stream_attached_pic"
        | "probe_stream_hdr10plus"
        | "probe_sample_decoded"
        | "probe_music_has_lyrics"
        | "probe_music_truncated" => Bool,
        "probe_music_format" => Choice(&["vorbis", "id3v2", "id3v1", "ape", "mp4", "riff", "aiff"]),
        name => return probe_tag_kind(name),
    })
}

fn probe_tag_kind(name: &str) -> Option<ValueKind> {
    if let Some(tag) = name.strip_prefix("probe_music_tag_") {
        return music_tag_name(tag).then_some(ValueKind::MusicTag);
    }
    let tag = name
        .strip_prefix("probe_format_tag_")
        .or_else(|| name.strip_prefix("probe_stream_tag_"))?;
    const PROBE_TAGS: &[&str] = &[
        "title",
        "artist",
        "album_artist",
        "album",
        "date",
        "disc",
        "track",
        "musicbrainz_artistid",
        "musicbrainz_albumartistid",
        "musicbrainz_albumid",
        "musicbrainz_releasegroupid",
        "musicbrainz_trackid",
        "replaygain_track_gain",
        "replaygain_track_peak",
        "replaygain_album_gain",
        "replaygain_album_peak",
        "r128_track_gain",
        "r128_album_gain",
    ];
    PROBE_TAGS.contains(&tag).then_some(ValueKind::Text)
}

fn music_tag_name(name: &str) -> bool {
    use ItemKey::*;

    // These are the scanner's explicit aliases and FFprobe fallback names.
    const MUSIC_TAG_ALIASES: &[&str] = &[
        "title",
        "artist",
        "albumartist",
        "album",
        "date",
        "discnumber",
        "tracknumber",
        "language",
        "artists",
        "albumartists",
        "composer",
        "conductor",
        "performer",
        "lyricist",
        "genre",
        "work",
        "movement",
        "movementname",
        "label",
        "catalognumber",
        "barcode",
        "isrc",
        "originaldate",
        "releasedate",
        "releasestatus",
        "releasecountry",
        "releasetype",
        "tracktotal",
        "totaltracks",
        "disctotal",
        "totaldiscs",
        "compilation",
        "artistsort",
        "albumsort",
        "albumartistsort",
        "composersort",
        "musicbrainz_albumid",
        "musicbrainz_albumartistid",
        "musicbrainz_artistid",
        "musicbrainz_trackid",
        "musicbrainz_releasetrackid",
        "musicbrainz_releasegroupid",
        "musicbrainz_workid",
        "acoustid_id",
        "replaygain_track_gain",
        "replaygain_track_peak",
        "replaygain_album_gain",
        "replaygain_album_peak",
        "r128_track_gain",
        "r128_album_gain",
        "tidal_track_id",
        "deezer_track_id",
        "deezer_artist_id",
        "itunes_album_id",
        "itunes_track_id",
        "itunes_artist_id",
        "spotify_track_id",
        "artist_credit",
        "albumartist_credit",
        "genius_track_id",
        "musicbrainz_originalalbumid",
        "originalyear",
        "arranger",
        "remixer",
        "mixer",
        "producer",
        "engineer",
        "orchestra",
        "ensemble",
        "soloist",
        "featured_artist",
        "performers",
        "writer",
        "librettist",
        "movementnumber",
        "movementtotal",
        "grouping",
        "publisher",
        "asin",
        "discsubtitle",
        "artists_credit",
        "albumartists_credit",
        "artists_sort",
        "albumartists_sort",
        "bpm",
        "initialkey",
        "mood",
        "media",
        "script",
        "tsrc",
        "tmed",
        "tdor",
        "tso2",
        "musicbrainz album id",
        "musicbrainz album artist id",
        "musicbrainz artist id",
        "musicbrainz release track id",
        "musicbrainz release group id",
        "musicbrainz work id",
        "musicbrainz album release country",
        "musicbrainz album type",
    ];
    if MUSIC_TAG_ALIASES.contains(&name) {
        return true;
    }
    // Match probe::music::public_key for container-independent public tags.
    if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return false;
    }
    let Some(key) = ItemKey::from_key(TagType::VorbisComments, name) else {
        return false;
    };
    match key {
        Comment | Description | Lyrics | UnsyncLyrics | AcoustIdFingerprint | Popularimeter
        | EncodedBy | EncoderSettings | FileOwner | OriginalFileName | IntegerBpm
        | ComposerSortOrder => false,
        _ => key
            .map_key(TagType::VorbisComments)
            .is_some_and(|mapped| mapped.eq_ignore_ascii_case(name)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubtitleSize {
    Small,
    Medium,
    Large,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShareType {
    File,
    Smb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialScheme {
    Aes256GcmV1,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ParsedValue<'value> {
    Text(&'value str),
    Choice(&'value str),
    Bool(bool),
    Integer(i64),
    Unsigned(u64),
    Number(f64),
    Uuid(Uuid),
    ScanSchedule(&'value str),
    SubtitleSize(SubtitleSize),
    ShareType(ShareType),
    CredentialScheme(CredentialScheme),
    Secret,
}

/// `any`, or the subtitle kinds to prefer, best first and separated by commas.
pub(crate) fn subtitle_order(raw: &str) -> bool {
    let mut seen = Vec::new();
    raw == "any"
        || raw.split(',').all(|kind| {
            let new = matches!(kind, "styled" | "text" | "image") && !seen.contains(&kind);
            seen.push(kind);
            new
        })
}

/// A named accent color or any other as `#rrggbb` in lower case.
pub(crate) fn accent(raw: &str) -> bool {
    ["violet", "blue", "teal", "green", "amber", "rose", "red"].contains(&raw)
        || raw.strip_prefix('#').is_some_and(|hex| {
            hex.len() == 6 && hex.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        })
}

impl ValueKind {
    fn parse(self, raw: &str) -> Option<ParsedValue<'_>> {
        use ParsedValue::{Bool, Integer, Number, Text, Unsigned};

        Some(match self {
            Self::Text => Text((!raw.trim().is_empty()).then_some(raw)?),
            Self::PreferenceText(max) => Text(
                (raw.chars().count() <= max && !raw.chars().any(char::is_control))
                    .then_some(raw)?,
            ),
            Self::Choice(choices) => ParsedValue::Choice(choices.contains(&raw).then_some(raw)?),
            Self::Accent => ParsedValue::Choice(accent(raw).then_some(raw)?),
            Self::SubtitleOrder => ParsedValue::Choice(subtitle_order(raw).then_some(raw)?),
            Self::MusicTag => {
                Text((!raw.trim().is_empty() && raw.len() <= MAX_MUSIC_TAG_BYTES).then_some(raw)?)
            }
            Self::Bool => Bool(raw.parse().ok()?),
            Self::Integer => Integer(raw.parse().ok()?),
            Self::NonnegativeInteger => Unsigned(raw.parse().ok()?),
            Self::Decimal => Number(decimal_in(raw, f64::MIN, f64::MAX)?),
            Self::Port => Unsigned(positive_integer(raw, u64::from(u16::MAX))?),
            Self::Tmdb
            | Self::Tvdb
            | Self::Tvmaze
            | Self::Anidb
            | Self::Apple
            | Self::NumericProviderId => Unsigned(positive_integer(raw, i64::MAX as u64)?),
            Self::MusicBrainz => {
                let id = Uuid::parse_str(raw).ok()?;
                ParsedValue::Uuid((!id.is_nil()).then_some(id)?)
            }
            Self::NfoId => Unsigned(raw.parse::<u64>().ok().filter(|id| *id > 0)?),
            Self::NfoNumber => Integer(i64::from(raw.parse::<i32>().ok()?)),
            Self::Isbn | Self::OpenLibrary | Self::Asin => {
                let ids = BookIdentifiers {
                    isbn: (self == Self::Isbn).then(|| raw.to_owned()),
                    openlibrary: (self == Self::OpenLibrary).then(|| raw.to_owned()),
                    asin: (self == Self::Asin).then(|| raw.to_owned()),
                };
                ids.claims()?;
                Text(raw)
            }
            Self::Year => {
                let year = raw.parse::<u64>().ok()?;
                Unsigned((1_000..=2_999).contains(&year).then_some(year)?)
            }
            Self::Pages => Unsigned(positive_integer(raw, u64::from(u32::MAX))?),
            Self::Imdb | Self::NfoImdb => {
                let digits = raw.strip_prefix("tt")?;
                if (self == Self::Imdb && !digits.bytes().all(|byte| byte.is_ascii_digit()))
                    || digits.parse::<u64>().ok()? == 0
                {
                    return None;
                }
                Text(raw)
            }
            Self::ImdbRating => Number(decimal_in(raw, 0.0, 10.0)?),
            Self::EqGain => Number(decimal_in(raw, -12.0, 12.0)?),
            Self::MetadataRefreshDays => match raw {
                "0" | "30" | "60" | "90" => Unsigned(raw.parse().ok()?),
                _ => return None,
            },
            Self::HomeRowCount => {
                let count = raw.parse::<u64>().ok()?;
                Unsigned((count <= MAX_HOME_ROWS).then_some(count)?)
            }
            Self::HomeRowId => Text(
                (!raw.is_empty()
                    && raw.len() <= 40
                    && raw.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    }))
                .then_some(raw)?,
            ),
            Self::TextScale => Number(decimal_in(raw, 0.0, 3.0)?),
            Self::Crossfade => Number(decimal_in(raw, 0.0, 12.0)?),
            Self::Bass => Number(decimal_in(raw, 0.0, 1.0)?),
            Self::LoudnessTarget => Number(decimal_in(raw, -23.0, -11.0)?),
            Self::TextSize => Number(decimal_in(raw, 14.0, 30.0)?),
            Self::Leading => Number(decimal_in(raw, 1.4, 1.9)?),
            Self::ScanSchedule => {
                // Validate independently of when the caller reads the setting.
                crate::scheduler::next(raw, 0).ok()?;
                ParsedValue::ScanSchedule(raw)
            }
            Self::SubtitleSize => ParsedValue::SubtitleSize(match raw {
                "Small" => SubtitleSize::Small,
                "Medium" => SubtitleSize::Medium,
                "Large" => SubtitleSize::Large,
                _ => return None,
            }),
            Self::ShareType => ParsedValue::ShareType(match raw {
                "file" => ShareType::File,
                "smb" => ShareType::Smb,
                _ => return None,
            }),
            Self::CredentialScheme => ParsedValue::CredentialScheme(match raw {
                "aes-256-gcm-v1" => CredentialScheme::Aes256GcmV1,
                _ => return None,
            }),
            Self::Secret => (!raw.trim().is_empty()).then_some(ParsedValue::Secret)?,
            // 64 MiB holds the largest preview sheet twice. The limit is 16 TiB.
            Self::VideoCacheBytes => {
                Unsigned(positive_integer(raw, 16 << 40).filter(|bytes| *bytes >= 64 << 20)?)
            }
            Self::VideoJobs => Unsigned(positive_integer(raw, 16)?),
            // `auto`, `software` or a device ID such as `cuda:0`.
            Self::Country => Text(crate::metadata::rating_country(raw).then_some(raw)?),
            Self::VideoEngine => Text(
                (!raw.is_empty()
                    && raw.len() <= 40
                    && raw.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b':'
                    }))
                .then_some(raw)?,
            ),
            Self::SonicTracks => Unsigned(positive_integer(
                raw,
                crate::jobs::settings::MOST_SONIC_TRACKS as _,
            )?),
            Self::SonicMemory => Unsigned(positive_integer(
                raw,
                crate::jobs::settings::MOST_SONIC_MEMORY,
            )?),
            Self::RuntimeLimit => Unsigned(
                positive_integer(raw, *crate::jobs::settings::LIMIT_RANGE.end() as _)
                    .filter(|seconds| crate::jobs::settings::LIMIT_RANGE.contains(seconds))?,
            ),
            Self::Workers(max) => Unsigned(positive_integer(raw, max as _)?),
            Self::WorkWindow => {
                crate::scheduler::window::Window::parse(raw)?;
                Text(raw)
            }
        })
    }
}

fn positive_integer(raw: &str, max: u64) -> Option<u64> {
    if raw.starts_with('0') || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = raw.parse().ok()?;
    (value <= max).then_some(value)
}

fn decimal_in(raw: &str, min: f64, max: f64) -> Option<f64> {
    let value = raw.parse().ok()?;
    (min..=max).contains(&value).then_some(value)
}

pub(crate) struct Value<'value> {
    raw: &'value str,
    parsed: ParsedValue<'value>,
}

impl<'value> Value<'value> {
    pub(crate) fn parsed(&self) -> ParsedValue<'value> {
        self.parsed
    }

    pub(crate) fn public_text(&self) -> Option<&'value str> {
        (!matches!(self.parsed, ParsedValue::Secret)).then_some(self.raw)
    }

    /// Access the opaque encrypted credential for internal storage or SMB connection setup.
    pub(crate) fn secret_text(&self) -> Option<&'value str> {
        matches!(self.parsed, ParsedValue::Secret).then_some(self.raw)
    }
}

impl fmt::Debug for Value<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.public_text() {
            Some(_) => fmt::Debug::fmt(&self.parsed, f),
            None => f.write_str("[redacted]"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyError {
    UnknownKey { scope: Scope },
    InvalidValue { name: Box<str>, kind: ValueKind },
    IndexedValueTooLong { name: Box<str> },
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKey { scope } => write!(f, "unknown key in {scope:?} scope"),
            Self::InvalidValue { name, kind } => write!(f, "invalid {kind:?} value for {name}"),
            Self::IndexedValueTooLong { name } => {
                write!(
                    f,
                    "value for indexed key {name} exceeds {MAX_INDEXED_VALUE_BYTES} bytes"
                )
            }
        }
    }
}

impl std::error::Error for KeyError {}
