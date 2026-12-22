use super::{Binding, Child, Parent};
use heya_metadata_client::api::{Claims, Credit, Detail, Link, Record};

fn name(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('’', "'")
        .to_lowercase()
}

fn matches_name(value: &str, names: impl IntoIterator<Item = impl AsRef<str>>) -> bool {
    let value = name(value);
    !value.is_empty() && names.into_iter().any(|other| value == name(other.as_ref()))
}

pub(super) fn title(value: &str, link: &Link) -> bool {
    matches_name(
        value,
        std::iter::once(&link.title).chain(link.titles.values()),
    )
}

fn credit(value: &str, credits: &[Credit]) -> bool {
    let Some(last) = credits.last() else {
        return false;
    };
    let joined = credits
        .iter()
        .map(|c| format!("{}{}", c.name, c.join_phrase))
        .collect::<String>();
    if last.name.trim().is_empty() {
        return false;
    }
    if matches_name(value, [joined]) {
        return true;
    }
    // Scanned performers are joined alphabetically. Compare whole names so
    // a band containing an ampersand is never split into invented artists.
    if credits.len() < 2 || credits.iter().any(|c| c.name.trim().is_empty()) {
        return false;
    }
    let mut names: Vec<_> = credits.iter().map(|c| c.name.trim()).collect();
    let credited = names.join(" & ");
    names.sort_by_key(|name| name.to_lowercase());
    matches_name(value, [credited, names.join(" & ")])
}

fn recorded_name(value: &str, record: &Record) -> bool {
    matches_name(
        value,
        std::iter::once(&record.title)
            .chain(record.original_title.iter())
            .chain(&record.aliases),
    )
}

fn artist(value: &str, record: &Record, link: &Link) -> bool {
    if !recorded_name(value, record) {
        return false;
    }
    if let [single] = link.credits.as_slice()
        && let (Some(known), Some(actual)) = (record.ids.get("musicbrainz"), single.id.as_ref())
        && known != actual
    {
        return false;
    }
    if link.credits.is_empty() || credit(value, &link.credits) {
        return true;
    }
    // Local artist names can differ from the credited name for a verified ID.
    matches!(link.credits.as_slice(), [c] if c.id.as_ref().is_some_and(|id|
        record.ids.get("musicbrainz") == Some(id)))
}

fn absolute(link: &Link, n: i32) -> bool {
    n > 0
        && link
            .placements
            .iter()
            .any(|p| p.absolute.as_deref().and_then(|label| label.parse().ok()) == Some(n))
}

fn agrees_with_absolute(link: &Link, n: i32) -> bool {
    n > 0 && (absolute(link, n) || link.placements.iter().all(|p| p.absolute.is_none()))
}

fn episode(parent: &Parent, child: &Child, link: &Link) -> bool {
    let Some(n) = child.number.filter(|n| *n > 0) else {
        return false;
    };
    let slot = if parent.number.is_none() {
        matches!(link.relation.as_str(), "episode" | "placement") && absolute(link, n)
    } else {
        link.relation == "episode"
            && link.position == Some(n)
            && child.absolute.is_none_or(|a| agrees_with_absolute(link, a))
    };
    if !slot {
        return false;
    }
    if child.title == format!("Episode {n}") || title(&child.title, link) {
        return true;
    }
    // An edition with split segments can share a slot with a double episode.
    // Require corroboration before relaxing title spelling or part notation.
    let local = episode_title(&child.title);
    let corroborated = child.absolute.is_some_and(|a| absolute(link, a))
        || child
            .duration_ms
            .zip(link.duration_ms)
            .is_some_and(|(a, b)| a > 0 && b > 0 && a.abs_diff(b) <= (b as u64 / 12).min(90_000));
    !local.is_empty()
        && std::iter::once(&link.title)
            .chain(link.titles.values())
            .any(|candidate| {
                let other = episode_title(candidate);
                local == other
                    || (corroborated
                        && (episode_words(&local) == episode_words(&other)
                            || joined_spelling(&local, &other)
                            || translated_title(&child.title, candidate)
                            || translated_title(candidate, &child.title)
                            || arc_title(&child.title, &other)))
            })
}

// Allow a single compound word to be written as two words at the same
// confirmed slot. Numbers, initials and word order remain significant.
fn joined_spelling(left: &str, right: &str) -> bool {
    let (one, two) = if left.contains(' ') {
        (right, left)
    } else {
        (left, right)
    };
    one.chars().count() >= 8
        && one.chars().all(char::is_alphabetic)
        && two.split_once(' ').is_some_and(|(a, b)| {
            a.chars().count() >= 3 && b.chars().count() >= 3 && one.strip_prefix(a) == Some(b)
        })
}

// A story arc can number otherwise distinct titles. Only accept a bare
// title at the same slot with runtime or absolute-order evidence.
fn arc_title(local: &str, other: &str) -> bool {
    let Some((base, part)) = local.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) else {
        return false;
    };
    part.parse::<u8>().is_ok_and(|n| (1..=20).contains(&n))
        && other.chars().count() >= 5
        && !other.starts_with("episode ")
        && !other.ends_with(|c: char| c.is_ascii_digit())
        && episode_title(base) == other
}

// “Anubis, Part 2” and “Anubis (2)” are the same title. Keep all digits,
// including part numbers, and never drop edition words such as “special”.
pub(super) fn episode_words(value: &str) -> Vec<&str> {
    let mut words: Vec<_> = value.split_whitespace().collect();
    if words.len() > 1 && matches!(words[0], "a" | "an") {
        words.remove(0);
    }
    if words.len() >= 3 && words.last().is_some_and(|n| n.parse::<u16>().is_ok()) {
        let part = words.len() - 2;
        if matches!(words[part], "part" | "pt") {
            words.remove(part);
        }
    }
    for word in &mut words {
        if *word == "grey" {
            *word = "gray";
        }
    }
    words
}

// Some providers append a translated title in parentheses. Keep numbered
// parts and editions distinct, and only compare these aliases in a confirmed
// season slot with independent timing or absolute-order evidence.
fn translated_title(local: &str, remote: &str) -> bool {
    let Some((original, translation)) = remote.strip_suffix(')').and_then(|s| s.rsplit_once(" ("))
    else {
        return false;
    };
    if original.trim().is_empty()
        || translation.chars().any(|c| c.is_numeric())
        || translation.split_whitespace().any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "special" | "part" | "pt" | "edition" | "cut" | "extended" | "uncut" | "version"
            )
        })
    {
        return false;
    }
    let fold = |value: &str| {
        episode_title(&value.replace(['ʻ', '‘', 'ʼ', '\u{304}'], ""))
            .replace('ā', "a")
            .replace('ē', "e")
            .replace('ī', "i")
            .replace('ō', "o")
            .replace('ū', "u")
    };
    let key = fold(local);
    // A single word can be the translated name. It cannot be discarded
    // as a suffix because it might identify an edition or a numbered part.
    key.chars().count() >= 4
        && (key == fold(translation)
            || (translation.split_whitespace().count() >= 2 && key == fold(original)))
}

pub(super) fn episode_title(value: &str) -> String {
    // A crossover may be labelled “(III)” in TMDb and “(3)” on disk.
    // Convert only a trailing parenthesized numeral and preserve its value.
    const PARTS: [&str; 10] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X"];
    let normalized = if let Some((title, part)) = value
        .trim()
        .strip_suffix(')')
        .and_then(|text| text.rsplit_once(" ("))
        && !title.is_empty()
        && let Some(index) = PARTS.iter().position(|&roman| roman == part)
    {
        name(&format!("{title} {}", index + 1))
    } else {
        name(value)
    };
    normalized
        .strip_prefix("the ")
        .unwrap_or(&normalized)
        .replace(['\'', '’'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn track_credit(name: &str, credits: &[Credit], artist: Option<&Record>) -> bool {
    // A translated credit must still point to the exact matched artist.
    // Never use the album artist to fill missing or multiple track credits.
    if let (Some(record), [single]) = (artist, credits)
        && matches!(record.detail, Detail::Artist(_))
        && recorded_name(name, record)
        && let (Some(known), Some(actual)) = (record.ids.get("musicbrainz"), single.id.as_ref())
    {
        return !known.is_empty() && known == actual && recorded_name(&single.name, record);
    }
    credit(name, credits)
}

fn track(child: &Child, link: &Link, artist: Option<&Record>) -> bool {
    track_slot(child, link, artist) && title(&child.title, link)
}

/// Whether two lengths can belong to one song, once its title or code and its
/// place on the album agree. Rips add silence, and sources measure differently.
pub(in crate::metadata) fn near(a: i64, b: i64) -> bool {
    a > 0 && b > 0 && a.abs_diff(b) <= (a.unsigned_abs() / 10).max(3_000)
}

fn track_slot(child: &Child, link: &Link, artist: Option<&Record>) -> bool {
    matches!(link.relation.as_str(), "track" | "store_track")
        && child.disc.is_some_and(|n| {
            n > 0
                && (link.medium == Some(n)
                    || (n == 1
                        && link.medium.is_none()
                        && link.relation == "store_track"
                        && child
                            .duration_ms
                            .zip(link.duration_ms)
                            .is_some_and(|(a, b)| near(a, b))))
        })
        && child.number.is_some_and(|n| {
            n > 0
                && link.position == Some(n)
                && link
                    .track_number
                    .as_deref()
                    .and_then(|v| v.parse::<i32>().ok())
                    .is_none_or(|v| v == n)
        })
        && child
            .creator
            .as_deref()
            .is_some_and(|name| track_credit(name, &link.credits, artist))
}

// Keep edition qualifiers and word boundaries while accepting punctuation
// differences such as “Hello Dolly!” and “Hello, Dolly!”.
fn album_title(local: &str, link: &Link) -> bool {
    fn words(value: &str) -> String {
        value
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    }
    let key = words(local);
    title(local, link)
        || (!key.is_empty()
            && std::iter::once(&link.title)
                .chain(link.titles.values())
                .any(|name| words(name) == key))
}

fn album(parent: &Parent, child: &Child, link: &Link) -> bool {
    matches!(
        link.relation.as_str(),
        "release_group" | "release" | "store_release"
    ) && album_title(&child.title, link)
        && link
            .date
            .as_deref()
            .and_then(|date| date.get(..4))
            .and_then(|y| y.parse().ok())
            .zip(child.year)
            .is_none_or(|(a, b): (i32, i32)| a == b)
        && child
            .creator
            .as_deref()
            .is_some_and(|name| artist(name, &parent.record, link))
}

// Different transfers of the same album can have different recording IDs.
// Compare the entire sequence and reject duplicate or missing slots.
pub(super) fn same_edition(parent: &Parent, children: &[Child], links: &[Link]) -> bool {
    let mut slots = std::collections::BTreeMap::new();
    for link in links.iter().filter(|l| l.relation == "track") {
        if slots.insert((link.medium, link.position), link).is_some() {
            return false;
        }
    }
    children.iter().all(|child| {
        let Some(link) = slots.remove(&(child.disc, child.number)) else {
            return false;
        };
        track(child, link, parent.artist_record.as_deref())
            && child
                .duration_ms
                .zip(link.duration_ms)
                .is_some_and(|(local, remote)| {
                    local > 0 && remote > 0 && local.abs_diff(remote) <= 500
                })
    }) && slots.is_empty()
}

fn kind<'a>(parent: &Parent, child: &Child, link: &'a Link) -> Option<&'a str> {
    let kind = link.target.as_ref()?.kind.as_str();
    let expected = match (child.kind.as_str(), &parent.record.detail) {
        ("season", Detail::Tv(_)) => "season",
        ("season", Detail::Anime(_)) => "anime_season",
        ("episode", Detail::Tv(_) | Detail::Season(_)) => "episode",
        ("episode", Detail::Anime(_) | Detail::AnimeSeason(_)) => "anime_episode",
        ("album", Detail::Artist(_)) if matches!(kind, "release_group" | "release") => kind,
        ("track", Detail::Release(_) | Detail::ReleaseGroup(_)) => "recording",
        _ => return None,
    };
    if kind != expected {
        return None;
    }
    let matches = match child.kind.as_str() {
        "season" => {
            link.relation == "season"
                && child.number.is_some_and(|number| {
                    link.position == Some(number)
                        || (matches!(parent.record.detail, Detail::Tv(_))
                            && (1900..=2100).contains(&number)
                            && link.position.is_some_and(|n| n > 0 && n < 1900)
                            && link
                                .date
                                .as_deref()
                                .and_then(|d| d.get(..4))
                                .and_then(|s| s.parse().ok())
                                == Some(number)
                            && link.target.as_ref().is_some_and(|target| {
                                target.scheme == "tmdb_order"
                                    && parent.record.ids.get("tmdb").is_some_and(|id| {
                                        target.value
                                            == format!("{id}/{}", link.position.unwrap_or_default())
                                    })
                            }))
                })
        }
        "episode" => episode(parent, child, link),
        "album" => album(parent, child, link),
        "track" => track(child, link, parent.artist_record.as_deref()),
        _ => false,
    };
    matches.then_some(kind)
}

fn agrees(child: &Child, ids: &Claims, link: &Link) -> bool {
    let Some(target) = link.target.as_ref() else {
        return false;
    };
    if !matches!(child.kind.as_str(), "track" | "album") {
        return true;
    }
    ids.iter().all(|(scheme, expected)| {
        if scheme == "isrc" {
            return shared_code(expected, link).unwrap_or(true);
        }
        let scheme = match scheme.as_str() {
            "musicbrainz_release" if target.kind == "release" => "musicbrainz",
            "musicbrainz_release" | "apple" if target.kind == "release_group" => {
                return ids.contains_key("musicbrainz");
            }
            "musicbrainz" if child.kind == "album" && target.kind != "release_group" => {
                return false;
            }
            key => key,
        };
        let primary = (target.scheme == scheme).then_some(&target.value);
        let external = link.external_ids.get(scheme);
        primary.or(external) == Some(expected) && external.is_none_or(|id| id == expected)
    })
}

fn shared_code(code: &str, link: &Link) -> Option<bool> {
    let codes = link.external_ids.get("isrc")?;
    Some(
        codes
            .split([',', ';'])
            .any(|s| s.replace(['-', ' '], "").eq_ignore_ascii_case(code)),
    )
}

// A strong identifier can bridge translated titles on the same release.
// Disc, track number, artist credit and measured duration must still agree.
fn isrc_track(parent: &Parent, child: &Child, ids: &Claims, link: &Link) -> bool {
    child.kind == "track"
        && matches!(
            parent.record.detail,
            Detail::Release(_) | Detail::ReleaseGroup(_)
        )
        && ids.get("isrc").and_then(|code| shared_code(code, link)) == Some(true)
        && link.target.as_ref().is_some_and(|t| t.kind == "recording")
        && child
            .duration_ms
            .zip(link.duration_ms)
            .is_some_and(|(a, b)| near(a, b))
        && track_slot(child, link, parent.artist_record.as_deref())
}

// A directory may credit just one participant on a joint single. This
// candidate still needs a matching recording before either ID can be bound.
pub(super) fn joint_single<'a>(
    artist: &Record,
    album: &Child,
    links: &'a [Link],
) -> Option<&'a Link> {
    let year = album.year?;
    if album.kind != "album" || !recorded_name(album.creator.as_deref()?, artist) {
        return None;
    }
    let mut groups = links.iter().filter(|link| {
        link.relation == "release_group"
            && title(&album.title, link)
            && link
                .date
                .as_deref()
                .and_then(|d| d.get(..4))
                .and_then(|y| y.parse().ok())
                == Some(year)
    });
    let group = groups.next()?;
    let target = group.target.as_ref()?;
    (groups.all(|other| other.entity_id == group.entity_id)
        && group
            .release_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("single"))
        && target.kind == "release_group"
        && target.scheme == "musicbrainz"
        && group.entity_id.is_some_and(|id| !id.is_nil())
        && joint_credit(artist, group))
    .then_some(group)
}

pub(super) fn joint_credit(artist: &Record, link: &Link) -> bool {
    link.credits.len() > 1
        && link.credits.iter().any(|c| {
            c.id.is_some()
                && c.id.as_ref() == artist.ids.get("musicbrainz")
                && recorded_name(&c.name, artist)
        })
}

// Store editions can duplicate a release group. Prefer the group only with
// independent artist and year evidence, and keep ambiguity between groups.
fn credited_group(parent: &Parent, child: &Child, ids: &Claims, links: &[Link]) -> Option<Binding> {
    let artist_id = parent.record.ids.get("musicbrainz")?;
    let creator = child.creator.as_deref()?;
    let year = child.year?;
    if !matches!(parent.record.detail, Detail::Artist(_)) || !recorded_name(creator, &parent.record)
    {
        return None;
    }
    let mut group = None;
    // The untouched title first: it can truly end in a word that rips append.
    let readings = crate::metadata::evidence::untagged(&child.title);
    for (local, link) in std::iter::once(child.title.as_str())
        .chain(readings)
        .flat_map(|local| links.iter().map(move |link| (local, link)))
        .filter(|(_, l)| l.relation == "release_group")
    {
        if local != child.title && group.is_some_and(|(_, _, matched)| matched != local) {
            break;
        }
        let Some(target) = link.target.as_ref() else {
            continue;
        };
        let Some(date) = link.date.as_deref() else {
            continue;
        };
        if target.kind != "release_group"
            || target.scheme != "musicbrainz"
            || date.get(..4).and_then(|v| v.parse::<i32>().ok()) != Some(year)
            || !agrees(child, ids, link)
            || !link
                .credits
                .iter()
                .any(|c| c.id.as_ref() == Some(artist_id) && recorded_name(&c.name, &parent.record))
        {
            continue;
        }
        // A collaboration also needs a tagged release group. A guest credit
        // on its own cannot identify the artist owning a local directory.
        if link.credits.len() != 1 && ids.get("musicbrainz") != Some(&target.value) {
            continue;
        }
        let translated = || {
            let Some((original, alias)) = link
                .title
                .strip_suffix(')')
                .and_then(|s| s.rsplit_once(" ("))
            else {
                return false;
            };
            !original.is_ascii()
                && name(alias) == name(&child.title)
                && date.len() == 10
                && links.iter().any(|other| {
                    other.relation == "store_release"
                        && other.date == link.date
                        && title(&child.title, other)
                })
        };
        // A mix tag can identify a local encode within the same group. Never
        // drop it when choosing a specific release or recording.
        let mix = child
            .title
            .strip_suffix(" (Dolby Atmos)")
            .is_some_and(|title| !title.is_empty() && album_title(title, link));
        if !album_title(local, link) && !mix && !translated() {
            continue;
        }
        let id = link.entity_id.filter(|id| !id.is_nil())?;
        if group.is_some_and(|(previous, _, _)| previous != id) {
            return None;
        }
        group = Some((id, link, local));
    }
    let (id, link, _) = group?;
    let mut binding = Binding::new(parent, child, id, link);
    binding.confirms_artist = true;
    Some(binding)
}

pub(super) fn binding(
    parent: &Parent,
    child: &Child,
    ids: &Claims,
    links: &[Link],
) -> Option<Binding> {
    if child.kind == "album"
        && let Some(group) = credited_group(parent, child, ids, links)
    {
        return Some(group);
    }
    let mut candidates = links.iter().filter_map(|link| {
        let kind = kind(parent, child, link)
            .or_else(|| isrc_track(parent, child, ids, link).then_some("recording"))?;
        if !agrees(child, ids, link) {
            return None;
        }
        Some((link.entity_id.filter(|id| !id.is_nil()), kind, link))
    });
    let (id, kind, link) = candidates.next()?;
    // Several observations can describe the same entity. Two different IDs
    // are still ambiguous when their descriptions are identical.
    let entity = id?;
    if child.kind == "track"
        && links.iter().any(|other| {
            (other.medium == child.disc
                || (child.disc == Some(1)
                    && other.relation == "store_track"
                    && other.medium.is_none()))
                && other.position == child.number
                && other
                    .target
                    .as_ref()
                    .is_some_and(|target| target.kind == "recording")
                && other.entity_id != id
        })
    {
        return None;
    }
    candidates
        .all(|(other, other_kind, _)| (other, other_kind) == (id, kind))
        .then(|| Binding::new(parent, child, entity, link))
}

#[cfg(test)]
mod tests {
    use super::*;
    use heya_metadata_client::Uuid;
    use heya_metadata_client::api::Placement;

    fn child() -> Child {
        Child {
            id: Uuid::new_v4(),
            kind: "track".into(),
            title: "We Were Here".into(),
            creator: Some("Alex Duo".into()),
            year: None,
            disc: Some(2),
            duration_ms: None,
            number: Some(1),
            absolute: None,
        }
    }

    #[test]
    fn track_requires_explicit_slot_title_and_credit() {
        let child = child();
        let mut link = Link {
            relation: "track".into(),
            title: "we were here".into(),
            medium: Some(2),
            position: Some(1),
            credits: vec![Credit {
                name: "Alex  Duo".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(track(&child, &link, None));
        link.title.push_str(" (Live)");
        assert!(!track(&child, &link, None));
        link.title = child.title.clone();
        link.medium = Some(1);
        assert!(!track(&child, &link, None));
        link.medium = Some(2);
        link.credits[0].name = "Another Artist".into();
        assert!(!track(&child, &link, None));
    }

    #[test]
    fn absolute_order_requires_published_placement() {
        let mut link = Link {
            position: Some(13),
            ..Default::default()
        };
        assert!(!absolute(&link, 13));
        link.placements.push(Placement {
            scheme: "thexem".into(),
            season: 2,
            episode: "01".into(),
            absolute: Some("013".into()),
        });
        assert!(absolute(&link, 13));
        assert!(!absolute(&link, 1));
    }
}
