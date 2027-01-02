//! Decode the media tags before comparing them with the path.
mod music;

use super::{Kind, sidecar};
use heya_names::library::{self as names, Hints, Song, equal_title, generic, stem};
use serde_json::Value;
use std::path::Path;

#[cfg(unix)]
pub use names::season_folder;
pub use names::{Entry, Local, Sidecars, absolute_only, edition, fold_name, folders};

pub(super) fn hints(raw: sidecar::Hints) -> Hints {
    Hints {
        kind: raw.kind,
        title: raw.title,
        original_title: raw.original_title,
        show_title: raw.show_title,
        year: raw.year,
        artist: raw.artist,
        album_artist: raw.album_artist,
        season: raw.season,
        episodes: raw.episodes,
        ids: raw.ids,
        plot: raw.plot,
        genres: raw.genres,
        rating_imdb: raw.rating_imdb,
        ours: raw.ours,
        edits: raw.edits,
    }
}

pub fn identify(
    kind: Kind,
    path: &str,
    sidecars: &Sidecars,
    probe: Option<&Value>,
) -> (Option<Entry>, Option<&'static str>) {
    let kind = match kind {
        Kind::MusicVideos => {
            let (artist, title, _) = heya_media::files::music_video(Path::new(path));
            let entry = Entry {
                title: title.to_owned(),
                creator: (!artist.is_empty()).then(|| artist.to_owned()),
                ..Default::default()
            };
            return (Some(entry), None);
        }
        Kind::Movies => names::Kind::Movies,
        Kind::Tv => names::Kind::Tv,
        Kind::Anime => names::Kind::Anime,
        Kind::Music => names::Kind::Music,
        Kind::Books => names::Kind::Books,
        Kind::Audiobooks => names::Kind::Audiobooks,
    };
    let song = if kind == names::Kind::Music {
        probe.and_then(|data| {
            music::embedded(data)
                .map(Song::Album)
                .or_else(|| music::loose(Path::new(path), data).map(Song::Loose))
        })
    } else {
        None
    };
    names::identify(kind, path, sidecars, probe, song)
}

#[cfg(test)]
mod tests {
    use super::*;
    use names::{CONFLICT, WEAK};
    use std::collections::HashMap;

    fn read_sidecar(xml: &str, plex: bool) -> Option<Hints> {
        sidecar::parse(xml, plex).map(hints)
    }

    #[test]
    fn movie_nfo_needs_independent_evidence() {
        let path = "Batman Returns (1992)/Batman.Returns.1992.1080p.mkv";
        for (xml, issue, title, id) in [
            (
                "<movie><title>The Boondock Saints</title><year>1999</year><tmdbid>8374</tmdbid></movie>",
                Some(CONFLICT),
                "Batman Returns",
                None,
            ),
            (
                "<movie><title>Batman Returns</title><year>1992</year><tmdbid>364</tmdbid></movie>",
                None,
                "Batman Returns",
                Some("364"),
            ),
            (
                "<movie><title>Batman vender tilbage</title><originaltitle>Batman Returns</originaltitle><year>1992</year><tmdbid>364</tmdbid></movie>",
                None,
                "Batman vender tilbage",
                Some("364"),
            ),
            (
                "<movie><tmdbid>8374</tmdbid></movie>",
                Some(WEAK),
                "Batman Returns",
                None,
            ),
            (
                "<tvshow><title>Batman Returns</title><year>1992</year><tmdbid>364</tmdbid></tvshow>",
                Some(CONFLICT),
                "Batman Returns",
                None,
            ),
            ("<movie>", None, "Batman Returns", None),
        ] {
            let sidecars = read_sidecar(xml, false)
                .map(|hints| HashMap::from([("Batman Returns (1992)/movie.nfo".into(), hints)]))
                .unwrap_or_default();
            let (entry, actual_issue) = identify(Kind::Movies, path, &sidecars, None);
            let entry = entry.unwrap();
            assert_eq!(actual_issue, issue, "{xml}");
            assert_eq!(entry.title, title, "{xml}");
            assert_eq!(entry.ids.get("tmdb").map(String::as_str), id, "{xml}");
        }
        let hints = read_sidecar(
            "<movie><title>Batman Returns</title><year>1992</year><tmdbid>364</tmdbid></movie>",
            false,
        )
        .unwrap();
        let (entry, issue) = identify(
            Kind::Movies,
            "Batman Returns (1992) {tmdb-8374}/main.mkv",
            &HashMap::from([("Batman Returns (1992) {tmdb-8374}/movie.nfo".into(), hints)]),
            None,
        );
        assert_eq!(issue, Some(CONFLICT));
        assert_eq!(entry.unwrap().ids["tmdb"], "8374");
    }

    #[test]
    fn heyas_own_music_files_bring_edits_back() {
        let song = "Quiet Band/First Light (2001)/01 - Dawn.flac";
        let read = |xml: &str, edits: &[&str]| {
            let mut hints = read_sidecar(xml, false).unwrap();
            hints.ours = !edits.is_empty();
            hints.edits = edits.iter().map(|edit| (*edit).to_owned()).collect();
            hints
        };
        let artist = "<artist><name>The Quiet Band</name></artist>";
        let album = "<album><title>First Light Again</title><year>2002</year></album>";
        let files = |artist, album| {
            HashMap::from([
                ("Quiet Band/artist.nfo".to_owned(), artist),
                ("Quiet Band/First Light (2001)/album.nfo".to_owned(), album),
            ])
        };
        let (name, title) = ("title=The Quiet Band", "title=First Light Again");
        let ours = files(read(artist, &[name]), read(album, &[title]));
        let (entry, issue) = identify(Kind::Music, song, &ours, None);
        let entry = entry.unwrap();
        assert_eq!(issue, None);
        // The song stays where its folder puts it. Only the edits come along.
        assert_eq!(entry.creator.as_deref(), Some("Quiet Band"));
        assert_eq!(entry.album.as_deref(), Some("First Light"));
        assert_eq!(entry.year, Some(2001));
        assert_eq!(entry.local.unwrap().edits, [name]);
        assert_eq!(entry.season_local.unwrap().edits, [title]);

        // The same files from another program are about something else.
        let theirs = files(read(artist, &[]), read(album, &[]));
        let (entry, issue) = identify(Kind::Music, song, &theirs, None);
        let entry = entry.unwrap();
        assert_eq!(issue, Some(CONFLICT));
        assert!(entry.local.is_none() && entry.season_local.is_none());
    }

    #[test]
    fn an_id_in_the_path_settles_other_spellings_and_years() {
        for (folder, xml, title, year, issue) in [
            (
                "Les Miserables (2012) {imdb-tt1707386}",
                "<movie><title>Les Misérables: Le Film</title><year>2012</year><imdbid>tt1707386</imdbid><tmdbid>82695</tmdbid></movie>",
                "Les Miserables",
                2012,
                None,
            ),
            (
                "Black Hawk Down (2001) {imdb-tt0265086}",
                "<movie><title>Black Hawk Down</title><year>2002</year><imdbid>tt0265086</imdbid></movie>",
                "Black Hawk Down",
                2001,
                None,
            ),
            // The same name and year with another ID is another film.
            (
                "Black Hawk Down (2001) {imdb-tt0265086}",
                "<movie><title>Black Hawk Down</title><year>2001</year><imdbid>tt0000001</imdbid></movie>",
                "Black Hawk Down",
                2001,
                Some(CONFLICT),
            ),
            // Without an ID in the path, another year stays a conflict.
            (
                "Black Hawk Down (2001)",
                "<movie><title>Black Hawk Down</title><year>2002</year><imdbid>tt0265086</imdbid></movie>",
                "Black Hawk Down",
                2001,
                Some(CONFLICT),
            ),
        ] {
            let hints = read_sidecar(xml, false).unwrap();
            let name = folder.split(" {").next().unwrap();
            let (entry, found) = identify(
                Kind::Movies,
                &format!("{folder}/{name}.mkv"),
                &HashMap::from([(format!("{folder}/movie.nfo"), hints)]),
                None,
            );
            let entry = entry.unwrap();
            assert_eq!(found, issue, "{xml}");
            assert_eq!((&entry.title[..], entry.year), (title, Some(year)), "{xml}");
        }
    }

    #[test]
    fn an_accepted_series_file_names_the_show_for_its_episodes() {
        let folder = "Red Mask (1995) {tvdb-77}";
        let path = format!("{folder}/Season 02/Red Mask (1995) - S02E03.mkv");
        let parse = |xml: &str| read_sidecar(xml, false).unwrap();
        let episode = "<episodedetails><title>Dawn</title><showtitle>Red Mask: The Animated Series</showtitle><season>2</season><episode>3</episode></episodedetails>";
        let mut files = HashMap::from([
            (
                format!("{folder}/Season 02/red mask (1995) - s02e03.nfo"),
                parse(episode),
            ),
            // It counts seasons in another way than the path and the episode.
            (
                format!("{folder}/Season 02/season.nfo"),
                parse("<season><seasonnumber>5</seasonnumber></season>"),
            ),
        ]);
        let files_with_keys = |files: &HashMap<String, Hints>| -> Sidecars {
            files
                .iter()
                .map(|(path, hints)| (fold_name(path), hints.clone()))
                .collect()
        };
        let issue = |files: &Sidecars| identify(Kind::Tv, &path, files, None).1;
        assert_eq!(issue(&files_with_keys(&files)), Some(CONFLICT));
        files.insert(
            format!("{folder}/tvshow.nfo"),
            parse(
                "<tvshow><title>Red Mask: The Animated Series</title><tvdbid>77</tvdbid></tvshow>",
            ),
        );
        let files = files_with_keys(&files);
        assert_eq!(issue(&files), None);
        let entry = identify(Kind::Tv, &path, &files, None).0.unwrap();
        assert_eq!(entry.title, "Red Mask");
        assert_eq!(entry.episode_title.as_deref(), Some("Dawn"));
    }

    #[test]
    fn episode_sidecar_cannot_supply_a_series_identity() {
        let cases = [
            (
                "<episodedetails><title>Pilot</title><season>1</season><episode>2</episode><tmdbid>999</tmdbid></episodedetails>",
                None,
                Some("Pilot"),
            ),
            (
                "<episodedetails><title>Wrong episode</title><season>1</season><episode>3</episode></episodedetails>",
                Some(CONFLICT),
                None,
            ),
            (
                "<episodedetails><title>Weak</title></episodedetails>",
                Some(WEAK),
                None,
            ),
        ];
        for (xml, issue, title) in cases {
            let hints = read_sidecar(xml, false).unwrap();
            let (entry, reason) = identify(
                Kind::Tv,
                "Twin Peaks (1990)/Season 01/Twin.Peaks.S01E02.mkv",
                &HashMap::from([(
                    "Twin Peaks (1990)/Season 01/twin.peaks.s01e02.nfo".into(),
                    hints,
                )]),
                None,
            );
            let entry = entry.unwrap();
            assert_eq!(reason, issue);
            assert_eq!(entry.title, "Twin Peaks");
            assert_eq!(entry.episode_title.as_deref(), title);
            assert!(entry.ids.is_empty());
        }
    }
}
