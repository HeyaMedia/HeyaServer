//! NFO files in the common form of Kodi and Jellyfin, written so that Heya can
//! read everything back. Nothing about people who use Heya is in them.
use std::{fmt::Write, ops::Range};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::sidecar;

/// A file of ours ends with one comment: `<!-- heya:1 confirmed:no sha256:… -->`.
/// The hash is that of everything before the comment.
const COMMENT: &str = "<!-- heya:1 ";

/// One element of an NFO.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Field {
    name: &'static str,
    /// The kind of a `uniqueid`, such as `imdb`.
    id: Option<&'static str>,
    text: String,
}

/// What is said about one title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Nfo {
    root: &'static str,
    fields: Vec<Field>,
    /// The rating of IMDb and its number of votes.
    rating: Option<(String, Option<String>)>,
    /// A person chose the match.
    confirmed: bool,
}

/// Whether a text is one that Heya wrote and nobody changed. The value says
/// whether a person confirmed the match.
pub(crate) fn ours(text: &str) -> Option<bool> {
    let (body, comment) = text.rsplit_once(COMMENT)?;
    let comment = comment.trim_end().strip_suffix(" -->")?;
    let (confirmed, hash) = comment.split_once(' ')?;
    let confirmed = match confirmed {
        "confirmed:yes" => true,
        "confirmed:no" => false,
        _ => return None,
    };
    (hash.strip_prefix("sha256:")? == hex::encode(Sha256::digest(body))).then_some(confirmed)
}

/// Text that XML 1.0 can hold.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.trim().chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' => out.push(c),
            '\u{fffe}' | '\u{ffff}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl Field {
    fn xml(&self) -> String {
        let (name, text) = (self.name, escape(&self.text));
        match self.id {
            Some(id) => format!("<{name} type=\"{id}\">{text}</{name}>"),
            None => format!("<{name}>{text}</{name}>"),
        }
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "edits come with the queue"))]
    fn matches(&self, node: roxmltree::Node<'_, '_>) -> bool {
        node.has_tag_name(self.name)
            && self.id.is_none_or(|id| {
                node.attribute("type")
                    .is_some_and(|kind| kind.eq_ignore_ascii_case(id))
            })
    }
}

/// What an element is about, however the program that wrote it spells it.
fn topic(name: &str, id: Option<&str>) -> String {
    let name = if name == "uniqueid" {
        id.unwrap_or("")
    } else {
        name
    };
    let name = name.to_ascii_lowercase();
    match &name[..] {
        "premiered" | "aired" | "releasedate" => "date".into(),
        other => sidecar::id_key(other).map_or(name, str::to_owned),
    }
}

/// Topics that say which title a file is about. The release of an album is not
/// one of them, because one album has several.
const IDENTITY: [&str; 10] = [
    "imdb",
    "tmdb",
    "tvdb",
    "tvmaze",
    "anidb",
    "musicbrainz_artist",
    "musicbrainz_release_group",
    "season",
    "seasonnumber",
    "episode",
];

/// Lines for new fields before the end of the root element.
fn append(text: &str, root: Range<usize>, lines: String) -> Result<(Range<usize>, String)> {
    let end = text[root.clone()]
        .rfind("</")
        .context("the NFO has no place for a field")?
        + root.start;
    Ok((end..end, lines))
}

/// Make the changes, which do not overlap, and look at the result once more.
fn change(text: &str, mut changes: Vec<(Range<usize>, String)>) -> Result<String> {
    let mut out = text.to_owned();
    changes.sort_by_key(|(range, _)| range.start);
    for (range, new) in changes.into_iter().rev() {
        out.replace_range(range, &new);
    }
    roxmltree::Document::parse(&out).context("the changed NFO is not valid XML")?;
    Ok(out)
}

fn rating_xml((value, votes): &(String, Option<String>)) -> String {
    let votes = votes.as_ref().map_or_else(String::new, |votes| {
        format!("      <votes>{}</votes>\n", escape(votes))
    });
    format!(
        "  <ratings>\n    <rating name=\"imdb\" max=\"10\" default=\"true\">\n      <value>{}</value>\n{votes}    </rating>\n  </ratings>\n",
        escape(value)
    )
}

/// The file for one title, or for all episodes that one video holds.
pub(crate) fn document(parts: &[Nfo]) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n");
    for nfo in parts {
        // Writing to a string cannot fail.
        let _ = writeln!(out, "<{}>", nfo.root);
        for field in &nfo.fields {
            let _ = writeln!(out, "  {}", field.xml());
        }
        if let Some(rating) = &nfo.rating {
            out.push_str(&rating_xml(rating));
        }
        let _ = writeln!(out, "</{}>", nfo.root);
    }
    let confirmed = parts.iter().all(|nfo| nfo.confirmed);
    let hash = hex::encode(Sha256::digest(&out));
    let confirmed = if confirmed { "yes" } else { "no" };
    let _ = writeln!(out, "{COMMENT}confirmed:{confirmed} sha256:{hash} -->");
    out
}

impl Nfo {
    /// Put these fields into an NFO that somebody else wrote. Everything else
    /// in it stays as it is, byte for byte. `only` names the elements to set.
    #[cfg_attr(not(test), expect(dead_code, reason = "edits come with the queue"))]
    pub(crate) fn merge(&self, text: &str, only: &[&str]) -> Result<String> {
        let doc = roxmltree::Document::parse(text).context("the NFO is not valid XML")?;
        let root = doc.root_element();
        ensure!(
            root.has_tag_name(self.root),
            "the NFO is about something else"
        );
        let mut fields: Vec<&Field> = self
            .fields
            .iter()
            .filter(|field| only.contains(&field.name))
            .collect();
        let mut changes: Vec<(Range<usize>, String)> = Vec::new();
        for node in root.children().filter(roxmltree::Node::is_element) {
            // A value of its own for each: the first takes the place of the
            // first that is there, and what is left over goes.
            if let Some(at) = fields.iter().position(|field| field.matches(node)) {
                changes.push((node.range(), fields.remove(at).xml()));
            } else if self
                .fields
                .iter()
                .any(|field| only.contains(&field.name) && field.matches(node))
            {
                let start = text[..node.range().start]
                    .trim_end_matches([' ', '\t'])
                    .len();
                let start = text[..start].strip_suffix('\n').map_or(start, str::len);
                changes.push((start..node.range().end, String::new()));
            }
        }
        if !fields.is_empty() {
            let lines = fields
                .iter()
                .map(|field| format!("  {}\n", field.xml()))
                .collect();
            changes.push(append(text, root.range(), lines)?);
        }
        change(text, changes)
    }

    /// Add what is missing in an NFO that somebody else wrote, and change no
    /// value in it. `None` when nothing is missing. A file that names another
    /// title than Heya does is refused.
    pub(crate) fn complete(&self, text: &str) -> Result<Option<String>> {
        let doc = roxmltree::Document::parse(text).context("the NFO is not valid XML")?;
        let root = doc.root_element();
        ensure!(
            root.has_tag_name(self.root),
            "the NFO is about something else"
        );
        let about =
            |node: roxmltree::Node<'_, '_>| topic(node.tag_name().name(), node.attribute("type"));
        // An element without text or further elements holds no value.
        let (mut empty, filled): (Vec<_>, Vec<_>) = root
            .children()
            .filter(roxmltree::Node::is_element)
            .partition(|node| {
                node.children().all(|child| {
                    !child.is_element() && child.text().is_none_or(|text| text.trim().is_empty())
                })
            });
        let mut missing = Vec::new();
        for field in &self.fields {
            let topic = topic(field.name, field.id);
            let theirs: Vec<_> = filled
                .iter()
                .filter(|node| about(**node) == topic)
                .filter_map(|node| node.text())
                .collect();
            let same = |value: &&str| {
                let (value, ours) = (value.trim(), field.text.trim());
                match (value.parse::<u64>(), ours.parse::<u64>()) {
                    (Ok(value), Ok(ours)) => value == ours,
                    _ => value.eq_ignore_ascii_case(ours),
                }
            };
            ensure!(
                theirs.is_empty() || !IDENTITY.contains(&&topic[..]) || theirs.iter().any(same),
                "the NFO names another title: {topic}"
            );
            if !filled.iter().any(|node| about(*node) == topic) {
                missing.push((topic, field));
            }
        }
        let mut changes = Vec::new();
        let mut lines = String::new();
        for (topic, field) in missing {
            // Take the place of an element that was left empty.
            if let Some(at) = empty.iter().position(|node| about(*node) == topic) {
                changes.push((empty.remove(at).range(), field.xml()));
            } else {
                let _ = writeln!(lines, "  {}", field.xml());
            }
        }
        if let Some(rating) = &self.rating
            && !root
                .children()
                .any(|node| node.has_tag_name("ratings") || node.has_tag_name("rating"))
        {
            lines.push_str(&rating_xml(rating));
        }
        if !lines.is_empty() {
            changes.push(append(text, root.range(), lines)?);
        }
        if changes.is_empty() {
            return Ok(None);
        }
        change(text, changes).map(Some)
    }

    /// Everything that Heya knows about a title. `None` for kinds without NFO
    /// and for titles without a match, which have nothing to say.
    pub(crate) async fn load(pool: &PgPool, id: Uuid) -> Result<Option<Self>> {
        let Some(row) = sqlx::query_as::<_, Row>(
            "SELECT e.kind,e.display_title AS title,e.year,
                    to_char(e.release_date,'YYYY-MM-DD') AS date,
                    coalesce(se.season_number,ps.season_number) AS season,ep.episode_number AS episode,
                    CASE e.kind WHEN 'season' THEN p.display_title WHEN 'episode' THEN g.display_title
                                WHEN 'album' THEN p.display_title END AS above,
                    s.status,
                    EXISTS(SELECT FROM audit_log a WHERE a.action='metadata.selected'
                           AND a.object_key=e.id::text) AS confirmed
             FROM entities e
             JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
             LEFT JOIN entities p ON p.id=e.parent_id
             LEFT JOIN entities g ON g.id=p.parent_id
             LEFT JOIN tv_series s ON s.id=e.id
             LEFT JOIN tv_seasons se ON se.id=e.id
             LEFT JOIN tv_episodes ep ON ep.id=e.id
             LEFT JOIN tv_seasons ps ON ps.id=e.parent_id
             WHERE e.id=$1 AND e.available",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?
        else {
            return Ok(None);
        };
        // Values that a person set in Heya come first, as on the page.
        let details: Vec<(String, String)> = sqlx::query_as(
            "SELECT key,value FROM entities_details WHERE entity_id=$1
             AND octet_length(value)<=16384 ORDER BY key,ordinal",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        Ok(row.nfo(&details))
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    kind: String,
    title: String,
    year: Option<i32>,
    date: Option<String>,
    season: Option<i32>,
    episode: Option<i32>,
    /// The show of a season or episode, or the artist of an album.
    above: Option<String>,
    status: Option<String>,
    confirmed: bool,
}

impl Row {
    fn nfo(self, details: &[(String, String)]) -> Option<Nfo> {
        let (root, title, date, plot) = match self.kind.as_str() {
            "movie" => ("movie", "title", "premiered", "plot"),
            "series" => ("tvshow", "title", "premiered", "plot"),
            "season" => ("season", "title", "premiered", "plot"),
            "episode" => ("episodedetails", "title", "aired", "plot"),
            "artist" => ("artist", "name", "", "biography"),
            "album" => ("album", "title", "releasedate", "review"),
            _ => return None,
        };
        let all = |key: &'static str| {
            details
                .iter()
                .filter(move |(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        let mut fields = Vec::new();
        let mut add = |name: &'static str, id: Option<&'static str>, text: Option<String>| {
            if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                fields.push(Field { name, id, text });
            }
        };
        add(title, None, Some(self.title));
        match self.kind.as_str() {
            "season" | "episode" => add("showtitle", None, self.above),
            "album" => {
                add("artist", None, self.above.clone());
                add("albumartist", None, self.above);
            }
            _ => {}
        }
        let number = |number: Option<i32>| number.map(|number| number.to_string());
        match self.kind.as_str() {
            "season" => add("seasonnumber", None, number(self.season)),
            "episode" => {
                add("season", None, number(self.season));
                add("episode", None, number(self.episode));
            }
            _ => {}
        }
        add("originaltitle", None, all("original_title").next());
        if self.kind != "artist" {
            add("year", None, number(self.year));
            add(date, None, self.date);
        }
        add(plot, None, all("overview").next());
        add("tagline", None, all("tagline").next());
        add("mpaa", None, all("content_rating").next());
        add("status", None, self.status);
        for (key, name) in [
            ("genre", "genre"),
            ("keyword", "tag"),
            ("country", "country"),
            ("network", "studio"),
            ("studio", "studio"),
            ("label", "label"),
        ] {
            for value in all(key) {
                add(name, None, Some(value));
            }
        }
        for id in ["imdb", "tmdb", "tvdb", "tvmaze", "anidb"] {
            add("uniqueid", Some(id), all(id).next());
        }
        // The names that both programs read. An album of MusicBrainz is a
        // release, and what Heya calls an album is a release group.
        match self.kind.as_str() {
            "artist" => add("musicBrainzArtistID", None, all("musicbrainz").next()),
            "album" => {
                add(
                    "musicbrainzalbumid",
                    None,
                    all("musicbrainz_release").next(),
                );
                add("musicbrainzreleasegroupid", None, all("musicbrainz").next());
            }
            _ => {}
        }
        Some(Nfo {
            root,
            fields,
            rating: all("rating_imdb")
                .next()
                .map(|value| (value, all("rating_votes").next())),
            confirmed: self.confirmed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str) -> Row {
        Row {
            kind: kind.into(),
            title: "Rock & Roll <3".into(),
            year: Some(2024),
            date: Some("2024-05-17".into()),
            season: None,
            episode: None,
            above: None,
            status: None,
            confirmed: false,
        }
    }

    fn details(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect()
    }

    #[test]
    fn what_is_written_is_read_back() {
        let nfo = row("movie")
            .nfo(&details(&[
                ("genre", "Music"),
                ("genre", "Drama"),
                ("imdb", "tt0000042"),
                ("overview", "Two\nlines \u{1}\"here\""),
                ("rating_imdb", "7.5"),
                ("tmdb", "42"),
            ]))
            .unwrap();
        let text = document(&[nfo]);
        let hints = sidecar::parse(&text, false).unwrap();
        assert_eq!(hints.title.as_deref(), Some("Rock & Roll <3"));
        assert_eq!(hints.year, Some(2024));
        assert_eq!(hints.genres, ["Music", "Drama"]);
        assert_eq!(hints.plot.as_deref(), Some("Two\nlines \"here\""));
        assert_eq!(hints.rating_imdb.as_deref(), Some("7.5"));
        assert_eq!(
            (&hints.ids["imdb"][..], &hints.ids["tmdb"][..]),
            ("tt0000042", "42")
        );

        assert_eq!(ours(&text), Some(false));
        assert_eq!(ours(&text.replace("Drama", "Comedy")), None);
        assert_eq!(ours(&text.replace("confirmed:no", "confirmed:maybe")), None);
        assert_eq!(ours("<movie/>"), None);
    }

    #[test]
    fn a_video_with_two_episodes_names_both() {
        let part = |number| {
            let mut row = row("episode");
            (row.season, row.episode) = (Some(2), Some(number));
            row.nfo(&[]).unwrap()
        };
        let text = document(&[part(4), part(5)]);
        let hints = sidecar::parse(&text, false).unwrap();
        assert_eq!((hints.season, hints.episodes), (Some(2), vec![4, 5]));
        assert_eq!(ours(&text), Some(false));
    }

    #[test]
    fn a_file_of_somebody_else_keeps_everything_else() {
        let theirs = "<?xml version=\"1.0\"?>\n<movie>\n  <title>Old</title>\n  <!-- mine -->\n  <genre>A</genre>\n  <genre>B</genre>\n  <genre>C</genre>\n  <own x='1'>stays</own>\n  <uniqueid type=\"tmdb\">1</uniqueid>\n</movie>\n<!-- end -->\n";
        let nfo = row("movie")
            .nfo(&details(&[
                ("genre", "D"),
                ("genre", "E"),
                ("imdb", "tt0000042"),
                ("tagline", "Loud"),
                ("tmdb", "42"),
            ]))
            .unwrap();
        let merged = nfo.merge(theirs, &["title", "genre", "uniqueid"]).unwrap();
        assert_eq!(
            merged,
            "<?xml version=\"1.0\"?>\n<movie>\n  <title>Rock &amp; Roll &lt;3</title>\n  <!-- mine -->\n  <genre>D</genre>\n  <genre>E</genre>\n  <own x='1'>stays</own>\n  <uniqueid type=\"tmdb\">42</uniqueid>\n  <uniqueid type=\"imdb\">tt0000042</uniqueid>\n</movie>\n<!-- end -->\n"
        );
        // It stays a file of the other program.
        assert_eq!(ours(&merged), None);
        assert!(nfo.merge("<tvshow/>", &["title"]).is_err());
        assert!(nfo.merge("<movie>", &["title"]).is_err());
    }

    #[test]
    fn a_shared_file_gets_only_what_is_missing() {
        let nfo = row("movie")
            .nfo(&details(&[
                ("genre", "Drama"),
                ("imdb", "tt0000042"),
                ("overview", "What happens"),
                ("rating_imdb", "7.5"),
                ("tagline", "Loud"),
                ("tmdb", "42"),
            ]))
            .unwrap();
        let theirs = "\u{feff}<?xml version=\"1.0\"?>\r\n<movie>\r\n  <title>Their title</title>\r\n  <plot />\r\n  <tmdbid>42</tmdbid>\r\n  <genre>Music</genre>\r\n  <own>stays</own>\r\n</movie>\r\n";
        let text = nfo.complete(theirs).unwrap().unwrap();
        for kept in [
            "<title>Their title</title>",
            "<genre>Music</genre>",
            "<own>stays</own>",
        ] {
            assert!(text.contains(kept), "{kept}");
        }
        assert!(text.contains("  <plot>What happens</plot>\r\n  <tmdbid>42</tmdbid>"));
        assert!(!text.contains("Rock") && !text.contains("Drama") && !text.contains("\"tmdb\""));
        for added in [
            "<uniqueid type=\"imdb\">tt0000042</uniqueid>",
            "<tagline>Loud</tagline>",
        ] {
            assert!(text.contains(added), "{added}");
        }
        assert_eq!(ours(&text), None);
        // The second time nothing is left to add.
        assert_eq!(nfo.complete(&text).unwrap(), None);

        // A file about another film is left alone.
        let other = theirs.replace("<tmdbid>42<", "<tmdbid>43<");
        assert!(nfo.complete(&other).is_err());
    }

    #[test]
    fn another_release_of_the_same_album_is_no_other_album() {
        let group = "11111111-1111-4111-8111-111111111111";
        let nfo = row("album")
            .nfo(&details(&[
                ("musicbrainz", group),
                (
                    "musicbrainz_release",
                    "22222222-2222-4222-8222-222222222222",
                ),
            ]))
            .unwrap();
        let release = "<album><musicbrainzalbumid>33333333-3333-4333-8333-333333333333</musicbrainzalbumid></album>";
        let text = nfo.complete(release).unwrap().unwrap();
        assert!(text.contains("33333333") && !text.contains("22222222") && text.contains(group));
        let other = release.replace("albumid>", "releasegroupid>");
        assert!(nfo.complete(&other).is_err());
    }
}
