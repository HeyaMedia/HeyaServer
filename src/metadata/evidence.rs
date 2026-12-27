//! Reconstruct matching input from local catalog evidence.
mod attached;
use super::writer::{NFO_ORDINAL, clean};
pub(crate) use attached::performer;
use heya_metadata_client::api::{
    ALBUM_TRACKS, BookDetails, BookFormat, BookIdentifiers, Claims, Detail, Discovery, Hints, Hit,
    StoreClue,
};
use sqlx::PgConnection;
use std::collections::BTreeSet;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Local {
    kind: String,
    title: String,
    year: Option<i32>,
    duration_ms: Option<i64>,
    artist: Option<String>,
    anime: bool,
    series_id: Option<Uuid>,
    season: Option<i32>,
    episode: Option<i32>,
    season_order: Option<String>,
}

/// Kept in `last_error` while an item is looked up without its tagged store ID.
pub(super) const STORE_ID_GONE: &str = "store_id_gone";

pub(super) fn detail_kind(detail: &Detail) -> &'static str {
    match detail {
        Detail::Movie(_) => "movie",
        Detail::Tv(_) => "tv",
        Detail::Anime(_) => "anime",
        Detail::Season(_) => "season",
        Detail::AnimeSeason(_) => "anime_season",
        Detail::Episode(_) => "episode",
        Detail::AnimeEpisode(_) => "anime_episode",
        Detail::Artist(_) => "artist",
        Detail::Release(_) => "release",
        Detail::ReleaseGroup(_) => "release_group",
        Detail::Recording(_) => "recording",
        Detail::Book(_) => "book",
        Detail::Audiobook(_) => "audiobook",
        Detail::Person(_) => "person",
        Detail::Collection => "collection",
        Detail::Work(_) => "work",
    }
}

/// AniDB can identify just one part of a series. Keep that evidence on disk,
/// but use series-level IDs for both the scanner intent and the worker lookup.
pub(crate) fn scope_series_ids(kind: &str, ids: &mut Claims) {
    if kind == "anime"
        && ["tmdb", "tvdb", "tvmaze"]
            .iter()
            .any(|key| ids.contains_key(*key))
    {
        ids.remove("anidb");
    }
}

/// A MusicBrainz ID from a tag. Some download tools write a store's number in
/// the form of one, with each of the first four groups one repeated digit. No
/// real ID looks so. The version says nothing: old IDs have others. The SQL
/// function `tag_mbid` is the same rule.
pub(crate) fn tag_mbid(value: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(value).ok()?;
    let text = id.simple().to_string();
    let padded = [0..8, 8..12, 12..16, 16..20].into_iter().all(|group| {
        let digits = &text.as_bytes()[group];
        digits.iter().all(|digit| *digit == digits[0])
    });
    (!padded).then_some(id)
}

pub(crate) fn usable_claim(key: &str, value: &str) -> bool {
    !matches!(key, "musicbrainz" | "musicbrainz_release") || tag_mbid(value).is_some()
}

pub(super) async fn local_details(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Claims> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT ON (key) key,value FROM entities_details
         WHERE entity_id=$1 AND ordinal<$2 ORDER BY key,ordinal",
    )
    .bind(id)
    // NFO text is a display fallback, not evidence about identity.
    .bind(NFO_ORDINAL)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(key, value)| usable_claim(key, value))
        .collect())
}

/// Whether MusicBrainz can have issued this ID. Some download tools write a
/// store's number in the form of one, as in
/// "bbbbbbbb-bbbb-bbbb-bbbb-bbbbb5965558" for a Deezer album. A public tool
/// does this, so any library can hold such files. Title and length must still
/// agree with the record.
fn issued(id: &str) -> bool {
    Uuid::parse_str(id.trim()).is_ok_and(|id| (1..=8).contains(&id.get_version_num()))
}

/// The number in such an ID: the whole of it is one letter but for the digits
/// at its end. An album carries "b" or, for its release, "d", and a song "e".
fn store_number(value: &str, letter: char) -> Option<u64> {
    let value = value.trim().to_ascii_lowercase();
    let start = [8, 4, 4, 4]
        .map(|n| letter.to_string().repeat(n) + "-")
        .concat();
    let digits = value.strip_prefix(&start)?.trim_start_matches(letter);
    (value.len() == 36 && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())?
        .filter(|n| *n > 0)
}

/// The one barcode that an album's files name.
pub(super) async fn barcode(conn: &mut PgConnection, album: Uuid) -> sqlx::Result<Option<String>> {
    let tags: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT d.value FROM entities t JOIN entity_files f ON f.entity_id=t.id
         JOIN library_files_details d ON d.file_id=f.file_id AND d.key='probe_music_tag_barcode'
         WHERE t.parent_id=$1 AND t.kind='track' AND t.available LIMIT 50",
    )
    .bind(album)
    .fetch_all(conn)
    .await?;
    let mut codes: Vec<String> = tags.iter().filter_map(|tag| gtin(tag)).collect();
    // One code is written with and without its leading zeros.
    codes.sort_by(|a, b| a.trim_start_matches('0').cmp(b.trim_start_matches('0')));
    codes.dedup_by(|a, b| a.trim_start_matches('0') == b.trim_start_matches('0'));
    Ok(match codes.len() {
        1 => codes.pop(),
        _ => None,
    })
}

/// The digits of a tag that is a barcode, with the right length and check digit.
fn gtin(tag: &str) -> Option<String> {
    let code: String = tag.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
    if !matches!(code.len(), 8 | 12 | 13 | 14) || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sum: u32 = code
        .bytes()
        .rev()
        .enumerate()
        .map(|(i, b)| u32::from(b - b'0') * if i % 2 == 0 { 1 } else { 3 })
        .sum();
    (sum.is_multiple_of(10) && code.bytes().any(|b| b != b'0')).then_some(code)
}

/// What the metadata service may check a store's records with: the lengths of
/// an album's songs and the store number in the tags. Only an unmatched album
/// or song sends them, so a matched one is never asked about again.
async fn store_hints(
    conn: &mut PgConnection,
    id: Uuid,
    kind: &str,
    ids: &Claims,
    hints: &mut Hints,
) -> sqlx::Result<()> {
    if !matches!(kind, "release_group" | "recording") {
        return Ok(());
    }
    let matched: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_metadata WHERE entity_id=$1
           AND (match_state='ready' OR provider_entity_key IS NOT NULL))",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if matched {
        return Ok(());
    }
    let album = kind == "release_group";
    if album && ids.is_empty() {
        hints.barcode = barcode(conn, id).await?;
    }
    if album {
        let lengths: Vec<Option<i64>> = sqlx::query_scalar(
            "SELECT duration_ms FROM entities WHERE parent_id=$1 AND kind='track' AND available",
        )
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;
        if lengths.len() <= ALBUM_TRACKS {
            hints.track_seconds = lengths
                .into_iter()
                .flatten()
                .filter_map(|ms| u32::try_from((ms + 500) / 1000).ok())
                .filter(|seconds| *seconds > 0)
                .collect();
        }
    }
    // With another ID, no store is searched.
    let measured = if album {
        !hints.track_seconds.is_empty()
    } else {
        hints.duration_ms.is_some()
    };
    if !ids.is_empty() || !measured {
        return Ok(());
    }
    // The numbers are no IDs, so only the tags of the files hold them.
    let tags: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT substr(d.key,29),d.value FROM entity_files x
         JOIN library_files_details d ON d.file_id=x.file_id
         WHERE x.entity_id=ANY(ARRAY(SELECT id FROM entities WHERE parent_id=$1)||$1::uuid)
           AND d.key IN ('probe_music_tag_musicbrainz_releasegroupid',
             'probe_music_tag_musicbrainz_albumid','probe_music_tag_musicbrainz_trackid')",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    // Files that name two numbers name none.
    let number = |tag: &str, letter| {
        let numbers: BTreeSet<u64> = tags
            .iter()
            .filter(|(key, _)| key == tag)
            .filter_map(|(_, value)| store_number(value, letter))
            .collect();
        numbers.first().copied().filter(|_| numbers.len() == 1)
    };
    let found = if album {
        match (number("releasegroupid", 'b'), number("albumid", 'd')) {
            (Some(a), Some(b)) if a != b => None,
            (a, b) => a.or(b),
        }
    } else {
        let (deezer, isrc) = song_numbers(conn, id).await?;
        hints.isrc = isrc;
        match (number("trackid", 'e'), deezer) {
            (Some(a), Some(b)) if a != b => None,
            (a, b) => a.or(b),
        }
    };
    hints.clue = found.map(|deezer| StoreClue { deezer });
    Ok(())
}

/// The one Deezer number and the one ISRC that a song's files name.
async fn song_numbers(
    conn: &mut PgConnection,
    song: Uuid,
) -> sqlx::Result<(Option<u64>, Option<String>)> {
    let tags: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT d.key,d.value FROM entity_files f
         JOIN library_files_details d ON d.file_id=f.file_id
          AND d.key IN ('probe_music_tag_deezer_track_id','probe_music_tag_isrc')
         WHERE f.entity_id=$1 LIMIT 50",
    )
    .bind(song)
    .fetch_all(conn)
    .await?;
    let mut numbers = Vec::new();
    let mut codes = Vec::new();
    for (key, value) in &tags {
        if key == "probe_music_tag_isrc" {
            codes.extend(value.split([';', '/', ',']).filter_map(isrc));
        } else {
            numbers.extend(value.trim().parse::<u64>().ok().filter(|n| *n > 0));
        }
    }
    let number = numbers.first().copied();
    let code = codes.first().cloned();
    Ok((
        number.filter(|first| numbers.iter().all(|n| n == first)),
        code.filter(|first| codes.iter().all(|c| c == first)),
    ))
}

/// A tag in the form of an ISRC: country, owner, then seven digits.
fn isrc(tag: &str) -> Option<String> {
    let code: String = tag
        .chars()
        .filter(|c| !matches!(c, ' ' | '-'))
        .collect::<String>()
        .to_ascii_uppercase();
    let bytes = code.as_bytes();
    (bytes.len() == 12
        && bytes[..2].iter().all(u8::is_ascii_uppercase)
        && bytes[2..5].iter().all(u8::is_ascii_alphanumeric)
        && bytes[5..].iter().all(u8::is_ascii_digit))
    .then_some(code)
}

/// The names of MusicBrainz's special artist "Various Artists", one in each of
/// its languages, and spellings that files have. Its other aliases also name
/// series and stations, which must not mean every artist.
pub(super) const EVERYONE: [&str; 38] = [
    "Various",
    "VA",
    "Various Artist",
    "Various Artists",
    "Verschiedene Interpreten",
    "Artisti vari",
    "مختلف الفنانين",
    "розныя выканаўцы",
    "Различни изпълнители",
    "diversos artistes",
    "Různí interpreti",
    "Artistiaid Amrywiol",
    "Diverse kunstnere",
    "Diverse Interpreten",
    "Διάφοροι Καλλιτέχνες",
    "Pluraj artistoj",
    "Varios artistas",
    "Erinevad esitajad",
    "Hainbat artista",
    "هنرمندان مختلف",
    "Eri esittäjiä",
    "Multi‐interprètes",
    "אמנים שונים",
    "ヴァリアス・アーティスト",
    "여러 아티스트",
    "Įvairūs atlikėjai",
    "Разни изведувачи",
    "Diverse Artister",
    "Diverse Artiesten",
    "Różni wykonawcy",
    "Vários artistas",
    "Разные артисты",
    "Blandade artister",
    "รวมศิลปิน",
    "Різні виконавці",
    "Nhiều ca sĩ",
    "群星",
    "Various Artitsts",
];

/// Whether a folder or tag means a compilation of several artists.
pub(crate) fn everyone(name: &str) -> bool {
    let name = name_key(name);
    EVERYONE.iter().any(|one| name_key(one) == name)
}

pub(crate) fn name_key(title: &str) -> String {
    title
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// An album title without its guest. Sources name guests in the credit.
/// Whether two titles name the same volume of a series, as "Dance 20" and
/// "Dance, Vol. 20" do. Its songs still have to prove it.
pub(super) fn same_volume(a: &str, b: &str) -> bool {
    let words = |title: &str| -> Vec<String> {
        title
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !matches!(*word, "" | "vol" | "volume" | "the"))
            .map(|word| match word.trim_start_matches('0') {
                "" => word.to_owned(),
                bare => bare.to_owned(),
            })
            .collect()
    };
    let (a, b) = (words(a), words(b));
    !a.is_empty() && a == b
}

fn album_key(title: &str) -> String {
    let lower = title.to_lowercase();
    let guest = [
        "(feat", "[feat", "(ft.", "[ft.", "(with ", " feat. ", " ft. ",
    ]
    .iter()
    .filter_map(|marker| lower.find(marker))
    .min();
    let Some(at) = guest else {
        return name_key(&lower);
    };
    // A remix or edition note after the guest still names another release.
    let rest = &lower[at..];
    let tail = if rest.starts_with(['(', '[']) {
        rest.find([')', ']']).map_or("", |end| &rest[end + 1..])
    } else {
        [" (", " [", " - "]
            .iter()
            .filter_map(|marker| rest.find(marker))
            .min()
            .map_or("", |start| &rest[start..])
    };
    name_key(&format!("{}{tail}", &lower[..at]))
}

/// The text before the source tag that ends a rip's title: "X WEB", "X [CDM]"
/// or "X-Promo CDS". Brackets mark a tag in any spelling. Without them only
/// capitals do. Release groups name their files so, wherever they are kept.
/// The songs still have to prove the shorter title.
fn cut_tag(title: &str) -> Option<&str> {
    let title = title.trim();
    if let Some(inner) = title.strip_suffix([')', ']'])
        && let Some((head, tag)) = inner.rsplit_once(['(', '['])
    {
        return source_tag(&tag.trim().to_ascii_uppercase()).then(|| head.trim_end());
    }
    let (head, tag) = title.rsplit_once([' ', '-'])?;
    source_tag(tag).then(|| head.trim_end_matches([' ', '-']))
}

fn source_tag(tag: &str) -> bool {
    matches!(
        tag,
        "WEB" | "CDS" | "CDM" | "CDR" | "VLS" | "VINYL" | "PROMO CDS" | "PROMO CDM"
    )
}

/// Other readings of an album title that ends in the source tag of a rip:
/// "X EP WEB" reads "X EP" and then "X". A title can truly end in such a
/// word, so a caller tries the untouched title first.
pub(super) fn untagged(title: &str) -> Vec<&str> {
    let Some(head) = cut_tag(title).filter(|head| !head.is_empty()) else {
        return Vec::new();
    };
    let mut readings = vec![head];
    if let Some((short, last)) = head.rsplit_once([' ', '-'])
        && (last.eq_ignore_ascii_case("ep") || last.eq_ignore_ascii_case("promo"))
    {
        readings.push(short.trim_end_matches([' ', '-']));
    }
    readings
}

pub(super) fn year(date: Option<&str>) -> Option<i32> {
    date?.get(..4)?.parse().ok()
}

// Our artist is the whole credit or one of its names. A folder names one
// artist, and a joint album names its other artists too.
fn credited(ours: &str, credit: &str) -> bool {
    let ours = name_key(ours);
    if ours.is_empty() {
        return false;
    }
    let mut names = credit.to_lowercase();
    for separator in [
        ";",
        " & ",
        " and ",
        " x ",
        " × ",
        " + ",
        " vs. ",
        " vs ",
        " feat. ",
        " ft. ",
        " featuring ",
        " presents ",
        " pres. ",
        " / ",
    ] {
        names = names.replace(separator, ",");
    }
    name_key(credit) == ours || names.split(',').any(|name| name_key(name) == ours)
}

/// Whether our artist is one of the main names of a credit, not only a guest.
pub(super) fn leads(ours: &str, credit: &str) -> bool {
    let lower = credit.to_lowercase();
    let guest = [" feat. ", " ft. ", " featuring ", "(feat", "(ft."]
        .iter()
        .filter_map(|marker| lower.find(marker))
        .min();
    credited(ours, guest.map_or(lower.as_str(), |at| &lower[..at]))
}

/// A song title without the notes that name no other recording: "(feat. …)" and
/// "(Original Mix)". Returns the guests named in the notes too. None when the
/// title has no such note. Every other note names a version and stays.
pub(super) fn bare_song(title: &str) -> Option<(String, Vec<String>)> {
    let mut text = title.trim().to_owned();
    let mut guests = Vec::new();
    loop {
        let lower = text.to_ascii_lowercase();
        if let Some(head) = lower.strip_suffix(" - original mix") {
            text.truncate(head.len());
            continue;
        }
        let note = lower.match_indices(['(', '[']).find_map(|(at, open)| {
            let close = if open == "(" { ')' } else { ']' };
            let end = at + lower[at..].find(close)?;
            let inner = &lower[at + 1..end];
            let guest = ["feat. ", "feat ", "ft. ", "ft ", "featuring "]
                .iter()
                .find(|marker| inner.starts_with(*marker))
                .map(|marker| at + 1 + marker.len());
            (guest.is_some() || inner == "original mix").then_some((at, end, guest))
        });
        let Some((at, end, guest)) = note else {
            break;
        };
        if let Some(start) = guest {
            guests.push(text[start..end].trim().to_owned());
        }
        text.replace_range(at..=end, "");
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (text != title.trim() && !text.is_empty()).then_some((text, guests))
}

/// Readings of an album title, each of which its songs still have to prove: as
/// it is, without the source tag of a rip, without a catalog number and the
/// album's artist in front, and without notes in brackets.
pub(super) fn album_readings<'a>(title: &'a str, artist: &str) -> Vec<&'a str> {
    let mut readings = vec![title];
    readings.extend(untagged(title));
    readings.extend(after_number(title, artist));
    readings.extend(after_episode(title));
    let mut base = readings[readings.len() - 1];
    while let Some(bare) = unbracketed(base) {
        readings.push(bare);
        base = bare;
    }
    let mut seen = std::collections::BTreeSet::new();
    readings.retain(|reading| {
        let key = album_key(reading);
        !key.is_empty() && seen.insert(key)
    });
    readings
}

/// "ASOT123 Artist - Title" reads "Title", whatever the album's artist. ASOT is
/// the radio show A State of Trance, whose label numbers its releases so. The
/// artist tag of such a release is often spelled another way, or says who
/// compiled it.
fn after_episode(title: &str) -> Option<&str> {
    let (label, rest) = title.trim().split_at_checked(4)?;
    if !label.eq_ignore_ascii_case("asot") {
        return None;
    }
    let rest = rest.trim_start();
    let tail = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if tail.len() == rest.len() || !tail.starts_with(' ') {
        return None;
    }
    tail.split_once(" - ").map(|(_, title)| title.trim())
}

/// "ABC123 Artist - Title" reads "Title" when Artist is the album's artist.
/// Labels sell releases under their catalog number.
fn after_number<'a>(title: &'a str, artist: &str) -> Option<&'a str> {
    let title = title.trim();
    let rest = title.trim_start_matches(char::is_alphabetic);
    if rest.len() == title.len() {
        return None;
    }
    // "ABC123" and "ABC 123" are one number.
    let rest = rest.strip_prefix(' ').unwrap_or(rest);
    let tail = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if tail.len() == rest.len() || !tail.starts_with(' ') {
        return None;
    }
    let (credit, name) = tail.trim_start().split_once(" - ")?;
    leads(artist, credit).then(|| name.trim())
}

fn unbracketed(title: &str) -> Option<&str> {
    let inner = title.trim_end().strip_suffix([')', ']'])?;
    let (head, _) = inner.rsplit_once(['(', '['])?;
    Some(head.trim_end()).filter(|head| !head.is_empty())
}

pub(super) fn same_name(kind: &str, a: &str, b: &str) -> bool {
    if matches!(kind, "release_group" | "release") {
        album_key(a) == album_key(b)
    } else {
        name_key(a) == name_key(b)
    }
}

/// The only candidate with our title and year, and for an album our artist.
/// Two of them, or a missing year, need a person. Songs have their own rules.
pub(super) fn same_title(wanted: &Discovery, candidates: &[Hit]) -> Option<Uuid> {
    let album = matches!(wanted.kind.as_str(), "release_group" | "release");
    if !album && !matches!(wanted.kind.as_str(), "movie" | "tv" | "anime") {
        return None;
    }
    // Local IDs already had their chance. A different record would contradict them.
    let key = if album { album_key } else { name_key };
    let query = wanted.query.as_deref().filter(|_| wanted.ids.is_empty())?;
    let released = wanted.year?;
    let artist = wanted.hints.as_ref().and_then(|h| h.artist.as_deref());
    if album && artist.is_none() {
        return None;
    }
    let readings = if album { untagged(query) } else { Vec::new() };
    for title in std::iter::once(query).chain(readings).map(key) {
        if title.is_empty() {
            continue;
        }
        let mut same = candidates.iter().filter(|hit| {
            hit.kind == wanted.kind
                && key(&hit.title) == title
                && year(hit.date.as_deref()) == Some(released)
                && (!album
                    || artist
                        .zip(hit.artist.as_deref())
                        .is_some_and(|(ours, credit)| credited(ours, credit)))
        });
        if let Some(hit) = same.next() {
            return same.next().is_none().then_some(hit.id).flatten();
        }
    }
    // A hit carries the main title only. The lookup can know a film or series
    // by an alias, which the record of its only candidate then has to show.
    match candidates {
        [hit]
            if !album
                && hit.kind == wanted.kind
                && hit.candidate.is_none()
                && year(hit.date.as_deref()) == Some(released) =>
        {
            hit.id
        }
        _ => None,
    }
}

/// What the local item would be searched with.
pub(crate) async fn load_local(
    conn: &mut PgConnection,
    id: Uuid,
) -> sqlx::Result<Option<Discovery>> {
    load(conn, id, None).await
}

pub(super) async fn load(
    conn: &mut PgConnection,
    id: Uuid,
    language: Option<&str>,
) -> sqlx::Result<Option<Discovery>> {
    load_with(conn, id, language, None).await
}

/// The same, with the store IDs of the song already read by
/// [`super::storefront::song_claims`].
pub(super) async fn load_with(
    conn: &mut PgConnection,
    id: Uuid,
    language: Option<&str>,
    claimed: Option<Claims>,
) -> sqlx::Result<Option<Discovery>> {
    let Some(mut local) = sqlx::query_as::<_, Local>(
        "SELECT e.kind,e.title,e.year,e.duration_ms,
                CASE e.kind WHEN 'album' THEN coalesce(
                    (SELECT string_agg(k.name||coalesce(k.join_phrase,''),'' ORDER BY k.ordinal)
                     FROM music_contributors k WHERE k.entity_id=e.id AND k.source='local'
                       AND k.label='joint_album_artist'),
                    parent.title) WHEN 'track' THEN coalesce(
                    (SELECT string_agg(k.name||coalesce(k.join_phrase,''),'' ORDER BY k.ordinal)
                     FROM music_contributors k WHERE k.entity_id=e.id AND k.source='local'
                       AND k.label='joint_artist'),
                    (SELECT string_agg(a.title,' & ' ORDER BY a.title,a.id) FROM music_credits c
                     JOIN entities a ON a.id=c.artist_id WHERE c.entity_id=e.id AND c.role='performer' AND c.record IS NULL
                       AND NOT EXISTS (SELECT FROM music_contributors k WHERE k.entity_id=e.id
                           AND k.label='album_artist' AND k.artist_id=c.artist_id)),
                    grandparent.title) END AS artist,
                coalesce(series.anime,false) AS anime,
                series.id AS series_id,
                coalesce(own_season.season_number,parent_season.season_number) AS season,
                episode.episode_number AS episode,
                CASE WHEN series.episode_order='thexem' THEN 'thexem'
                     ELSE order_choice.season_order END AS season_order
         FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         LEFT JOIN entities parent ON parent.id=e.parent_id
         LEFT JOIN entities grandparent ON grandparent.id=parent.parent_id
         LEFT JOIN tv_seasons own_season ON own_season.id=e.id
         LEFT JOIN tv_seasons parent_season ON parent_season.id=parent.id
         LEFT JOIN tv_episodes episode ON episode.id=e.id
         LEFT JOIN tv_series series ON series.id=CASE e.kind WHEN 'episode' THEN grandparent.id
               WHEN 'season' THEN parent.id ELSE e.id END
         LEFT JOIN entity_metadata order_choice ON order_choice.entity_id=parent_season.id
         WHERE e.id=$1 AND e.available",
    ).bind(id).fetch_optional(&mut *conn).await? else { return Ok(None); };
    let mut details = local_details(conn, id).await?;
    for key in ["musicbrainz", "musicbrainz_release"] {
        if details.get(key).is_some_and(|value| !issued(value)) {
            details.remove(key);
        }
    }
    // Nobody has the ID in the file tags any more. Search by name instead.
    let (store_id_gone, matched): (bool, bool) = sqlx::query_as(
        "SELECT coalesce(bool_or(last_error=$2),false),
                coalesce(bool_or(provider_entity_key IS NOT NULL),false)
         FROM entity_metadata WHERE entity_id=$1",
    )
    .bind(id)
    .bind(STORE_ID_GONE)
    .fetch_one(&mut *conn)
    .await?;
    // The tagged edition of an album can outlive the group that it was in. With
    // a barcode, the search by name finds that edition without its ID.
    if store_id_gone
        && (details.remove("musicbrainz").is_none()
            || local.kind == "album" && barcode(conn, id).await?.is_some())
    {
        details.remove("musicbrainz_release");
    }
    // The store IDs of the files count only for an item without a record.
    if !store_id_gone
        && !matched
        && matches!(local.kind.as_str(), "artist" | "album" | "track")
        && !["musicbrainz", "musicbrainz_release", "apple", "deezer"]
            .iter()
            .any(|key| details.contains_key(*key))
    {
        details.extend(match claimed {
            Some(claimed) => claimed,
            None => super::storefront::claims(conn, id, &local.kind).await?,
        });
    }
    let kind = match (local.kind.as_str(), local.anime) {
        ("series", true) => "anime",
        ("series", false) => "tv",
        ("season", true) => "anime_season",
        ("episode", true) => "anime_episode",
        ("album", _)
            if !details.contains_key("musicbrainz")
                && (details.contains_key("musicbrainz_release")
                    || details.contains_key("apple")
                    || details.contains_key("deezer")) =>
        {
            "release"
        }
        ("album", _) => "release_group",
        ("track", _) => "recording",
        (kind, _) => kind,
    };
    let mut ids = Claims::new();
    let names: &[&str] = match kind {
        "movie" => &["tmdb", "imdb"],
        "tv" => &["tmdb", "imdb", "tvdb", "tvmaze"],
        "anime" => &["tmdb", "imdb", "tvdb", "tvmaze", "anidb"],
        "episode" | "anime_episode" => &["imdb"],
        "artist" | "recording" => &["musicbrainz", "apple", "deezer"],
        "release_group" => &["musicbrainz", "apple"],
        "release" => &["musicbrainz_release", "apple", "deezer"],
        "book" | "audiobook" => &["isbn", "openlibrary", "asin"],
        _ => &[],
    };
    for &name in names {
        if let Some(value) = details.remove(name) {
            let key = if name == "musicbrainz_release" {
                "musicbrainz"
            } else {
                name
            };
            ids.insert(key.to_owned(), value);
        }
    }
    if matches!(kind, "tv" | "anime")
        && ids.is_empty()
        && let Some(year) = local.year
        && let Some((name, first, claims)) = attached::series(conn, id, &local.title, year).await?
    {
        local.title = name;
        local.year = Some(first);
        ids = claims;
    }
    scope_series_ids(kind, &mut ids);
    if matches!(kind, "book" | "audiobook") {
        ids = BookIdentifiers::normalize(&ids).unwrap_or_default();
    }
    let child = matches!(
        kind,
        "season" | "anime_season" | "episode" | "anime_episode"
    );
    // A display slot in TheXEM or absolute order is not a TMDB identifier.
    if child && !matches!(local.season_order.as_deref(), Some("absolute" | "thexem")) {
        // A calendar year is a local grouping, not a provider season slot.
        if let (Some(series), Some(season)) = (local.series_id, local.season)
            && !(1900..=2100).contains(&season)
        {
            let root = local_details(conn, series).await?;
            if let Some(tmdb) = root.get("tmdb") {
                let slot = local.episode.map_or_else(
                    || format!("{tmdb}/{season}"),
                    |n| format!("{tmdb}/{season}/{n}"),
                );
                ids.insert("tmdb_order".into(), slot);
            }
        }
    }
    let mut hints = Hints {
        artist: local
            .artist
            .as_deref()
            .and_then(clean)
            .filter(|s| s.len() <= 256)
            .map(|name| {
                if everyone(name) {
                    "Various Artists"
                } else {
                    name
                }
                .to_owned()
            }),
        duration_ms: local.duration_ms.filter(|ms| *ms > 0),
        ..Default::default()
    };
    if kind == "release_group" {
        // Stores can list a single and an album with the same title.
        let tracks: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM entities WHERE parent_id=$1 AND kind='track' AND available",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
        hints.track_count = i32::try_from(tracks).ok().filter(|n| *n > 0);
    }
    store_hints(conn, id, kind, &ids, &mut hints).await?;
    if matches!(kind, "book" | "audiobook") {
        let people: Vec<(String,String)> = sqlx::query_as(
            "SELECT c.role,p.name FROM credits c JOIN people p ON p.id=c.person_id
             WHERE c.entity_id=$1 AND c.role IN ('author','narrator') ORDER BY c.ordinal,p.id LIMIT 32",
        ).bind(id).fetch_all(conn).await?;
        let names = |role: &str| {
            people
                .iter()
                .filter(|(r, n)| r == role && heya_metadata_client::api::book_text(n))
                .take(16)
                .map(|(_, n)| n.clone())
                .collect()
        };
        // A book lookup accepts edition hints only. In particular a valid
        // audio duration would otherwise reject the entire audiobook request.
        hints.duration_ms = None;
        hints.book_conflict = details
            .get("book_conflict")
            .is_some_and(|flag| flag == "true");
        let audio = kind == "audiobook";
        let book = BookDetails {
            format: if audio {
                BookFormat::Audiobook
            } else {
                BookFormat::Ebook
            },
            openlibrary_work: details.remove("openlibrary_work"),
            authors: names("author"),
            narrators: if audio { names("narrator") } else { Vec::new() },
            language: details
                .remove("language")
                .filter(|lang| !lang.eq_ignore_ascii_case("und")),
            publisher: details.remove("publisher"),
            published: details
                .remove("book_published")
                .or_else(|| local.year.map(|year| format!("{year:04}"))),
            edition: details.remove("book_edition"),
        };
        hints.book_conflict |= !book.valid();
        hints.book = book.valid().then_some(book);
    }
    let query = (!child)
        .then(|| clean(&local.title))
        .flatten()
        .filter(|s| s.len() <= 256 && !s.chars().any(char::is_control))
        .filter(|s| {
            !matches!(kind, "book" | "audiobook") || heya_metadata_client::api::book_text(s)
        })
        .map(str::to_owned);
    Ok(Some(Discovery {
        kind: kind.to_owned(),
        language: heya_metadata_client::api::locale(language).map(str::to_owned),
        query,
        ids,
        year: (!child).then_some(local.year).flatten(),
        hints: Some(hints),
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::{Discovery, Hit, Uuid, after_number, isrc, same_title};

    #[test]
    fn a_lone_series_of_the_year_is_left_for_its_record_to_name() {
        let wanted = Discovery {
            kind: "tv".into(),
            query: Some("Long Name Show".into()),
            year: Some(2022),
            ..Default::default()
        };
        let hit = Hit {
            id: Some(Uuid::from_u128(1)),
            kind: "tv".into(),
            title: "Show".into(),
            date: Some("2022-09-21".into()),
            ..Default::default()
        };
        assert_eq!(same_title(&wanted, &[hit.clone()]), hit.id);
        assert_eq!(same_title(&wanted, &[hit.clone(), hit.clone()]), None);
        let other = Hit {
            date: Some("2021".into()),
            ..hit
        };
        assert_eq!(same_title(&wanted, &[other]), None);
    }

    #[test]
    fn a_catalog_number_is_read_over_only_before_the_albums_artist() {
        for title in ["XY007 Ann Example - Night", "XY 007 Ann Example - Night"] {
            assert_eq!(after_number(title, "Ann Example"), Some("Night"));
        }
        assert_eq!(
            after_number("XY7 Ann Example & Bo - Night", "Ann Example"),
            Some("Night")
        );
        for title in [
            "XY007 Somebody Else - Night",
            "XY007 Ann Example Night",
            "Ann Example - Night",
            "007 Ann Example - Night",
        ] {
            assert_eq!(after_number(title, "Ann Example"), None, "{title}");
        }
    }

    #[test]
    fn a_recording_code_has_a_country_an_owner_and_seven_digits() {
        for tag in ["NLABC1234567", " nl-abc-12-34567 ", "NLA121234567"] {
            assert!(isrc(tag).is_some(), "{tag}");
        }
        for tag in [
            "",
            "0",
            "NLABC123456",
            "12ABC1234567",
            "NLABC12345X7",
            "dQw4w9WgXcQ1",
        ] {
            assert_eq!(isrc(tag), None, "{tag}");
        }
    }
}
