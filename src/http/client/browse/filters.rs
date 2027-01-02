//! Combined library filters. A title must satisfy every field, and any one
//! value within a field. A client saves the same JSON object that it sends.
use super::*;
use crate::library::title_streams::{
    self, AUDIO_CODEC, DOLBY_VISION_STREAM, DTS_PROFILES, LANGUAGE_KEY, PICTURES, RESOLUTION,
    dts_profile, not_picture,
};

/// Characters in one `filters` parameter.
const MAX_LENGTH: usize = 8192;
/// Values in one field.
const MAX_VALUES: usize = 50;

const RESOLUTIONS: &[(&str, &str)] = &[
    ("2160p", "4K"),
    ("1080p", "1080p"),
    ("720p", "720p"),
    ("sd", "SD"),
];
const HDR: &[(&str, &str)] = &[
    ("dolby_vision", "Dolby Vision"),
    ("hdr", "HDR"),
    ("hdr10", "HDR10"),
    ("hdr10_plus", "HDR10+"),
    ("hlg", "HLG"),
    ("sdr", "SDR"),
];
const VIDEO_CODECS: &[(&str, &str)] = &[
    ("av1", "AV1"),
    ("h264", "H.264"),
    ("hevc", "HEVC"),
    ("mpeg2video", "MPEG-2"),
    ("mpeg4", "MPEG-4"),
    ("vc1", "VC-1"),
    ("vp9", "VP9"),
];
const AUDIO_CODECS: &[(&str, &str)] = &[
    ("aac", "AAC"),
    ("ac3", "Dolby Digital"),
    ("alac", "ALAC"),
    ("atmos", "Dolby Atmos"),
    ("dts", "DTS"),
    ("dts_hd", "DTS-HD"),
    ("dts_x", "DTS:X"),
    ("eac3", "Dolby Digital Plus"),
    ("flac", "FLAC"),
    ("mp2", "MP2"),
    ("mp3", "MP3"),
    ("opus", "Opus"),
    ("pcm", "PCM"),
    ("truehd", "TrueHD"),
    ("vorbis", "Vorbis"),
];
// ISO 639-2 code, label, and the other spellings that files carry. Playback
// track selection has the same mapping in `playback/tracks.rs`.
const LANGUAGES: &[(&str, &str, &[&str])] = &[
    ("ara", "Arabic", &["ar"]),
    ("ben", "Bengali", &["bn"]),
    ("bul", "Bulgarian", &["bg"]),
    ("cat", "Catalan", &["ca"]),
    ("ces", "Czech", &["cs", "cze"]),
    ("cym", "Welsh", &["cy", "wel"]),
    ("dan", "Danish", &["da"]),
    ("deu", "German", &["de", "ger"]),
    ("ell", "Greek", &["el", "gre"]),
    ("eng", "English", &["en"]),
    ("est", "Estonian", &["et"]),
    ("eus", "Basque", &["eu", "baq"]),
    ("fas", "Persian", &["fa", "per"]),
    ("fil", "Filipino", &["tgl", "tl"]),
    ("fin", "Finnish", &["fi"]),
    ("fra", "French", &["fr", "fre"]),
    ("glg", "Galician", &["gl"]),
    ("heb", "Hebrew", &["he"]),
    ("hin", "Hindi", &["hi"]),
    ("hrv", "Croatian", &["hr", "scr"]),
    ("hun", "Hungarian", &["hu"]),
    ("ind", "Indonesian", &["id"]),
    ("isl", "Icelandic", &["is", "ice"]),
    ("ita", "Italian", &["it"]),
    ("jpn", "Japanese", &["ja"]),
    ("kan", "Kannada", &["kn"]),
    ("kor", "Korean", &["ko"]),
    ("lav", "Latvian", &["lv"]),
    ("lit", "Lithuanian", &["lt"]),
    ("mal", "Malayalam", &["ml"]),
    ("mar", "Marathi", &["mr"]),
    ("mkd", "Macedonian", &["mk", "mac"]),
    ("msa", "Malay", &["ms", "may"]),
    ("nld", "Dutch", &["nl", "dut"]),
    ("nno", "Norwegian Nynorsk", &["nn"]),
    ("nob", "Norwegian Bokmål", &["nb"]),
    ("nor", "Norwegian", &["no"]),
    ("pol", "Polish", &["pl"]),
    ("por", "Portuguese", &["pt"]),
    ("ron", "Romanian", &["ro", "rum"]),
    ("rus", "Russian", &["ru"]),
    ("slk", "Slovak", &["sk", "slo"]),
    ("slv", "Slovenian", &["sl"]),
    ("spa", "Spanish", &["es"]),
    ("srp", "Serbian", &["sr", "scc"]),
    ("swe", "Swedish", &["sv"]),
    ("tam", "Tamil", &["ta"]),
    ("tel", "Telugu", &["te"]),
    ("tha", "Thai", &["th"]),
    ("tur", "Turkish", &["tr"]),
    ("ukr", "Ukrainian", &["uk"]),
    ("urd", "Urdu", &["ur"]),
    ("vie", "Vietnamese", &["vi"]),
    ("zho", "Chinese", &["zh", "chi"]),
];

fn language(raw: &str) -> String {
    let value = raw.trim().to_ascii_lowercase();
    let value = value.split(['-', '_']).next().unwrap_or_default();
    LANGUAGES
        .iter()
        .find(|(code, label, aliases)| {
            *code == value || aliases.contains(&value) || label.eq_ignore_ascii_case(value)
        })
        .map_or(value, |(code, ..)| code)
        .into()
}

/// Every spelling a file can carry for the chosen languages.
fn spellings(codes: &[String]) -> Vec<String> {
    let mut all = codes.to_vec();
    for (code, label, aliases) in LANGUAGES {
        if codes.iter().any(|chosen| chosen == code) {
            all.extend(aliases.iter().map(|alias| (*alias).to_owned()));
            all.push(label.to_ascii_lowercase());
        }
    }
    all
}

/// A field holds any of its values. An empty or absent field does not filter.
#[derive(Clone, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct LibraryFilters {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    genre: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    year: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    decade: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    year_from: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    year_to: Option<i32>,
    /// The lowest primary rating, 0 to 100.
    #[serde(skip_serializing_if = "Option::is_none")]
    min_rating: Option<u8>,
    /// The longest movie, in minutes. Series are never left out by length.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_minutes: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    content_rating: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    collection: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    country: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    studio: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    network: Vec<String>,
    /// Series status, such as "Ended". Movies have none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    status: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    director: Vec<Uuid>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    actor: Vec<Uuid>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    writer: Vec<Uuid>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    producer: Vec<Uuid>,
    /// unwatched, in_progress or watched.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    watched: Vec<String>,
    /// 2160p, 1080p, 720p or sd.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    resolution: Vec<String>,
    /// dolby_vision, hdr, hdr10, hdr10_plus, hlg or sdr.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hdr: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    video_codec: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    audio_codec: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    audio_language: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    subtitle_language: Vec<String>,
    /// Music only: whether this account played it. An album or artist is played
    /// when one of its songs is.
    #[serde(skip_serializing_if = "Option::is_none")]
    played: Option<bool>,
}

impl LibraryFilters {
    pub fn parse(raw: &str) -> Result<Self, ApiError> {
        if raw.len() > MAX_LENGTH {
            return Err(invalid());
        }
        let mut f: Self = serde_json::from_str(raw).map_err(|_| invalid())?;
        let text = [
            &f.genre,
            &f.content_rating,
            &f.country,
            &f.studio,
            &f.network,
            &f.status,
            &f.video_codec,
            &f.audio_codec,
            &f.audio_language,
            &f.subtitle_language,
        ];
        let known = |values: &[String], names: &[(&str, &str)]| {
            values.len() <= MAX_VALUES && values.iter().all(|v| names.iter().any(|(id, _)| id == v))
        };
        let valid = |v: &String, max: usize| !v.is_empty() && v.len() <= max && !v.contains('\0');
        let years = |values: &[String]| {
            values.len() <= MAX_VALUES
                && values
                    .iter()
                    .all(|v| v.parse::<i32>().is_ok_and(|v| (1..=9999).contains(&v)))
        };
        if text
            .iter()
            .any(|list| list.len() > MAX_VALUES || !list.iter().all(|v| valid(v, 256)))
            || f.collection.len() > MAX_VALUES
            || !f.collection.iter().all(|v| valid(v, 2500))
            || [&f.director, &f.actor, &f.writer, &f.producer]
                .iter()
                .any(|list| list.len() > MAX_VALUES)
            || !years(&f.year)
            || !years(&f.decade)
            || [f.year_from, f.year_to]
                .iter()
                .flatten()
                .any(|v| !(1..=9999).contains(v))
            || f.min_rating.is_some_and(|v| v > 100)
            || !known(&f.resolution, RESOLUTIONS)
            || !known(&f.hdr, HDR)
            || f.watched.len() > 3
            || !f
                .watched
                .iter()
                .all(|v| matches!(v.as_str(), "unwatched" | "in_progress" | "watched"))
        {
            return Err(invalid());
        }
        for code in f.audio_language.iter_mut().chain(&mut f.subtitle_language) {
            *code = language(code);
        }
        Ok(f)
    }

    /// Whether music of this kind has every field that is set. A field that does
    /// not count is refused, so that no filter is ignored in silence.
    pub fn fits_music(&self, kind: &str) -> bool {
        let mut rest = Self {
            genre: Vec::new(),
            audio_codec: Vec::new(),
            played: None,
            ..self.clone()
        };
        // An artist has no year.
        if kind != "artist" {
            rest.year = Vec::new();
            rest.decade = Vec::new();
            rest.year_from = None;
            rest.year_to = None;
        }
        rest == Self::default()
    }

    pub fn asks_played(&self) -> bool {
        self.played.is_some()
    }

    /// The conditions on a row `b` of music of one kind, for a page or, with
    /// `count`, for the totals alone. One of them leads: it
    /// names its titles as a list, which the index follows. The others are asked
    /// of each title, because PostgreSQL compares a title with a second list one
    /// by one, and that took seconds for a genre or a codec with many songs.
    pub fn apply_music(
        &self,
        sql: &mut QueryBuilder<Postgres>,
        user: Uuid,
        libs: &[Uuid],
        kind: &str,
        count: bool,
    ) {
        let years = !self.year.is_empty()
            || !self.decade.is_empty()
            || self.year_from.is_some()
            || self.year_to.is_some();
        // A few years have fewer songs than most genres; many years have more.
        let years_lead = years && kind == "track" && self.few_years();
        if !self.genre.is_empty() {
            if years_lead {
                song_has_genre(sql, &self.genre, false);
            } else if kind == "track" {
                song_genre_filter(sql, &self.genre);
            } else {
                sql.push(" AND b.id=ANY(ARRAY(");
                tagged(sql, &self.genre);
                sql.push("))");
            }
        }
        if !self.audio_codec.is_empty() {
            let leads = self.genre.is_empty() && !years && self.played != Some(true);
            // A count reads a common format as a whole, and compares it once.
            sql.push(if leads && count {
                " AND b.id IN (SELECT entity_id FROM entity_facets WHERE facet='codec' AND codec=ANY("
            } else if leads {
                " AND b.id=ANY(ARRAY(SELECT entity_id FROM entity_facets WHERE facet='codec' AND codec=ANY("
            } else {
                " AND EXISTS(SELECT FROM entity_facets v WHERE v.facet='codec' AND v.entity_id=b.id AND v.codec=ANY("
            })
            .push_bind(self.audio_codec.clone())
            .push(if leads && !count { ")))" } else { "))" });
        }
        if years && kind == "track" {
            // A song has the year of its album, which is `b` in here.
            let leads = years_lead || self.genre.is_empty() && self.audio_codec.is_empty();
            sql.push(if leads {
                " AND b.parent_id=ANY(ARRAY("
            } else {
                " AND b.parent_id IN ("
            })
            .push(
                "SELECT b.id FROM entities b
                    WHERE b.kind='album' AND b.available AND b.library_id=ANY(",
            )
            .push_bind(libs)
            .push(")");
            self.years(sql);
            sql.push(if leads { "))" } else { ")" });
        } else if years {
            self.years(sql);
        }
        if let Some(played) = self.played {
            let songs = match kind {
                "track" => "SELECT p.entity_id FROM account_items p WHERE p.position_unit IS NOT NULL AND ",
                "album" => {
                    "SELECT t.parent_id FROM account_items p
                     JOIN entities t ON p.position_unit IS NOT NULL AND t.id=p.entity_id AND t.kind='track' AND t.available
                     WHERE t.parent_id IS NOT NULL AND "
                }
                _ => {
                    "SELECT a.parent_id FROM account_items p
                     JOIN entities t ON p.position_unit IS NOT NULL AND t.id=p.entity_id AND t.kind='track' AND t.available
                     JOIN entities a ON a.id=t.parent_id AND a.kind='album' AND a.available
                     WHERE a.parent_id IS NOT NULL AND "
                }
            };
            sql.push(if played {
                " AND b.id IN ("
            } else {
                " AND b.id NOT IN ("
            })
            .push(songs)
            .push("p.play_count>0 AND p.account_id=")
            .push_bind(user)
            .push(")");
        }
    }

    /// The conditions of `apply_music` asked of one song `b` after the other, for
    /// a walk that ends early. `OFFSET 0` keeps PostgreSQL from reading all
    /// songs of a format first.
    pub fn apply_to_each_song(&self, sql: &mut QueryBuilder<Postgres>, user: Uuid, libs: &[Uuid]) {
        if !self.audio_codec.is_empty() {
            sql.push(
                " AND EXISTS(SELECT FROM entity_facets v WHERE v.facet='codec' AND v.entity_id=b.id AND v.codec=ANY(",
            )
            .push_bind(self.audio_codec.clone())
            .push(") OFFSET 0)");
        }
        if let Some(played) = self.played {
            sql.push(if played { " AND " } else { " AND NOT " })
                .push(
                    "EXISTS(SELECT FROM account_items p
                      WHERE p.position_unit IS NOT NULL AND p.entity_id=b.id AND p.play_count>0 AND p.account_id=",
                )
                .push_bind(user)
                .push(" OFFSET 0)");
        }
        if !self.year.is_empty()
            || !self.decade.is_empty()
            || self.year_from.is_some()
            || self.year_to.is_some()
        {
            // The album is `b` in here, as `years` wants it.
            sql.push(
                " AND EXISTS(SELECT FROM (SELECT b.parent_id AS id) song
                    JOIN entities b ON b.id=song.id AND b.kind='album' AND b.available
                      AND b.library_id=ANY(",
            )
            .push_bind(libs)
            .push(") WHERE true");
            self.years(sql);
            sql.push(" OFFSET 0)");
        }
        if !self.genre.is_empty() {
            song_has_genre(sql, &self.genre, true);
        }
    }

    /// Adds ` OR` conditions that are true when fewer than `limit` items have the
    /// genre or the format. Gives whether there was one to add.
    pub fn push_few(&self, sql: &mut QueryBuilder<Postgres>, limit: i64) -> bool {
        if !self.audio_codec.is_empty() {
            sql.push(" OR (SELECT count(*) FROM (SELECT FROM entity_facets WHERE facet='codec' AND codec=ANY(")
                .push_bind(self.audio_codec.clone())
                .push(") LIMIT ")
                .push_bind(limit)
                .push(") few)<")
                .push_bind(limit);
        }
        if !self.genre.is_empty() {
            sql.push(" OR (SELECT count(*) FROM (");
            tagged(sql, &self.genre);
            sql.push(" LIMIT ")
                .push_bind(limit)
                .push(") few)<")
                .push_bind(limit);
        }
        !(self.audio_codec.is_empty() && self.genre.is_empty())
    }

    /// Whether the years asked for are at most twenty or so.
    fn few_years(&self) -> bool {
        !self.year.is_empty()
            || (1..=2).contains(&self.decade.len())
            || matches!((self.year_from,self.year_to),(Some(from),Some(to)) if to-from<20)
    }

    fn years(&self, sql: &mut QueryBuilder<Postgres>) {
        let numbers = |values: &[String]| -> Vec<i32> {
            values.iter().filter_map(|v| v.parse().ok()).collect()
        };
        for (asked, values) in [
            (&self.year, numbers(&self.year)),
            (&self.decade, decade_years(&numbers(&self.decade))),
        ] {
            if !asked.is_empty() {
                sql.push(" AND ")
                    .push(YEAR)
                    .push("=ANY(")
                    .push_bind(values)
                    .push(")");
            }
        }
        for (comparison, year) in [(">=", self.year_from), ("<=", self.year_to)] {
            if let Some(year) = year {
                sql.push(" AND ")
                    .push(YEAR)
                    .push(comparison)
                    .push_bind(year);
            }
        }
    }

    pub fn needs_history(&self) -> bool {
        !self.watched.is_empty()
    }

    pub fn needs_certification(&self) -> bool {
        !self.content_rating.is_empty()
    }

    /// Whether any field reads the streams of a title's files.
    pub fn needs_streams(&self) -> bool {
        [
            &self.resolution,
            &self.hdr,
            &self.video_codec,
            &self.audio_codec,
            &self.audio_language,
            &self.subtitle_language,
        ]
        .iter()
        .any(|list| !list.is_empty())
    }

    /// The marks of `entities` that this filter reads.
    fn flags(&self) -> (Vec<&'static str>, bool) {
        let mut picture = Vec::new();
        if self.hdr.iter().any(|v| v == "dolby_vision" || v == "hdr") {
            picture.push("dolby_vision");
        }
        if self.hdr.iter().any(|v| v == "hdr10_plus") {
            picture.push("hdr10_plus");
        }
        (picture, self.audio_codec.iter().any(|v| v == "atmos"))
    }

    /// The titles whose streams satisfy every stream field. Each field can be
    /// met by a different file, such as another version or episode.
    pub fn stream_matches(
        &self,
        sql: &mut QueryBuilder<Postgres>,
        libs: &[Uuid],
        kinds: &[&str],
        copies: &copies::Copies,
    ) {
        title_files(sql, libs, kinds, copies);
        self.stream_cte(sql, "stream_matches");
    }

    /// `stream_matches` under another name, after one `title_files`.
    pub(super) fn stream_cte(&self, sql: &mut QueryBuilder<Postgres>, name: &str) {
        // Read only the stream kinds that a field asks about.
        let read: Vec<&str> = [
            (
                "video",
                !(self.resolution.is_empty() && self.hdr.is_empty() && self.video_codec.is_empty()),
            ),
            (
                "audio",
                !(self.audio_codec.is_empty() && self.audio_language.is_empty()),
            ),
            ("subtitle", !self.subtitle_language.is_empty()),
        ]
        .into_iter()
        .filter_map(|(kind, needed)| needed.then_some(kind))
        .collect();
        sql.push(name)
            .push(
                " AS MATERIALIZED (
                SELECT t.title AS id FROM title_files t
                JOIN file_streams s ON s.file_id=t.file_id AND s.kind=ANY(",
            )
            .push_bind(read)
            .push(") GROUP BY t.title HAVING true");
        if !self.resolution.is_empty() {
            sql.push(" AND bool_or(s.kind='video' AND s.source='embedded' AND (")
                .push(RESOLUTION)
                .push(")=ANY(")
                .push_bind(self.resolution.clone())
                .push(") AND ")
                .push(not_picture())
                .push(")");
        }
        if !self.video_codec.is_empty() {
            sql.push(" AND bool_or(s.kind='video' AND s.source='embedded' AND s.codec=ANY(")
                .push_bind(self.video_codec.clone())
                .push(") AND ")
                .push(not_picture())
                .push(")");
        }
        let (picture, atmos) = self.flags();
        if !self.hdr.is_empty() {
            sql.push(" AND (false");
            for value in &self.hdr {
                let condition = match value.as_str() {
                    "hdr" => "s.hdr".to_owned(),
                    "hdr10" => "s.color_transfer='smpte2084'".to_owned(),
                    "hlg" => "s.color_transfer='arib-std-b67'".to_owned(),
                    "sdr" => format!(
                        "NOT s.hdr AND s.width IS NOT NULL AND s.codec NOT IN {PICTURES}
                         AND NOT {DOLBY_VISION_STREAM}"
                    ),
                    _ => continue,
                };
                sql.push(" OR bool_or(s.kind='video' AND s.source='embedded' AND ")
                    .push(condition)
                    .push(")");
            }
            if !picture.is_empty() {
                sql.push(" OR EXISTS (SELECT FROM entities e WHERE e.id=t.title AND (")
                    .push(picture.join(" OR "))
                    .push("))");
            }
            sql.push(")");
        }
        if !self.audio_codec.is_empty() {
            sql.push(" AND (bool_or(s.kind='audio' AND s.source='embedded' AND ")
                .push(AUDIO_CODEC)
                .push("=ANY(")
                .push_bind(self.audio_codec.clone())
                .push("))");
            for (id, pattern) in DTS_PROFILES {
                if self.audio_codec.iter().any(|v| v == id) {
                    sql.push(" OR bool_or(s.kind='audio' AND s.codec='dts' AND ")
                        .push(dts_profile(pattern))
                        .push(")");
                }
            }
            if atmos {
                sql.push(" OR EXISTS (SELECT FROM entities e WHERE e.id=t.title AND e.atmos)");
            }
            sql.push(")");
        }
        for (kind, codes) in [
            ("audio", &self.audio_language),
            ("subtitle", &self.subtitle_language),
        ] {
            if codes.is_empty() {
                continue;
            }
            sql.push(" AND bool_or(s.kind=")
                .push_bind(kind)
                .push(" AND ")
                .push(LANGUAGE_KEY)
                .push("=ANY(")
                .push_bind(spellings(codes))
                .push("))");
        }
        sql.push("), ");
    }

    /// The conditions on a title row `b`, after `stream_matches`.
    pub fn apply(&self, sql: &mut QueryBuilder<Postgres>) {
        self.apply_with(sql, "stream_matches");
    }

    /// `apply` for films and shows, after `live` with the same `stale`.
    pub fn apply_kept(&self, sql: &mut QueryBuilder<Postgres>, stale: &[Uuid]) {
        for (field, values) in [
            ("resolution", self.resolution.clone()),
            ("hdr", self.hdr.clone()),
            ("video_codec", self.video_codec.clone()),
            ("audio_codec", self.audio_codec.clone()),
            ("audio_language", spellings(&self.audio_language)),
            ("subtitle_language", spellings(&self.subtitle_language)),
        ] {
            if values.is_empty() {
                continue;
            }
            let ask = |sql: &mut QueryBuilder<Postgres>, table: &str| {
                sql.push("EXISTS(SELECT FROM ")
                    .push(table)
                    .push("=b.id AND k.field=")
                    .push_bind(field)
                    .push(" AND k.value=ANY(")
                    .push_bind(values.clone())
                    .push("))");
            };
            sql.push(" AND ");
            if stale.is_empty() {
                ask(
                    sql,
                    "entity_facets k WHERE k.facet='stream' AND k.entity_id",
                );
            } else {
                sql.push("CASE WHEN b.id IN (SELECT unnest(")
                    .push_bind(stale.to_vec())
                    .push(")) THEN ");
                ask(sql, "live k WHERE k.title");
                sql.push(" ELSE ");
                ask(
                    sql,
                    "entity_facets k WHERE k.facet='stream' AND k.entity_id",
                );
                sql.push(" END");
            }
        }
        self.apply_facts(sql);
    }

    /// `apply` with the stream CTE of another name.
    pub(super) fn apply_with(&self, sql: &mut QueryBuilder<Postgres>, streams: &str) {
        if self.needs_streams() {
            sql.push(" AND b.id IN (SELECT id FROM ")
                .push(streams)
                .push(")");
        }
        self.apply_facts(sql);
    }

    /// The fields that do not read streams.
    fn apply_facts(&self, sql: &mut QueryBuilder<Postgres>) {
        for (key, values) in [
            ("genre", &self.genre),
            ("country", &self.country),
            ("studio", &self.studio),
            ("network", &self.network),
        ] {
            if !values.is_empty() {
                sql.push(
                    " AND EXISTS(SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=b.id AND d.key=",
                )
                .push_bind(key)
                .push(" AND d.value=ANY(")
                .push_bind(values.clone())
                .push("))");
            }
        }
        self.years(sql);
        if let Some(rating) = self.min_rating {
            sql.push(" AND b.rating>=").push_bind(f32::from(rating));
        }
        if let Some(minutes) = self.max_minutes {
            sql.push(" AND (b.kind='series' OR b.duration_ms<=")
                .push_bind(i64::from(minutes) * 60_000)
                .push(")");
        }
        if !self.content_rating.is_empty() {
            sql.push(" AND certification.value=ANY(")
                .push_bind(self.content_rating.clone())
                .push(")");
        }
        if !self.collection.is_empty() {
            sql.push(
                " AND EXISTS(SELECT FROM list_items m JOIN lists l ON m.origin='saved' AND l.origin='saved' AND l.id=m.list_id
                    WHERE m.entity_id=b.id AND l.type='collection' AND ",
            )
            .push(COLLECTION_KEY)
            .push("=ANY(")
            .push_bind(self.collection.clone())
            .push("))");
        }
        if !self.status.is_empty() {
            sql.push(" AND EXISTS(SELECT FROM entity_specs t WHERE t.kind='series' AND t.id=b.id AND t.status=ANY(")
                .push_bind(self.status.clone())
                .push("))");
        }
        for (role, people) in [
            (CreditRole::Director, &self.director),
            (CreditRole::Actor, &self.actor),
            (CreditRole::Writer, &self.writer),
            (CreditRole::Producer, &self.producer),
        ] {
            if !people.is_empty() {
                sql.push(
                    " AND EXISTS(SELECT FROM item_credits c WHERE c.credit_type='person' AND c.entity_id=b.id AND c.person_id=ANY(",
                )
                .push_bind(people.clone())
                .push(") AND ")
                .push(CREDIT_ROLE)
                .push("=")
                .push_bind(role.id())
                .push(")");
            }
        }
        if !self.watched.is_empty() {
            sql.push(" AND (false");
            for value in &self.watched {
                if let Some((_, condition)) = QUICK_FILTERS.iter().find(|(id, _)| id == value) {
                    sql.push(" OR (").push(*condition).push(")");
                }
            }
            sql.push(")");
        }
    }
}

/// Let several processes count a long list. PostgreSQL expects them to cost more
/// than they do, and reads some hundred thousand songs alone.
pub async fn together(tx: &mut sqlx::Transaction<'_, Postgres>) -> sqlx::Result<()> {
    for setting in [
        "SET LOCAL parallel_setup_cost = 10",
        "SET LOCAL parallel_tuple_cost = 0.001",
    ] {
        sqlx::query(setting).execute(&mut **tx).await?;
    }
    Ok(())
}

/// Stream filters and their counts join every stream in scope. Compiling such a
/// query costs more than running it, and the default sort memory spills to disk.
pub async fn transaction(pool: &PgPool) -> sqlx::Result<sqlx::Transaction<'_, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL jit = off").execute(&mut *tx).await?;
    sqlx::query("SET LOCAL work_mem = '64MB'")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Each scoped title with its playable files. A series has those of its episodes.
fn title_files(
    sql: &mut QueryBuilder<Postgres>,
    libs: &[Uuid],
    kinds: &[&str],
    copies: &copies::Copies,
) {
    // `history` already has a `roots` CTE.
    sql.push("scoped AS MATERIALIZED (SELECT b.id,b.kind FROM entities b");
    scope(sql, libs, kinds, copies);
    sql.push("), ");
    scoped_files(sql);
}

/// The playable files of the titles in a CTE `scoped` of `id` and `kind`.
pub(super) fn scoped_files(sql: &mut QueryBuilder<Postgres>) {
    sql.push(title_streams::FILES).push(", ");
}

/// Whether `title_streams` knows all titles of these kinds.
pub fn kept(kinds: &[&str]) -> bool {
    kinds
        .iter()
        .all(|kind| matches!(*kind, "movie" | "tv" | "anime" | "music_video"))
}

/// The CTE `live`: the streams of the titles that `title_streams` may be wrong
/// about. Without such titles it is not needed.
pub fn live(
    sql: &mut QueryBuilder<Postgres>,
    libs: &[Uuid],
    kinds: &[&str],
    copies: &copies::Copies,
    stale: &[Uuid],
) {
    if stale.is_empty() {
        return;
    }
    sql.push("scoped AS MATERIALIZED (SELECT b.id,b.kind FROM entities b");
    scope(sql, libs, kinds, copies);
    sql.push(" AND b.id=ANY(")
        .push_bind(stale.to_vec())
        .push(")), ")
        .push(title_streams::live())
        .push(", ");
}

/// The label of an audio codec in `column`.
pub(super) fn audio_codec_label(column: &str) -> String {
    let names: String = AUDIO_CODECS
        .iter()
        .map(|(id, label)| format!(" WHEN '{id}' THEN '{label}'"))
        .collect();
    format!("CASE {column}{names} ELSE {column} END")
}

/// Fields whose values come from the streams of a title's files.
pub(super) fn stream_field(field: FacetField) -> bool {
    matches!(
        field,
        FacetField::Resolution
            | FacetField::Hdr
            | FacetField::VideoCodec
            | FacetField::AudioCodec
            | FacetField::AudioLanguage
            | FacetField::SubtitleLanguage
    )
}

pub(super) async fn stream_facets(
    pool: &PgPool,
    libs: &[Uuid],
    kinds: &[&str],
    field: FacetField,
    f: &Browse,
) -> Result<FacetPage, ApiError> {
    if !kept(kinds) {
        return Err(invalid());
    }
    let limit = f.limit.unwrap_or(60).clamp(1, 100);
    let language = matches!(
        field,
        FacetField::AudioLanguage | FacetField::SubtitleLanguage
    );
    let name = match field {
        FacetField::Resolution => "resolution",
        FacetField::Hdr => "hdr",
        FacetField::VideoCodec => "video_codec",
        FacetField::AudioCodec => "audio_codec",
        FacetField::AudioLanguage => "audio_language",
        FacetField::SubtitleLanguage => "subtitle_language",
        _ => return Err(invalid()),
    };
    let stale = title_streams::stale(pool).await?;
    let mut sql = QueryBuilder::new("WITH ");
    live(&mut sql, libs, kinds, &f.copies, &stale);
    sql.push(
        "found AS (SELECT k.entity_id AS title,k.value AS id FROM entities b
             JOIN entity_facets k ON k.facet='stream' AND k.entity_id=b.id AND k.field=",
    )
    .push_bind(name);
    scope(&mut sql, libs, kinds, &f.copies);
    if !stale.is_empty() {
        sql.push(" AND b.id NOT IN (SELECT unnest(")
            .push_bind(stale)
            .push(")) UNION ALL SELECT title,value FROM live WHERE field=")
            .push_bind(name);
    }
    let (ids, labels): (Vec<String>, Vec<String>) = match field {
        FacetField::Resolution => names(RESOLUTIONS),
        FacetField::Hdr => names(HDR),
        FacetField::VideoCodec => names(VIDEO_CODECS),
        FacetField::AudioCodec => names(AUDIO_CODECS),
        _ => LANGUAGES
            .iter()
            .map(|(code, label, _)| ((*code).to_owned(), (*label).to_owned()))
            .unzip(),
    };
    sql.push("), ");
    if language {
        // Count a title once when its files spell one language in two ways.
        let (spelling, code): (Vec<String>, Vec<String>) = LANGUAGES
            .iter()
            .flat_map(|(code, label, aliases)| {
                aliases
                    .iter()
                    .map(|alias| (*alias).to_owned())
                    .chain([label.to_ascii_lowercase()])
                    .map(|spelling| (spelling, (*code).to_owned()))
            })
            .unzip();
        sql.push("coded AS (SELECT found.title,coalesce(a.code,found.id) AS id FROM found LEFT JOIN unnest(")
            .push_bind(spelling)
            .push("::text[],")
            .push_bind(code)
            .push("::text[]) AS a(spelling,code) ON a.spelling=found.id
                 WHERE found.id NOT IN ('','und','zxx','mul','mis')), ");
    } else {
        sql.push("coded AS (SELECT title,id FROM found), ");
    }
    let (copies, shown) = f.copies.pairs();
    sql.push(
        "counted AS (SELECT id,count(DISTINCT coalesce(copy.shown,title)) AS count FROM coded
         LEFT JOIN unnest(",
    )
    .push_bind(copies)
    .push("::uuid[],")
    .push_bind(shown)
    .push(
        "::uuid[]) AS copy(source,shown) ON copy.source=coded.title
         WHERE id IS NOT NULL GROUP BY id)
         SELECT counted.id,coalesce(n.label,counted.id) AS label,counted.count FROM counted
         LEFT JOIN unnest(",
    )
    .push_bind(ids.clone())
    .push("::text[],")
    .push_bind(labels)
    .push("::text[]) AS n(id,label) ON n.id=counted.id");
    if !f.q.trim().is_empty() {
        sql.push(" WHERE strpos(");
        fold_sql(&mut sql, "coalesce(n.label,counted.id)");
        sql.push(",heya_search_fold(").push_bind(&f.q).push("))>0");
    }
    sql.push(" ORDER BY ");
    if matches!(field, FacetField::Resolution) {
        sql.push("array_position(")
            .push_bind(ids)
            .push("::text[],counted.id),");
    }
    fold_sql(&mut sql, "coalesce(n.label,counted.id)");
    sql.push(" COLLATE \"C\",counted.id LIMIT ")
        .push_bind(i64::from(limit + 1))
        .push(" OFFSET ")
        .push_bind(i64::from(f.offset));
    let mut tx = transaction(pool).await?;
    if language {
        // The shared facet table makes PostgreSQL expect very few languages.
        // Hash the spellings once instead of searching every alias for each stream.
        sqlx::query("SET LOCAL enable_nestloop = off")
            .execute(&mut *tx)
            .await?;
    }
    let mut values: Vec<FacetValue> = sql.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let next_offset = (values.len() > limit as usize).then_some(f.offset + limit);
    values.truncate(limit as usize);
    Ok(FacetPage {
        values,
        next_offset,
        ..FacetPage::default()
    })
}

fn names(table: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
    table
        .iter()
        .map(|(id, label)| ((*id).to_owned(), (*label).to_owned()))
        .unzip()
}
