use heya_metadata_client::{
    Uuid,
    api::{Detail, Link, Record},
};
use reqwest::Url;

pub(super) fn numeric(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 16
        && id.bytes().all(|c| c.is_ascii_digit())
        && id.bytes().any(|c| c != b'0')
}

fn imdb(id: &str) -> bool {
    id.strip_prefix("tt").is_some_and(numeric)
}

fn token(id: &str, max: usize) -> bool {
    !id.is_empty() && id.len() <= max && id.bytes().all(|c| c.is_ascii_alphanumeric())
}

fn https(value: &str) -> Option<Url> {
    let address = value.strip_prefix("https://")?;
    let authority = address.split(['/', '?', '#']).next()?;
    if value.len() > 512
        || authority.is_empty()
        || authority.contains([':', '@'])
        || value.contains(|c: char| c == '\\' || c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let url = Url::parse(value).ok()?;
    (url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

pub(super) fn lastfm_artist(value: &str) -> Option<String> {
    let url = https(value)?;
    let slug = url.path().strip_prefix("/music/")?.trim_end_matches('/');
    let lower = slug.to_ascii_lowercase();
    (url.host_str() == Some("www.last.fm")
        && !slug.is_empty()
        && slug.len() <= 160
        && !slug.contains('/')
        && !lower.contains("%2f")
        && !lower.contains("%5c"))
    .then(|| slug.to_owned())
}

pub(super) fn site(value: &str) -> Option<(&'static str, String)> {
    let url = https(value)?;
    let path: Vec<_> = url
        .path()
        .trim_end_matches('/')
        .strip_prefix('/')?
        .split('/')
        .collect();
    let name = match (url.host_str()?, path.as_slice()) {
        ("www.imdb.com" | "imdb.com", ["title", id]) if imdb(id) => "IMDb",
        ("www.themoviedb.org" | "themoviedb.org", ["movie" | "tv", id]) if numeric(id) => "TMDB",
        ("www.tvmaze.com" | "tvmaze.com", ["shows", id]) if numeric(id) => "TVmaze",
        ("anilist.co", ["anime", id]) if numeric(id) => "AniList",
        ("anidb.net", ["anime", id]) if numeric(id) => "AniDB",
        ("myanimelist.net", ["anime", id]) if numeric(id) => "MyAnimeList",
        ("musicbrainz.org", ["artist" | "release-group" | "release", id])
            if Uuid::parse_str(id).is_ok() =>
        {
            "MusicBrainz"
        }
        ("open.spotify.com", ["artist" | "album", id]) if token(id, 32) => "Spotify",
        ("www.deezer.com" | "deezer.com", ["artist" | "album", id]) if numeric(id) => "Deezer",
        ("www.deezer.com" | "deezer.com", [locale, "artist" | "album", id])
            if locale.len() == 2 && token(locale, 2) && numeric(id) =>
        {
            "Deezer"
        }
        ("music.apple.com", [locale, "artist" | "album", _, id])
            if locale.len() == 2 && token(locale, 2) && numeric(id) =>
        {
            "Apple Music"
        }
        ("www.discogs.com" | "discogs.com", ["artist" | "release" | "master", id])
            if numeric(id.split('-').next()?) =>
        {
            "Discogs"
        }
        ("tidal.com", ["browse", "artist" | "album", id]) if numeric(id) => "TIDAL",
        ("www.last.fm", ["music", _]) if lastfm_artist(value).is_some() => "Last.fm",
        ("en.wikipedia.org" | "da.wikipedia.org" | "ja.wikipedia.org", ["wiki", article])
            if !article.is_empty()
                && !article.contains(':')
                && !article.to_ascii_lowercase().contains("%3a") =>
        {
            "Wikipedia"
        }
        ("www.wikidata.org", ["wiki", id]) if id.strip_prefix('Q').is_some_and(numeric) => {
            "Wikidata"
        }
        _ => return None,
    };
    Some((name, url.into()))
}

pub(super) fn record_sites(record: &Record) -> impl Iterator<Item = (&'static str, String)> + '_ {
    record.ids.iter().filter_map(|(scheme, id)| {
        let detail = &record.detail;
        let screen = matches!(detail, Detail::Movie(_) | Detail::Tv(_) | Detail::Anime(_));
        let music = match detail {
            Detail::Artist(_) => Some(("artist", "artist", "artist")),
            Detail::ReleaseGroup(_) => Some(("release-group", "album", "master")),
            Detail::Release(_) => Some(("release", "album", "release")),
            _ => None,
        };
        let raw = match scheme.as_str() {
            "imdb" if screen && imdb(id) => format!("https://www.imdb.com/title/{id}/"),
            "tmdb" if screen && numeric(id) => {
                let path = if matches!(detail, Detail::Movie(_)) {
                    "movie"
                } else {
                    "tv"
                };
                format!("https://www.themoviedb.org/{path}/{id}")
            }
            "tvmaze" if matches!(detail, Detail::Tv(_) | Detail::Anime(_)) && numeric(id) => {
                format!("https://www.tvmaze.com/shows/{id}")
            }
            "musicbrainz" if music.is_some() => {
                let entity = Uuid::parse_str(id).ok()?;
                format!("https://musicbrainz.org/{}/{entity}", music?.0)
            }
            "deezer" if music.is_some() && numeric(id) => {
                format!("https://www.deezer.com/{}/{id}", music?.1)
            }
            "discogs" if music.is_some() && numeric(id) => {
                format!("https://www.discogs.com/{}/{id}", music?.2)
            }
            "tidal" if music.is_some() && numeric(id) => {
                format!("https://tidal.com/browse/{}/{id}", music?.1)
            }
            _ => return None,
        };
        site(&raw)
    })
}

pub(super) fn youtube(link: &Link) -> Option<&str> {
    let target = link.target.as_ref()?;
    let key = target.value.as_str();
    (target.kind == "video"
        && target.scheme == "youtube"
        && key.len() == 11
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then_some(key)
}

pub(super) fn image(link: &Link) -> Option<String> {
    let tmdb = link
        .image_source
        .as_deref()
        .or(link.target.as_ref().map(|t| t.scheme.as_str()))
        == Some("tmdb");
    for path in [link.image_thumbnail.as_deref(), link.image.as_deref()]
        .into_iter()
        .flatten()
    {
        if tmdb
            && let Some(file) = path.strip_prefix('/')
            && file.len() <= 128
            && !file.contains("..")
            && file
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
            && image_extension(file)
        {
            return Some(format!("https://image.tmdb.org/t/p/w342/{file}"));
        }
        let Some(url) = https(path) else { continue };
        let host = url.host_str()?;
        if host == "coverartarchive.org" {
            let mut segments = url.path_segments()?;
            if let (Some(kind @ ("release" | "release-group")), Some(id)) =
                (segments.next(), segments.next())
                && let Ok(id) = Uuid::parse_str(id)
            {
                return Some(format!("https://coverartarchive.org/{kind}/{id}/front-500"));
            }
        } else if (matches!(
            host,
            "image.tmdb.org"
                | "artworks.thetvdb.com"
                | "static.tvmaze.com"
                | "s4.anilist.co"
                | "media.kitsu.app"
                | "assets.fanart.tv"
                | "i.discogs.com"
                | "resources.tidal.com"
                | "cdn-images.dzcdn.net"
                | "e-cdns-images.dzcdn.net"
                | "i.ytimg.com"
        ) || host.ends_with(".mzstatic.com"))
            && image_extension(url.path())
        {
            return Some(url.into());
        }
    }
    None
}

fn image_extension(file: &str) -> bool {
    file.rsplit_once('.')
        .is_some_and(|(_, ext)| matches!(ext, "jpg" | "jpeg" | "png" | "webp" | "avif"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlisted_resources_reject_open_redirect_routes_and_authority_tricks() {
        assert!(site("https://en.wikipedia.org/wiki/Example").is_some());
        assert!(site("https://open.spotify.com/artist/Abc123").is_some());
        assert!(site("https://music.apple.com/dk/album/example/12345").is_some());
        assert_eq!(
            lastfm_artist("https://www.last.fm/music/Test+Artist").as_deref(),
            Some("Test+Artist")
        );
        for value in [
            "https://open.spotify.com/redirect",
            "https://en.wikipedia.org/wiki/Special%3aRedirect/page/10",
            "https://en.wikipedia.org/wiki/Article?next=http://localhost/",
            "https://music.apple.com.evil.invalid/dk/album/example/12345",
            "https://@open.spotify.com/artist/Abc123",
            "https:///user@open.spotify.com/artist/Abc123",
            "https://open.spotify.com:443/artist/Abc123",
            "https://open.spotify.com\\@elsewhere.invalid/artist/Abc123",
            "http://open.spotify.com/artist/Abc123",
        ] {
            assert!(site(value).is_none(), "{value}");
        }
    }
}
