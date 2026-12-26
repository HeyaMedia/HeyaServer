//! Whether one release holds an album as the files have it.

use super::{hierarchy::near, storefront::unguested};
use heya_metadata_client::api::{EditionSong, versions::same_cut};
use std::collections::HashSet;

/// Whether every file has its own song on this release.
pub(crate) fn on_release(ours: &[(String, Option<i64>)], release: &[EditionSong]) -> bool {
    !ours.is_empty() && held(ours, release).len() == ours.len()
}

/// The songs of this release that a file here is, by title and by length.
/// A version such as "(Extended Mix)" is part of the title, and a song without
/// a length on either side proves nothing. A single song proves less, so its
/// length has to be closer.
pub(crate) fn held(ours: &[(String, Option<i64>)], release: &[EditionSong]) -> HashSet<usize> {
    let mut used = HashSet::new();
    for (title, length) in ours {
        if let Some(length) = *length {
            let title = name(title);
            let song = release
                .iter()
                .enumerate()
                .filter(|(at, song)| !used.contains(at) && name(&song.title) == title)
                .filter_map(|(at, song)| Some((song.duration_ms?, at)))
                .filter(|(theirs, _)| match ours.len() {
                    1 => same_cut(length, *theirs),
                    _ => near(length, *theirs),
                })
                .min_by_key(|(theirs, _)| theirs.abs_diff(length))
                .map(|(_, at)| at);
            used.extend(song);
        }
    }
    used
}

/// A title without the names of its guests, however they are written. The words
/// of a version stay.
fn name(title: &str) -> String {
    let mut text = title.to_lowercase().replace('&', " and ");
    for (open, close) in [("(with ", ')'), ("[with ", ']')] {
        while let Some(at) = text.find(open)
            && let Some(end) = text[at..].find(close)
        {
            text.replace_range(at..=at + end, "");
        }
    }
    // "feat. Someone" outside brackets ends where a version begins.
    for marker in [" feat. ", " feat ", " ft. ", " ft "] {
        if let Some(at) = text.find(marker) {
            let rest = &text[at + marker.len()..];
            let end = [" (", " [", " - "]
                .iter()
                .filter_map(|next| rest.find(next))
                .min()
                .unwrap_or(rest.len());
            text.replace_range(at..at + marker.len() + end, "");
        }
    }
    unguested(&text)
}
