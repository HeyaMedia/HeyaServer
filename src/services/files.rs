//! The playlists in a file that a person uploads: the account data of Spotify,
//! a Google Takeout with YouTube Music, tables with one song in each row, and
//! M3U. Files are known by what they hold, since Google translates their names
//! and headings. A path in a file is compared with the library, never opened.
use std::{
    collections::{HashMap, HashSet},
    io::{Cursor, Read},
};

use percent_encoding::percent_decode_str;
use serde::Deserialize;

use super::{Stop, plex::Entry};

/// What is read of an archive, unpacked: each file and all together.
const MAX_FILE: u64 = 64 << 20;
const MAX_UNPACKED: u64 = 256 << 20;
/// The objects, cells and lines of everything that is read. In memory each takes
/// many times its few bytes in the file, so they are counted before.
const MAX_PARTS: usize = 1_000_000;
const MAX_LENGTH_MS: i64 = 1_000_000_000;
const MAX_TEXT: usize = 500;
const MAX_PATH: usize = 4_000;
/// So many titles of a history show the words that Google puts around each.
const MIN_FRAMED: usize = 20;

#[derive(Debug, Default)]
pub(crate) struct List {
    pub(crate) name: String,
    pub(crate) entries: Vec<Entry>,
    /// The entries that the file names by a number only.
    pub(crate) unnamed: usize,
}

/// The lists of a file, or `unreadable_file` or `no_playlists`.
pub(crate) fn read(name: &str, bytes: &[u8]) -> Result<Vec<List>, Stop> {
    let mut found = Found::default();
    if bytes.starts_with(b"PK\x03\x04") {
        let mut archive =
            zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| Stop("unreadable_file"))?;
        let mut left = MAX_UNPACKED;
        for at in 0..archive.len() {
            let Ok(file) = archive.by_index(at) else {
                continue;
            };
            let Ok(name) = file.name().map(std::borrow::Cow::into_owned) else {
                continue;
            };
            let kind = name.rsplit('.').next().unwrap_or("").to_lowercase();
            if !file.is_file() || !matches!(kind.as_str(), "json" | "csv" | "m3u" | "m3u8") {
                continue;
            }
            // The archive may lie about a length, so the read itself is limited.
            let limit = MAX_FILE.min(left);
            let mut text = Vec::new();
            file.take(limit + 1)
                .read_to_end(&mut text)
                .map_err(|_| Stop("unreadable_file"))?;
            if text.len() as u64 > limit {
                return Err(Stop("file_too_large"));
            }
            left -= text.len() as u64;
            found.add(&name, &decode(&text))?;
        }
    } else {
        found.add(name, &decode(bytes))?;
    }
    let broken = found.broken;
    let lists = found.lists();
    if lists.is_empty() {
        return Err(Stop(if broken {
            "unreadable_file"
        } else {
            "no_playlists"
        }));
    }
    Ok(lists)
}

/// UTF-8 or UTF-16 by its mark, else the Western set of old Windows players.
fn decode(bytes: &[u8]) -> String {
    let wide = |of: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes[2..]
            .as_chunks()
            .0
            .iter()
            .map(|pair| of(*pair))
            .collect();
        String::from_utf16_lossy(&units)
    };
    if bytes.starts_with(&[0xff, 0xfe]) {
        return wide(u16::from_le_bytes);
    }
    if bytes.starts_with(&[0xfe, 0xff]) {
        return wide(u16::from_be_bytes);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.trim_start_matches('\u{feff}').to_owned(),
        Err(_) => bytes.iter().map(|&byte| char::from(byte)).collect(),
    }
}

/// Text as it can be stored and shown.
fn clean(text: &str) -> String {
    let kept: String = text.chars().filter(|c| !c.is_control()).collect();
    kept.trim().chars().take(MAX_TEXT).collect()
}

fn song(title: &str, artist: &str, album: &str, duration_ms: Option<i64>) -> Entry {
    Entry {
        kind: "track",
        title: clean(title),
        artist: clean(artist),
        album: clean(album),
        duration_ms,
        ..Entry::default()
    }
}

/// The file name without its folders and its ending.
fn stem(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// The names that YouTube has for a video.
struct Named {
    title: String,
    artist: String,
    album: String,
}

#[derive(Default)]
struct Found {
    lists: Vec<List>,
    /// Lists of videos, by the name of their file.
    videos: Vec<(String, Vec<String>)>,
    names: HashMap<String, Named>,
    /// The cells of the other tables. One of them lists the playlists by name.
    cells: HashSet<String>,
    /// The parts that were read so far.
    parts: usize,
    /// A file is damaged, or not what it looks like.
    broken: bool,
}

// Spotify.

#[derive(Deserialize)]
struct Export {
    playlists: Option<Vec<ExportList>>,
    /// `YourLibrary.json`: the liked songs.
    tracks: Option<Vec<LikedSong>>,
}

#[derive(Deserialize)]
struct ExportList {
    name: Option<String>,
    items: Option<Vec<ExportItem>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportItem {
    track: Option<ExportSong>,
    local_track: Option<ExportSong>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportSong {
    track_name: Option<String>,
    artist_name: Option<String>,
    album_name: Option<String>,
    uri: Option<String>,
}

#[derive(Deserialize)]
struct LikedSong {
    track: Option<String>,
    artist: Option<String>,
    album: Option<String>,
}

impl ExportSong {
    fn entry(&self) -> Option<Entry> {
        let text = |value: &Option<String>| value.clone().unwrap_or_default();
        let entry = song(
            &text(&self.track_name),
            &text(&self.artist_name),
            &text(&self.album_name),
            None,
        );
        if !entry.title.is_empty() {
            return Some(entry);
        }
        // A file of the person: `spotify:local:artist:album:title:seconds`.
        let local = self.uri.as_deref()?.strip_prefix("spotify:local:")?;
        let parts: Vec<String> = local
            .splitn(5, ':')
            .map(|part| {
                percent_decode_str(&part.replace('+', " "))
                    .decode_utf8_lossy()
                    .into_owned()
            })
            .collect();
        let [artist, album, title, seconds] = parts.as_slice() else {
            return None;
        };
        let length = seconds
            .parse::<i64>()
            .ok()
            .filter(|&s| s > 0 && s < 1 << 20);
        let entry = song(title, artist, album, length.map(|s| s * 1000));
        (!entry.title.is_empty()).then_some(entry)
    }
}

// YouTube.

/// One line of `watch-history.json`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Watched {
    title: Option<String>,
    title_url: Option<String>,
    subtitles: Option<Vec<Channel>>,
}

#[derive(Deserialize)]
struct Channel {
    name: Option<String>,
}

/// The ID of a YouTube video.
fn is_video(text: &str) -> bool {
    text.len() == 11
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// The words that every title begins with, such as `Watched `, by whole
/// characters. Google writes them in the language of the account.
fn shared<'a>(texts: impl Iterator<Item = &'a str> + Clone, from_end: bool) -> usize {
    let order = |text: &str| -> Vec<char> {
        if from_end {
            text.chars().rev().collect()
        } else {
            text.chars().collect()
        }
    };
    let mut texts = texts;
    let Some(first) = texts.next().map(order) else {
        return 0;
    };
    texts.fold(first.len(), |length, text| {
        first[..length]
            .iter()
            .zip(order(text))
            .take_while(|(a, b)| **a == *b)
            .count()
    })
}

impl Found {
    fn add(&mut self, name: &str, text: &str) -> Result<(), Stop> {
        let kind = name.rsplit('.').next().unwrap_or("").to_lowercase();
        let start = text.trim_start();
        let lines = kind.starts_with("m3u") || start.starts_with("#EXTM3U");
        let json = !lines && start.starts_with(['{', '[']);
        let marks: &[u8] = match (lines, json) {
            (true, _) => b"\n",
            (_, true) => b"{[",
            _ => b",;\t\n",
        };
        self.parts += text.bytes().filter(|byte| marks.contains(byte)).count();
        if self.parts > MAX_PARTS {
            return Err(Stop("file_too_large"));
        }
        if lines {
            self.m3u(name, text);
        } else if json && start.starts_with('{') {
            match serde_json::from_str::<Export>(text) {
                Ok(export) => self.spotify(export),
                Err(_) => self.broken = true,
            }
        } else if json {
            match serde_json::from_str::<Vec<Watched>>(text) {
                Ok(watched) => self.history(&watched),
                Err(_) => self.broken = true,
            }
        } else {
            self.table(name, text);
        }
        Ok(())
    }

    fn spotify(&mut self, export: Export) {
        for list in export.playlists.into_iter().flatten() {
            let entries = list
                .items
                .iter()
                .flatten()
                .filter_map(|item| {
                    let song = item.track.as_ref().and_then(ExportSong::entry);
                    song.or_else(|| item.local_track.as_ref()?.entry())
                })
                .collect();
            self.lists.push(List {
                name: list.name.unwrap_or_default(),
                entries,
                unnamed: 0,
            });
        }
        let liked: Vec<Entry> = export
            .tracks
            .iter()
            .flatten()
            .filter_map(|liked| {
                let text = |value: &Option<String>| value.clone().unwrap_or_default();
                let entry = song(
                    &text(&liked.track),
                    &text(&liked.artist),
                    &text(&liked.album),
                    None,
                );
                (!entry.title.is_empty()).then_some(entry)
            })
            .collect();
        if !liked.is_empty() {
            self.lists.push(List {
                name: "Liked songs".to_owned(),
                entries: liked,
                unnamed: 0,
            });
        }
    }

    /// The names of the videos that were watched, for the lists that have none.
    fn history(&mut self, watched: &[Watched]) {
        let seen: Vec<(&str, &str, &str)> = watched
            .iter()
            .filter_map(|one| {
                let (_, id) = one.title_url.as_deref()?.split_once("watch?v=")?;
                let id = id.get(..11).filter(|id| is_video(id))?;
                let channel = one.subtitles.as_ref()?.first()?.name.as_deref()?;
                Some((id, one.title.as_deref()?, channel))
            })
            .collect();
        let titles = seen.iter().map(|(_, title, _)| *title);
        let distinct: HashSet<&str> = titles.clone().collect();
        let (front, back) = if distinct.len() >= MIN_FRAMED {
            (shared(titles.clone(), false), shared(titles, true))
        } else {
            (0, 0)
        };
        for (id, title, channel) in seen {
            let title: String = if front + back > 0 {
                let length = title.chars().count();
                title
                    .chars()
                    .skip(front)
                    .take(length.saturating_sub(front + back))
                    .collect()
            } else {
                title.strip_prefix("Watched ").unwrap_or(title).to_owned()
            };
            let (artist, title) = match channel.strip_suffix(" - Topic") {
                Some(artist) => (artist.to_owned(), title),
                // The channel of a video is often not the artist.
                None => match title.split_once(" - ") {
                    Some((artist, song)) => (artist.to_owned(), song.to_owned()),
                    None => (channel.to_owned(), title),
                },
            };
            self.names.entry(id.to_owned()).or_insert(Named {
                title,
                artist,
                album: String::new(),
            });
        }
    }

    fn table(&mut self, name: &str, text: &str) {
        let rows = rows(text);
        let Some(head) = rows.first() else {
            return;
        };
        if let Some(columns) = Columns::of(head) {
            return self.songs(name, &columns, &rows[1..]);
        }
        // YouTube: every row begins with the ID of a video. Older files have
        // lines about the playlist before them.
        let first = |row: &Vec<String>| row.first().is_some_and(|cell| is_video(cell));
        let videos = rows.iter().position(first).map(|at| &rows[at..]);
        let Some(videos) = videos.filter(|rows| rows.iter().all(first)) else {
            self.cells.extend(rows.into_iter().flatten());
            return;
        };
        // The library names each song: title, album and artists.
        let library = videos.iter().all(|row| row.len() >= 3);
        if library {
            for row in videos {
                let artists: Vec<&str> = row[3..]
                    .iter()
                    .map(String::as_str)
                    .filter(|artist| !artist.is_empty())
                    .collect();
                self.names.insert(
                    row[0].clone(),
                    Named {
                        title: row[1].clone(),
                        artist: artists.join(", "),
                        album: row[2].clone(),
                    },
                );
            }
        }
        let ids = videos.iter().map(|row| row[0].clone()).collect();
        self.videos.push((stem(name).to_owned(), ids));
    }

    fn songs(&mut self, name: &str, columns: &Columns, rows: &[Vec<String>]) {
        let mut places: HashMap<String, usize> = HashMap::new();
        for row in rows {
            let cell = |at: Option<usize>| at.and_then(|at| row.get(at)).map_or("", String::as_str);
            let list = match clean(cell(columns.list)) {
                list if list.is_empty() => stem(name).to_owned(),
                list => list,
            };
            let entry = song(
                cell(Some(columns.title)),
                cell(Some(columns.artist)),
                cell(columns.album),
                cell(columns.length_ms)
                    .parse::<i64>()
                    .ok()
                    .filter(|&ms| ms > 0 && ms < MAX_LENGTH_MS),
            );
            if entry.title.is_empty() {
                continue;
            }
            let at = *places.entry(list).or_insert_with_key(|list| {
                self.lists.push(List {
                    name: list.clone(),
                    ..List::default()
                });
                self.lists.len() - 1
            });
            self.lists[at].entries.push(entry);
        }
    }

    fn m3u(&mut self, name: &str, text: &str) {
        let mut list = List {
            name: stem(name).to_owned(),
            ..List::default()
        };
        let mut info: Option<(Option<i64>, String)> = None;
        for line in text.lines().map(str::trim) {
            if let Some(title) = line.strip_prefix("#PLAYLIST:") {
                title.trim().clone_into(&mut list.name);
            } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
                let (length, title) = rest.split_once(',').unwrap_or((rest, ""));
                let seconds = length
                    .split_whitespace()
                    .next()
                    .and_then(|value| value.parse::<f64>().ok())
                    .filter(|value| *value > 0.0 && *value < 1_000_000.0);
                info = Some((seconds.map(|s| (s * 1000.0) as i64), title.to_owned()));
            } else if !line.is_empty() && !line.starts_with('#') {
                list.entries.extend(m3u_entry(line, info.take()));
            }
        }
        if !list.entries.is_empty() {
            self.lists.push(list);
        }
    }

    fn lists(mut self) -> Vec<List> {
        for (file, ids) in std::mem::take(&mut self.videos) {
            // The file is called `<playlist>-videos`, in the account's language.
            let known = file
                .char_indices()
                .take(MAX_TEXT)
                .map(|(at, letter)| &file[..at + letter.len_utf8()])
                .filter(|start| self.cells.contains(*start))
                .last();
            let name = known.unwrap_or_else(|| file.strip_suffix("-videos").unwrap_or(&file));
            let entries: Vec<Entry> = ids
                .iter()
                .filter_map(|id| self.names.get(id))
                .map(|named| song(&named.title, &named.artist, &named.album, None))
                .filter(|entry| !entry.title.is_empty())
                .collect();
            self.lists.push(List {
                name: name.to_owned(),
                unnamed: ids.len() - entries.len(),
                entries,
            });
        }
        for list in &mut self.lists {
            list.name = clean(&list.name);
            if list.name.is_empty() {
                "Playlist".clone_into(&mut list.name);
            }
            for (at, entry) in list.entries.iter_mut().enumerate() {
                entry.item = at.to_string();
            }
        }
        self.lists
    }
}

fn m3u_entry(line: &str, info: Option<(Option<i64>, String)>) -> Option<Entry> {
    let path = match line.strip_prefix("file://") {
        Some(url) => percent_decode_str(url).decode_utf8_lossy().into_owned(),
        None => line.to_owned(),
    };
    let remote = path.contains("://");
    let (duration_ms, told) = info.unwrap_or_default();
    // Without a name, the file has one: `01 - Title` in `Artist/Album`.
    let named = if told.trim().is_empty() {
        let file = stem(&path);
        let bare = file.trim_start_matches(|c: char| c.is_ascii_digit());
        let bare = bare.trim_start_matches([' ', '-', '.', '_']);
        if bare.is_empty() { file } else { bare }.to_owned()
    } else {
        told
    };
    if remote && named.is_empty() {
        return None;
    }
    let (artist, title) = match named.split_once(" - ") {
        Some((artist, title)) => (artist, title),
        None => {
            let folder = path.rsplit(['/', '\\']).nth(2).unwrap_or("");
            (if remote { "" } else { folder }, named.as_str())
        }
    };
    let mut entry = song(title, artist, "", duration_ms);
    let whole = path.chars().count() <= MAX_PATH && !path.chars().any(char::is_control);
    entry.path = (!remote && whole).then_some(path);
    (!entry.title.is_empty()).then_some(entry)
}

/// Where a table has the facts of a song.
struct Columns {
    title: usize,
    artist: usize,
    album: Option<usize>,
    length_ms: Option<usize>,
    list: Option<usize>,
}

impl Columns {
    fn of(head: &[String]) -> Option<Self> {
        let head: Vec<String> = head
            .iter()
            .map(|cell| {
                cell.trim()
                    .trim_end_matches("(s)")
                    .trim_end()
                    .to_lowercase()
            })
            .collect();
        let find = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| head.iter().position(|cell| cell == name))
        };
        Some(Self {
            title: find(&[
                "track name",
                "song title",
                "track title",
                "song",
                "track",
                "title",
            ])?,
            artist: find(&["artist name", "artist names", "artists", "artist"])?,
            album: find(&["album name", "album title", "album"]),
            length_ms: find(&["track duration (ms)", "duration (ms)", "duration_ms"]),
            list: find(&["playlist name", "playlist"]),
        })
    }
}

/// The rows of a table with commas, semicolons or tabs, and quotes as in Excel.
fn rows(text: &str) -> Vec<Vec<String>> {
    let head = text.lines().next().unwrap_or("");
    let mark = [',', ';', '\t']
        .into_iter()
        .max_by_key(|mark| (head.matches(*mark).count(), *mark == ','))
        .unwrap_or(',');
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' if quoted => quoted = false,
            '"' if cell.is_empty() => quoted = true,
            '\r' if !quoted => {}
            '\n' if !quoted => {
                row.push(std::mem::take(&mut cell).trim().to_owned());
                rows.push(std::mem::take(&mut row));
            }
            c if c == mark && !quoted => row.push(std::mem::take(&mut cell).trim().to_owned()),
            c => cell.push(c),
        }
    }
    row.push(cell.trim().to_owned());
    rows.push(row);
    rows.retain(|row| row.iter().any(|cell| !cell.is_empty()));
    rows
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn told(list: &List) -> Vec<(&str, &str, &str)> {
        list.entries
            .iter()
            .map(|e| (e.artist.as_str(), e.title.as_str(), e.album.as_str()))
            .collect()
    }

    fn zipped(files: &[(&str, &str)]) -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, text) in files {
            archive
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(text.as_bytes()).unwrap();
        }
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn reads_the_account_data_of_spotify() {
        let file = zipped(&[
            (
                "Spotify Account Data/Playlist1.json",
                r#"{"playlists":[{"name":"Road","lastModifiedDate":"2026-01-01","items":[
                    {"track":{"trackName":"One","artistName":"First","albumName":"Album","trackUri":"spotify:track:1"},
                     "episode":null,"localTrack":null,"addedDate":"2026-01-01"},
                    {"track":null,"episode":{"episodeName":"Talk"},"localTrack":null},
                    {"track":null,"localTrack":{"uri":"spotify:local:Own+Band:Tape:My%20Song:61"}}]}]}"#,
            ),
            (
                "Spotify Account Data/YourLibrary.json",
                r#"{"tracks":[{"artist":"Second","album":"Other","track":"Two","uri":"x"}],"albums":[]}"#,
            ),
            ("Spotify Account Data/Userdata.json", r#"{"username":"x"}"#),
        ]);
        let lists = read("my_spotify_data.zip", &file).unwrap();
        assert_eq!(lists.len(), 2);
        assert_eq!(lists[0].name, "Road");
        assert_eq!(
            told(&lists[0]),
            [("First", "One", "Album"), ("Own Band", "My Song", "Tape")]
        );
        assert_eq!(lists[0].entries[1].duration_ms, Some(61_000));
        assert_eq!(told(&lists[1]), [("Second", "Two", "Other")]);
    }

    #[test]
    fn names_the_videos_of_a_takeout_in_any_language() {
        // The history of a German account: words before and after each title.
        let history: Vec<String> = (0..20)
            .map(|n| {
                format!(
                    r#"{{"title":"„{n} Lied {n}“ angesehen","titleUrl":"https://www.youtube.com/watch?v=hhhhhhhhh{n:02}",
                        "subtitles":[{{"name":"Band {n} - Topic"}}]}}"#
                )
            })
            .collect();
        let file = zipped(&[
            (
                "Takeout/YouTube/Playlists/Playlists.csv",
                "Playlist-ID,Titel\nPLxxxxxxxxxxxx,Sommer-Hits\n",
            ),
            (
                "Takeout/YouTube/Playlists/Sommer-Hits-Videos.csv",
                "Video-ID,Zeitstempel\naaaaaaaaaaa,2023-07-17T17:52:49+00:00\nhhhhhhhhh07,2023\nzzzzzzzzzzz,2023\n",
            ),
            (
                "Takeout/YouTube/Musik/Songs.csv",
                "Video-ID,Songtitel,Albumtitel,Name 1,Name 2\naaaaaaaaaaa,\"Eins, zwei\",Album,Erste,Zweite\n",
            ),
            (
                "Takeout/YouTube/Verlauf/Wiedergabeverlauf.json",
                &format!("[{}]", history.join(",")),
            ),
        ]);
        let lists = read("takeout.zip", &file).unwrap();
        let list = lists
            .iter()
            .find(|list| list.name == "Sommer-Hits")
            .unwrap();
        assert_eq!(
            told(list),
            [
                ("Erste, Zweite", "Eins, zwei", "Album"),
                ("Band 7", "7 Lied 7", "")
            ]
        );
        assert_eq!(list.unnamed, 1);
    }

    #[test]
    fn reads_tables_with_one_or_several_playlists() {
        let table = "Track URI,Track Name,Artist Name(s),Album Name,Track Duration (ms)\n\
                     spotify:track:1,\"Say \"\"Yes\"\"\",\"A, B\",Album,200000\n";
        let lists = read("road.csv", table.as_bytes()).unwrap();
        assert_eq!(lists[0].name, "road");
        assert_eq!(told(&lists[0]), [("A, B", "Say \"Yes\"", "Album")]);
        assert_eq!(lists[0].entries[0].duration_ms, Some(200_000));

        let table = "Title;Artist;Playlist name\nOne;A;First\nTwo;B;Second\nThree;C;First\n";
        let lists = read("all.csv", table.as_bytes()).unwrap();
        assert_eq!(lists.len(), 2);
        assert_eq!(told(&lists[0]), [("A", "One", ""), ("C", "Three", "")]);
    }

    #[test]
    fn reads_m3u_with_and_without_names() {
        let text = "#EXTM3U\n#PLAYLIST:Evening\n#EXTINF:200,Artist - Title - Live\n\
                    /music/Artist/Album/01 - Title.flac\nD:\\Music\\Band\\Disc\\02 Other.mp3\n\
                    #EXTINF:-1,\nhttp://radio.test/\n";
        let lists = read("evening.m3u8", text.as_bytes()).unwrap();
        assert_eq!(lists[0].name, "Evening");
        assert_eq!(
            told(&lists[0]),
            [("Artist", "Title - Live", ""), ("Band", "Other", "")]
        );
        assert_eq!(lists[0].entries[0].duration_ms, Some(200_000));
        assert!(lists[0].entries[1].path.is_some());
        // An old player on Windows: no UTF-8.
        let lists = read("x.m3u", b"#EXTINF:1,Bj\xf6rk - Joga\na.mp3\n").unwrap();
        assert_eq!(lists[0].entries[0].artist, "Björk");
    }

    #[test]
    fn refuses_a_small_file_that_grows_in_memory() {
        let many = |start: &str, part: &str| start.to_owned() + &part.repeat(MAX_PARTS + 1);
        for (name, text) in [
            ("a.json", many(r#"{"playlists":[{"items":["#, "{},")),
            ("b.json", many("[", "{},")),
            ("c.json", many("[", "[null,null,null],")),
            ("d.csv", many("a", ",")),
            ("e.m3u", many("", "a\n")),
        ] {
            assert_eq!(
                read(name, text.as_bytes()).unwrap_err(),
                Stop("file_too_large"),
                "{name}"
            );
        }
        let local = format!(
            r#"{{"playlists":[{{"items":[{{"track":{{"uri":"spotify:local:{}"}}}}]}}]}}"#,
            ":".repeat(MAX_PARTS)
        );
        assert!(
            read("f.json", local.as_bytes()).unwrap()[0]
                .entries
                .is_empty()
        );
        let long = format!("title,artist,duration_ms\nTides,Mira Holt,{}\n", i64::MAX);
        let lists = read("g.csv", long.as_bytes()).unwrap();
        assert_eq!(lists[0].entries[0].duration_ms, None);
        assert_eq!(
            read("h.json", b"{\"playlists\": [").unwrap_err(),
            Stop("unreadable_file")
        );
    }

    #[test]
    fn refuses_what_has_no_playlists() {
        assert_eq!(read("a.txt", b"hello").unwrap_err(), Stop("no_playlists"));
        assert_eq!(
            read("a.zip", b"PK\x03\x04broken").unwrap_err(),
            Stop("unreadable_file")
        );
    }
}
