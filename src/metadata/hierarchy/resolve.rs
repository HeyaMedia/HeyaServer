use super::{Binding, Child, Parent};
use heya_metadata_client::api::{Claims, Credit, Detail, Link, Record};

fn name(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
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
    !last.name.trim().is_empty() && matches_name(value, [joined])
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
    slot && (child.title == format!("Episode {n}") || title(&child.title, link))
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
    matches!(link.relation.as_str(), "track" | "store_track")
        && child.disc.is_some_and(|n| n > 0 && link.medium == Some(n))
        && child.number.is_some_and(|n| {
            n > 0
                && link.position == Some(n)
                && link
                    .track_number
                    .as_deref()
                    .and_then(|v| v.parse::<i32>().ok())
                    .is_none_or(|v| v == n)
        })
        && title(&child.title, link)
        && child
            .creator
            .as_deref()
            .is_some_and(|name| track_credit(name, &link.credits, artist))
}

fn album(parent: &Parent, child: &Child, link: &Link) -> bool {
    matches!(
        link.relation.as_str(),
        "release_group" | "release" | "store_release"
    ) && title(&child.title, link)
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
            link.relation == "season" && child.number.is_some() && link.position == child.number
        }
        "episode" => episode(parent, child, link),
        "album" => album(parent, child, link),
        "track" => track(child, link, parent.artist_record.as_deref()),
        _ => false,
    };
    matches.then_some(kind)
}

fn agrees(child: &Child, ids: &Claims, link: &Link) -> bool {
    let Some(target) = link.target.as_ref() else { return false };
    if !matches!(child.kind.as_str(), "track" | "album") {
        return true;
    }
    ids.iter().all(|(scheme, expected)| {
        let scheme = match scheme.as_str() {
            "musicbrainz_release" if target.kind == "release" => "musicbrainz",
            "musicbrainz_release" | "apple" if target.kind == "release_group" => {
                return ids.contains_key("musicbrainz");
            }
            "musicbrainz" if child.kind == "album" && target.kind != "release_group" => return false,
            key => key,
        };
        let primary = (target.scheme == scheme).then_some(&target.value);
        let external = link.external_ids.get(scheme);
        primary.or(external) == Some(expected) && external.is_none_or(|id| id == expected)
    })
}

pub(super) fn binding(parent: &Parent, child: &Child, ids: &Claims, links: &[Link]) -> Option<Binding> {
    let mut candidates = links.iter().filter_map(|link| {
        let kind = kind(parent, child, link)?;
        if !agrees(child, ids, link) {
            return None;
        }
        Some((link.entity_id.filter(|id| !id.is_nil()), kind))
    });
    let (id, kind) = candidates.next()?;
    // Several observations can describe the same entity. Two different IDs
    // are still ambiguous when their descriptions are identical.
    let entity = id?;
    if child.kind == "track" && links.iter().any(|other| {
        other.medium == child.disc && other.position == child.number
            && other.target.as_ref().is_some_and(|target| target.kind == "recording")
            && other.entity_id != id
    }) {
        return None;
    }
    candidates
        .all(|candidate| candidate == (id, kind))
        .then(|| Binding::new(parent, child, entity, kind))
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
