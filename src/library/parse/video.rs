use super::{Entry, Ids, LazyLock, Path, Regex, dated, name, pattern, stem};

static IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?i)[{\[](tmdb|imdb|anidb|tvdb|tvmaze)[-:= ](tt[0-9]+|[0-9]+)[}\]]")
});
static GROUP: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:\[[^\]]+\]\s*)+"));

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

pub fn episode(path: &Path, anime: bool) -> Option<(Entry, String, Option<i32>)> {
    static SEASON: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)(?:^|[ ._-])(?:s([0-9]{1,3}|(?:19|20)[0-9]{2})[ ._-]*e|([0-9]{1,2})x)([0-9]{1,4}(?:(?:-[ex]?|[ex])[0-9]{1,4})*)\b",
        )
    });
    static ABSOLUTE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)^(.+?)\s+-\s+([0-9]{1,4})(?:v[0-9]+)?\b"));
    static ALSO_ABSOLUTE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^ - ([0-9]{3,4})\b"));
    let file = stem(path);
    let mut entry = Entry {
        ids: path_ids(path),
        ..Default::default()
    };
    let raw = if let Some(c) = SEASON.captures(file) {
        let token = c.get(0)?;
        entry.season = Some(c.get(1).or_else(|| c.get(2))?.as_str().parse().ok()?);
        entry.episodes = numbers(&c[3])?;
        if anime {
            entry.absolute = ALSO_ABSOLUTE
                .captures(&file[token.end()..])
                .and_then(|n| n[1].parse().ok());
        }
        &file[..token.start()]
    } else if anime {
        let c = ABSOLUTE.captures(file)?;
        entry.absolute = Some(c[2].parse().ok()?);
        c.get(1)?.as_str()
    } else {
        return None;
    };
    let (series, year) = dated(raw);
    let file_title = clean(series);
    entry.title = file_title.clone();
    entry.year = year;
    if let Some(folder) = super::series_folder(path) {
        let (prefix, folder_year) = dated(folder);
        let folder_title = clean(prefix);
        if folder_year.is_some()
            || super::generic(&entry.title)
            || super::equal_title(&entry.title, &folder_title)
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
