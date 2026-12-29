use regex::Captures;

use super::{Entry, Ids, LazyLock, Path, Regex, dated, name, pattern, stem};

static IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?i)[{\[](tmdb|imdb|anidb|tvdb|tvmaze)[-:= ](tt[0-9]+|[0-9]+)[}\]]")
});
static GROUP: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:\[[^\]]+\]\s*)+"));
static AIRED: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?:^|[ ._(\[-])(?P<date>(?P<year>(?:19|20)[0-9]{2})(?P<first>[ ._-])(?P<month>[0-9]{2})(?P<second>[ ._-])(?P<day>[0-9]{2}))(?:[ ._)\]-]|$)",
    )
});

// Only a year-month-day date with one separator. Other orders are ambiguous.
fn air_date(c: &Captures<'_>) -> Option<chrono::NaiveDate> {
    if c["first"] != c["second"] {
        return None;
    }
    chrono::NaiveDate::from_ymd_opt(
        c["year"].parse().ok()?,
        c["month"].parse().ok()?,
        c["day"].parse().ok()?,
    )
}

/// An episode named by its air date, such as `Show - 2024-03-15 - Title`. The
/// words before the date must be the name of the series folder. The catalog
/// finds the season and episode in the saved episode lists. Anime series have
/// no lists, so their dated names stay unrecognized.
pub(super) fn aired(path: &Path, anime: bool) -> Option<(Entry, String, Option<i32>)> {
    if anime {
        return None;
    }
    let file = GROUP.replace(stem(path), "");
    let mut dates = AIRED.captures_iter(&file);
    let found = dates.next()?;
    if dates.next().is_some() {
        return None;
    }
    let date = air_date(&found)?;
    let before =
        file[..found.name("date")?.start()].trim_end_matches([' ', '.', '_', '-', '(', '[']);
    let (series, year) = dated(before);
    let file_title = clean(series);
    let (folder, folder_year) = dated(super::series_folder(path)?);
    let title = clean(folder);
    if !file_title.is_empty() && !super::equal_title(&file_title, &title) {
        return None;
    }
    let entry = Entry {
        title,
        year: folder_year.or(year),
        season: path.parent().and_then(season_folder),
        aired: Some(date),
        ids: path_ids(path),
        ..Default::default()
    };
    Some((entry, file_title, year))
}

pub(super) fn path_ids(path: &Path) -> Ids {
    IDENTIFIER
        .captures_iter(&path.to_string_lossy())
        .map(|c| (c[1].to_ascii_lowercase(), c[2].to_ascii_lowercase()))
        .collect()
}

pub(super) fn clean(raw: &str) -> String {
    let value = GROUP.replace(raw, "");
    let value = IDENTIFIER.replace_all(&value, "");
    let value = value.trim_matches([' ', '.', '-', '_']);
    if value.contains(' ') {
        return value.to_owned();
    }
    value
        .replace("..", " .")
        .replace('_', " ")
        .split(' ')
        .map(|word| {
            if word.starts_with('.') {
                word.to_owned()
            } else {
                word.replace('.', " ")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn movie(path: &Path) -> Option<Entry> {
    static PART: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)(?:^|[ ._-])(?:cd|disc|disk|part)[ ._-]*([0-9]{1,2})$"));
    let file = stem(path);
    let (base, year) = dated(file);
    let (parent, folder_year) = dated(name(path.parent()?));
    let use_folder = super::generic(base) && !super::generic(parent);
    let part = PART.captures(file).and_then(|c| c[1].parse().ok());
    Some(Entry {
        title: clean(if use_folder { parent } else { base }),
        year: year.or(folder_year),
        part,
        ids: path_ids(path),
        ..Default::default()
    })
}

/// The edition that a movie's file name gives it in words, such as `Extended`
/// or `Director's Cut`. A title may use the same words, so only the words after
/// the release year or after the folder's title count, and without either only
/// those in brackets or after a dash.
pub fn edition(path: &Path) -> Option<String> {
    static WORDS: LazyLock<Regex> = LazyLock::new(|| {
        pattern(concat!(
            r"(?i)\b(?:director[’']?s?[ ](?:cut|edition)|extended(?:[ ](?:cut|edition|version))?",
            r"|theatrical(?:[ ](?:cut|edition|version|release))?|unrated(?:[ ](?:cut|edition))?",
            r"|uncut|uncensored|remastered|restored|imax(?:[ ](?:enhanced|edition))?|final[ ]cut",
            r"|ultimate[ ](?:cut|edition)|special[ ]edition|collector[’']?s[ ]edition",
            r"|(?:[0-9]{1,3}(?:st|nd|rd|th)[ ])?anniversary(?:[ ]edition)?|redux|despecialized",
            r"|open[ ]matte|fan[ ]?edit|criterion(?:[ ](?:collection|edition))?)\b"
        ))
    });
    static ASIDE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"\[[^\]]*\]|\([^)]*\)|\{[^}]*\}| - .*$"));

    let file = IDENTIFIER.replace_all(stem(path), "");
    let (before, year) = dated(&file);
    let folder = path.parent().map_or("", |folder| dated(name(folder)).0);
    let folder = folder.trim_end_matches([' ', '.', '_', '-', '(', '[']);
    let after_folder = (!folder.is_empty())
        .then(|| file.split_at_checked(folder.len()))
        .flatten()
        .filter(|(start, _)| start.eq_ignore_ascii_case(folder))
        .map(|(_, rest)| rest);
    let tail = if year.is_some() && !before.is_empty() {
        file[before.len()..].to_owned()
    } else if let Some(rest) = after_folder {
        rest.to_owned()
    } else {
        ASIDE
            .find_iter(&file)
            .map(|aside| aside.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut names: Vec<String> = Vec::new();
    for found in WORDS.find_iter(&tail.replace(['.', '_'], " ")) {
        let name = edition_name(found.as_str());
        if !names.contains(&name) {
            names.push(name);
        }
    }
    (!names.is_empty()).then(|| names.join(", "))
}

/// One spelling for each edition, however a file name writes it.
fn edition_name(words: &str) -> String {
    let words = words.to_ascii_lowercase();
    let first = words.split(' ').next().unwrap_or_default();
    match first {
        "extended" => "Extended".into(),
        "theatrical" => "Theatrical".into(),
        "unrated" => "Unrated".into(),
        "uncut" => "Uncut".into(),
        "uncensored" => "Uncensored".into(),
        "remastered" => "Remastered".into(),
        "restored" => "Restored".into(),
        "imax" => "IMAX".into(),
        "final" => "Final Cut".into(),
        "ultimate" if words.ends_with("cut") => "Ultimate Cut".into(),
        "ultimate" => "Ultimate Edition".into(),
        "special" => "Special Edition".into(),
        "redux" => "Redux".into(),
        "despecialized" => "Despecialized".into(),
        "open" => "Open Matte".into(),
        "criterion" => "Criterion".into(),
        _ if first.starts_with("director") => "Director's Cut".into(),
        _ if first.starts_with("collector") => "Collector's Edition".into(),
        _ if first.starts_with("fan") => "Fan Edit".into(),
        "anniversary" => "Anniversary Edition".into(),
        number => format!("{number} Anniversary Edition"),
    }
}

fn numbers(text: &str) -> Option<Vec<i32>> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)(-)?[ex]?([0-9]+)"));
    let mut result = Vec::new();
    for c in NUMBER.captures_iter(text) {
        let n = c[2].parse::<i32>().ok()?;
        if c.get(1).is_some() {
            let start = *result.last()?;
            if n <= start || n - start > 100 {
                return None;
            }
            result.extend(start + 1..=n);
        } else if !result.contains(&n) {
            result.push(n);
        }
    }
    (!result.is_empty()).then_some(result)
}

static ALSO_ABSOLUTE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^ - ([0-9]{3,4})\b"));

// Read the season and episode numbers of an SxxEyy or NxNN token.
fn seasoned(c: &Captures<'_>, file: &str, anime: bool, entry: &mut Entry) -> Option<usize> {
    let token = c.get(0)?;
    entry.season = Some(c.get(1).or_else(|| c.get(2))?.as_str().parse().ok()?);
    entry.episodes = numbers(&c[3])?;
    if anime {
        entry.absolute = ALSO_ABSOLUTE
            .captures(&file[token.end()..])
            .and_then(|n| n[1].parse().ok());
    }
    Some(token.start())
}

// A later season that ends a series name, such as `Title 2nd Season` or
// `Title S2`. Returns the name without it and the season number.
fn later_season(name: &str) -> Option<(&str, i32)> {
    static LATER: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)^(?P<series>.+?)[ ._-]+(?:(?P<nth>[2-9])(?:nd|rd|th) season|season 0?(?P<named>[2-9])|s0?(?P<short>[2-9]))$",
        )
    });
    let c = LATER.captures(name)?;
    let number = c
        .name("nth")
        .or_else(|| c.name("named"))
        .or_else(|| c.name("short"))?;
    Some((c.name("series")?.as_str(), number.as_str().parse().ok()?))
}

// `Title - 05` in an anime library counts from the start of the series, unless
// the folder or the series name gives a season. Returns the series name.
fn anime_dash<'a>(path: &Path, series: &'a str, number: i32, entry: &mut Entry) -> Option<&'a str> {
    static EXTRA: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)(?:^|[ ._-])(?:ova|oad|ncop|nced|specials?)$"));
    let folder = path.parent().and_then(season_folder);
    let (series, season) = match later_season(series) {
        _ if folder == Some(0) => (series, Some(0)),
        _ if EXTRA.is_match(series) => return None,
        Some((_, season)) if folder.is_some_and(|n| n != season) => return None,
        Some((base, season)) => (base, Some(season)),
        // In a later season folder the number can count from either start.
        None if folder.is_some_and(|n| n > 1) => return None,
        None => (series, None),
    };
    if season.is_some() {
        entry.season = season;
        entry.episodes = vec![number];
    } else {
        entry.absolute = Some(number);
    }
    Some(series)
}

// `Title/137.mkv`: an anime file named by its absolute number alone. The name
// must be only the number, directly in the series folder.
fn bare_absolute(path: &Path) -> Option<i32> {
    static BARE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^([0-9]{2,4})(?:v[0-9]{1,2})?$"));
    let digits = BARE.captures(stem(path))?.get(1)?.as_str();
    let number: i32 = digits.parse().ok()?;
    let show = dated(super::series_folder(path)?).0;
    let direct = dated(name(path.parent()?)).0 == show;
    (direct
        && number > 0
        && !matches!(number, 264 | 265 | 266 | 480 | 576 | 720 | 1080 | 2160)
        && !(1900..=2099).contains(&number)
        && clean(show) != digits
        && later_season(show).is_none())
    .then_some(number)
}

/// The number of a `Season N` directory.
pub(super) fn season_folder(path: &Path) -> Option<i32> {
    static FOLDER: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)^season[ ._-]*([0-9]{1,2})(?: *\((?:19|20)[0-9]{2}\))?$"));
    FOLDER.captures(name(path))?[1].parse().ok()
}

// Words that mark a file as something other than a regular episode.
fn special(text: &str) -> bool {
    static WORD: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)\b(?:ova|oad|ona|specials?|ncop|nced|trailer|teaser|preview|movie|film|extra|sample|part|vol|volume|disc|cd|chapter|recap)\b",
        )
    });
    static CODE: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b(?:OP|ED|SP|PV|CM)[0-9]*\b"));
    WORD.is_match(text) || CODE.is_match(text)
}

// Names without a plain SxxEyy, NxNN or anime `Title - 05` form. A wrong
// episode is worse than an unrecognized file, so each rule matches the whole
// name. Returns the part of the name that can hold the series title.
fn loose(path: &Path, anime: bool, entry: &mut Entry) -> Option<String> {
    // What may follow an episode number: an episode title or release tags.
    const TAIL: &str = r"(?: - (?P<title>[^0-9].*)| (?:[0-9]{3,4}p|web|webrip|bluray|bdrip|hdtv|dvdrip|remux|x26[45]|h26[45]|hevc|aac|flac|10bit|8bit|multi|proper|repack)\b.*)?$";
    static VERSIONED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)(?:^|[ ._-])(?:s([0-9]{1,3}|(?:19|20)[0-9]{2})[ ._-]*e|([0-9]{1,2})x)([0-9]{1,4}(?:(?:-[ex]?|[ex])[0-9]{1,4})*)(?:v[0-9]{1,2})?\b",
        )
    });
    static TOKEN: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)s[0-9]{1,4}[ ._-]*e[0-9]|(?:^|[ ._-])[0-9]{1,2}x[0-9]"));
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?:19|20)[0-9]{2}[ ._-][0-9]{1,2}[ ._-][0-9]{1,2}|[0-9]{1,2}[ ._-][0-9]{1,2}[ ._-](?:19|20)[0-9]{2}",
        )
    });
    static TAG: LazyLock<Regex> = LazyLock::new(|| pattern(r"\s*(?:\[[^\]]*\]|\([^)]*\))\s*$"));
    static SPELLED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)^(?:(?P<series>.+?)(?: -)? )?season (?P<season>[0-9]{1,2}),?(?: -)? episode (?P<number>[0-9]{1,3})(?:v[0-9]{1,2})?(?P<rest> .*)?$",
        )
    });
    static MARKED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(&format!(
            r"(?i)^(?:(?P<series>.+?)(?: -)? )?(?:(?:episode|ep)\.? ?(?P<number>[0-9]{{1,3}})|e(?P<short>[0-9]{{2,3}}))(?:v[0-9]{{1,2}})?{TAIL}"
        ))
    });
    static LEADING: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"^(?P<number>[0-9]{1,2})(?:v[0-9]{1,2})?(?:(?: - |\. )(?P<title>[^0-9].*))?$")
    });
    static DASHED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(&format!(
            r"(?i)^(?P<series>.+?) - (?P<number>[0-9]{{1,3}})(?:v[0-9]{{1,2}})?{TAIL}"
        ))
    });
    static SPACED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(&format!(
            r"(?i)^(?P<series>.+?) (?P<number>[0-9]{{1,3}})(?:v[0-9]{{1,2}})?{TAIL}"
        ))
    });
    static EXTRA_TITLE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)^(?:ova|oad|ona|special|ncop|nced|trailer|teaser|preview|sample|extra|recap)$",
        )
    });
    static SEASON_HINT: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)\bs[0-9]{1,2}\b|\bseason\b|\b[0-9]+(?:st|nd|rd|th)\b"));
    static DASHED_END: LazyLock<Regex> = LazyLock::new(|| pattern(r" -(?: [0-9]+)?$"));

    let mut file = GROUP.replace(stem(path), "").into_owned();
    if !file.contains(' ') {
        file = file.replace('_', " ");
    }
    let mut file = file.trim();
    if let Some(c) = VERSIONED.captures(file) {
        let start = seasoned(&c, file, anime, entry)?;
        return Some(file[..start].to_owned());
    }
    if TOKEN.is_match(file) || DATE.is_match(file) {
        return None;
    }
    let mut tags = String::new();
    while let Some(tag) = TAG.find(file) {
        tags.push_str(tag.as_str());
        file = &file[..tag.start()];
    }
    let folder = path.parent().and_then(season_folder);
    // Dots separate words only in a name without spaces. They stay in place
    // for bare numbers, where they can belong to a channel count or codec.
    let words = if file.contains(' ') {
        file.to_owned()
    } else {
        file.replace('.', " ")
    };

    if let Some(c) = SPELLED.captures(&words) {
        let series = c.name("series").map_or("", |m| m.as_str());
        let season = c["season"].parse().ok()?;
        let rest = c.name("rest").map_or("", |m| m.as_str()).trim_start();
        let lower = rest.to_ascii_lowercase();
        let more = lower
            .trim_start_matches(['-', ' '])
            .starts_with(|c: char| c.is_ascii_digit())
            || ["&", "+", "and ", "to "]
                .iter()
                .any(|word| lower.starts_with(word));
        if more || folder.is_some_and(|n| n != season) || special(series) || special(&tags) {
            return None;
        }
        entry.season = Some(season);
        entry.episodes = vec![c["number"].parse().ok()?];
        return Some(series.to_owned());
    }

    if anime
        && folder.is_none()
        && let Some(number) = bare_absolute(path)
    {
        entry.absolute = Some(number);
        return Some(String::new());
    }

    let marked = MARKED.captures(&words);
    let (c, explicit) = if let Some(c) = marked {
        (c, true)
    } else if let Some(c) = LEADING.captures(file) {
        folder?;
        (c, false)
    } else {
        (
            DASHED.captures(file).or_else(|| SPACED.captures(file))?,
            false,
        )
    };
    let digits = c.name("number").or_else(|| c.name("short"))?.as_str();
    let number: i32 = digits.parse().ok()?;
    let series = c.name("series").map_or("", |m| m.as_str());
    let title = c.name("title").map_or("", |m| m.as_str());
    let show = super::series_folder(path).map(|folder| dated(folder).0);
    if number == 0
        || matches!(number, 264 | 265 | 266 | 480 | 576 | 720)
        || special(series)
        || special(&tags)
        || EXTRA_TITLE.is_match(title)
        || SEASON_HINT.is_match(series)
        || DASHED_END.is_match(series)
    {
        return None;
    }
    let confirmed = show.is_some_and(|show| super::equal_title(show, series));
    let leading = c.name("series").is_none() && !explicit;
    if leading {
        // `24 - Pilot` under the series `24` starts with the title.
        let above = path.parent().and_then(Path::parent).map(name)?;
        let prefix: String = above.chars().take_while(char::is_ascii_digit).collect();
        if prefix.parse() == Ok(number) {
            return None;
        }
    }
    // A number after only a space can belong to the title, such as `Ben 10`.
    let dashed = file[..c.name("number").map_or(0, |m| m.start())].ends_with(" - ");
    if !explicit && !leading && !dashed {
        let padded = digits.len() == 2 && digits.starts_with('0');
        let whole = format!("{series} {digits}");
        if !(padded || digits.len() > 1 && confirmed)
            || show.is_some_and(|show| super::equal_title(show, &whole))
        {
            return None;
        }
    }
    if !leading && !dashed && series.ends_with(|c: char| c.is_ascii_digit()) && !confirmed {
        return None;
    }
    match folder {
        Some(season) if explicit || leading || !anime => {
            if !explicit && digits.len() > 2 {
                return None;
            }
            entry.season = Some(season);
            entry.episodes = vec![number];
        }
        // In a later season of an anime, a trailing number can count from the
        // start of the season or of the series.
        None | Some(1) if anime => {
            if show.is_some_and(|show| SEASON_HINT.is_match(show)) {
                return None;
            }
            entry.absolute = Some(number);
        }
        _ => return None,
    }
    Some(series.to_owned())
}

pub fn episode(path: &Path, anime: bool) -> Option<(Entry, String, Option<i32>)> {
    static SEASON: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)(?:^|[ ._-])(?:s([0-9]{1,3}|(?:19|20)[0-9]{2})[ ._-]*e|([0-9]{1,2})x)([0-9]{1,4}(?:(?:-[ex]?|[ex])[0-9]{1,4})*)\b",
        )
    });
    static ABSOLUTE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)^(.+?)\s+-\s+([0-9]{1,4})(?:v[0-9]+)?\b"));
    let file = stem(path);
    let mut entry = Entry {
        ids: path_ids(path),
        ..Default::default()
    };
    // The season came from a marker in the name, such as `Title S2 - 05`.
    let mut marked = false;
    let raw = if let Some(c) = SEASON.captures(file) {
        let start = seasoned(&c, file, anime, &mut entry)?;
        file[..start].to_owned()
    } else if let Some(c) = anime
        .then(|| ABSOLUTE.captures(file))
        .flatten()
        // `Title - 2026.12.20` is a date, not episode 2026.
        .filter(|c| {
            let number = c.get(2).map_or(0, |m| m.start());
            !AIRED.captures_iter(file).any(|date| {
                date.name("date").is_some_and(|m| m.start() == number) && air_date(&date).is_some()
            })
        })
    {
        let series = c.get(1)?.as_str();
        let raw = anime_dash(path, series, c[2].parse().ok()?, &mut entry)?;
        marked = entry.season.is_some_and(|season| season > 0);
        raw.to_owned()
    } else {
        loose(path, anime, &mut entry)?
    };
    let (series, year) = dated(&raw);
    let file_title = clean(series);
    entry.title = file_title.clone();
    entry.year = year;
    if let Some(folder) = super::series_folder(path) {
        let (prefix, folder_year) = dated(folder);
        let folder_title = clean(prefix);
        // A folder of a later season carries that season's name and year.
        let later = marked && later_season(&folder_title).is_some();
        if !later
            && (folder_year.is_some()
                || super::generic(&entry.title)
                || super::equal_title(&entry.title, &folder_title))
        {
            entry.title = folder_title;
            entry.year = folder_year.or(entry.year);
        }
    }
    Some((entry, file_title, year))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn season_zero_ranges_and_absolute_orders() {
        for (file, season, episodes, absolute) in [
            ("Pilot.S00E01.mkv", Some(0), vec![1], None),
            ("Slow Horses - S01E01E02.mkv", Some(1), vec![1, 2], None),
            ("Sherlock.S01E01-E03.mkv", Some(1), vec![1, 2, 3], None),
            ("Sherlock.S01E01-03.mkv", Some(1), vec![1, 2, 3], None),
            ("Sherlock.S01E01E02E03.mkv", Some(1), vec![1, 2, 3], None),
            ("Series.2x08-09.mkv", Some(2), vec![8, 9], None),
            (
                "86 Eighty Six - S01E03 - 003.mkv",
                Some(1),
                vec![3],
                Some(3),
            ),
            (
                "[Group] Yamato 2 - 24v2 [1080p].mkv",
                None,
                vec![],
                Some(24),
            ),
        ] {
            let (e, _, _) = episode(Path::new(file), true).unwrap();
            assert_eq!(
                (e.season, e.episodes, e.absolute),
                (season, episodes, absolute),
                "{file}"
            );
        }
        for file in [
            "Show.S01E05-01.mkv",
            "Show.S01E01-E9000.mkv",
            "Show.1920x1080.mkv",
        ] {
            assert!(episode(Path::new(file), false).is_none());
        }
    }
    #[test]
    fn years_in_titles_are_not_the_release_year() {
        let film = movie(Path::new("Blade Runner 2049 (2017) {imdb-tt1856101}.mkv")).unwrap();
        assert_eq!(
            (film.title.as_str(), film.year),
            ("Blade Runner 2049", Some(2017))
        );
        assert_eq!(film.ids["imdb"], "tt1856101");
    }
}
