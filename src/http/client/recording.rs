//! Recording credits and release tags for the source selected for playback.
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize, JsonSchema)]
pub(super) struct RecordingInfo {
    artists: Vec<String>,
    album_artists: Vec<String>,
    performers: Vec<String>,
    composers: Vec<String>,
    lyricists: Vec<String>,
    labels: Vec<String>,
    genres: Vec<String>,
    isrcs: Vec<String>,
    release_date: Option<String>,
    original_date: Option<String>,
    country: Option<String>,
    catalog_number: Option<String>,
    barcode: Option<String>,
    copyright: Option<String>,
    bpm: Option<f64>,
    musical_key: Option<String>,
}

pub(super) fn values(field: &Value) -> Vec<String> {
    let mut result = Vec::<String>::new();
    for value in field.as_array().into_iter().flatten().take(32) {
        let Some(value) = value.as_str().map(str::trim) else {
            continue;
        };
        if !value.is_empty()
            && value.len() <= 512
            && !result.iter().any(|s| s.eq_ignore_ascii_case(value))
        {
            result.push(value.to_owned());
        }
    }
    result
}

/// Normalize the same codes used for album matching. Some taggers also
/// put video URLs or unrelated identifiers in this field.
pub(super) fn add_isrc(codes: &mut Vec<String>, value: &str) {
    let code = value.replace(['-', ' '], "").to_ascii_uppercase();
    let bytes = code.as_bytes();
    if bytes.len() == 12
        && bytes[..2].iter().all(u8::is_ascii_alphabetic)
        && bytes[2..5].iter().all(u8::is_ascii_alphanumeric)
        && bytes[5..].iter().all(u8::is_ascii_digit)
        && !codes.contains(&code)
    {
        codes.push(code);
    }
}

impl RecordingInfo {
    pub(super) fn new(probe: &Value, record: &Value) -> Self {
        let tags = &probe["music"]["tags"];
        let tag = |key: &str| values(&tags[key]).into_iter().next();
        let mut isrcs = Vec::new();
        for code in values(&tags["isrc"])
            .into_iter()
            .chain(values(&record["detail"]["data"]["isrcs"]))
        {
            add_isrc(&mut isrcs, &code);
        }
        let mut labels = values(&tags["label"]);
        if labels.is_empty() {
            labels = values(&tags["publisher"]);
        }
        Self {
            artists: values(&tags["artist"]),
            album_artists: values(&tags["albumartist"]),
            performers: values(&tags["performer"]),
            composers: values(&tags["composer"]),
            lyricists: values(&tags["lyricist"]),
            labels,
            genres: values(&tags["genre"]),
            isrcs,
            release_date: tag("date"),
            original_date: tag("originaldate").or_else(|| tag("originalyear")),
            country: tag("releasecountry"),
            catalog_number: tag("catalognumber"),
            barcode: tag("barcode"),
            copyright: tag("copyright"),
            bpm: tag("bpm")
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0),
            musical_key: tag("initialkey"),
        }
    }
}
