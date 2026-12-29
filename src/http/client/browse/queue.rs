use super::*;

/// Resolve the same album and recording IDs for playback as for browsing.
pub async fn album_copies(
    pool: &PgPool,
    user: Uuid,
    album: Uuid,
) -> Result<(Vec<Uuid>, Vec<Uuid>), ApiError> {
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT g.library_id FROM library_access g JOIN libraries l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.removed_at IS NULL AND l.kind='music'",
    )
    .bind(user)
    .fetch_all(pool)
    .await?;
    let request = Browse {
        view: View::Detail,
        id: Some(album),
        ..Browse::default()
    };
    let copies = copies::Copies::load(pool, &libraries, &request).await?;
    Ok((copies.members(album), copies.hidden().to_vec()))
}

/// Only the song views that issue a next offset can become queue cursors.
/// Do not persist a general browse request, a library grant, or resolved IDs.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SongPage {
    pub view: String,
    pub group: String,
    pub library_id: Option<Uuid>,
    pub id: Option<Uuid>,
    pub list: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bpm_from: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bpm_to: Option<i32>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: u32,
    pub offset: u32,
}

/// A saved shuffle keeps its seed in the sort, as `shuffle:42`, so its next
/// pages continue the same random order.
pub fn shuffle_seed(sort: &str) -> Option<i64> {
    sort.strip_prefix("shuffle:")?
        .parse()
        .ok()
        .filter(|seed| (0..1 << 53).contains(seed))
}

impl SongPage {
    pub fn bounded(&self, remaining: u32) -> Self {
        Self {
            limit: self.limit.min(remaining),
            ..self.clone()
        }
    }

    pub fn valid(&self) -> bool {
        self.group == "songs"
            && (1..=100).contains(&self.limit)
            && (1..=10_000_000).contains(&self.offset)
            && self.sort.as_ref().is_none_or(|s| {
                s.len() <= 40
                    && (s != "shuffle")
                    && (!s.starts_with("shuffle:") || shuffle_seed(s).is_some())
            })
            && self
                .order
                .as_deref()
                .is_none_or(|s| matches!(s, "asc" | "desc"))
            && match self.view.as_str() {
                "playlist" => {
                    self.list
                        .as_ref()
                        .is_some_and(|s| !s.is_empty() && s.len() <= 160)
                        && self.id.is_none()
                        && self.genre.is_none()
                        && self.mood.is_none()
                        && self.bpm_from.is_none()
                        && self.bpm_to.is_none()
                }
                "library" => {
                    self.list.is_none()
                        && self
                            .genre
                            .as_ref()
                            .is_none_or(|s| !s.is_empty() && s.len() <= 256)
                        && sound_values(self.mood.as_deref(), self.bpm_from, self.bpm_to)
                }
                _ => false,
            }
    }
}

#[cfg(test)]
mod song_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn song_queue_round_trips_genre_and_sort() {
        let parse = |value| serde_json::from_value::<SongPage>(value).unwrap();
        let query = json!({
            "view": "library", "group": "songs", "genre": "Pop Rock", "sort": "album",
            "order": "desc", "limit": 60, "offset": 60,
        });
        let cursor = parse(query.clone());
        assert!(cursor.valid());
        let input: Browse =
            serde_json::from_value(serde_json::to_value(cursor.bounded(20)).unwrap()).unwrap();
        assert_eq!(input.genre.as_deref(), Some("Pop Rock"));
        assert_eq!(input.sort.as_deref(), Some("album"));
        assert_eq!(input.order.map(Direction::sql), Some(" DESC"));
        assert_eq!((input.limit, input.offset), (Some(20), 60));

        let mut playlist = query;
        playlist["view"] = json!("playlist");
        playlist["list"] = json!("loved");
        assert!(!parse(playlist.clone()).valid());
        playlist.as_object_mut().unwrap().remove("genre");
        assert!(parse(playlist.clone()).valid());
        for (sort, valid) in [
            ("shuffle:42", true),
            ("shuffle", false),
            ("shuffle:", false),
            ("shuffle:-1", false),
            ("shuffle:x", false),
        ] {
            playlist["sort"] = json!(sort);
            assert_eq!(parse(playlist.clone()).valid(), valid, "{sort}");
        }
    }

    #[test]
    fn song_sort_accepts_the_six_column_keys() {
        for (sort, order) in [
            ("title", " ASC"),
            ("artist", " ASC"),
            ("album", " ASC"),
            ("year", " DESC"),
            ("duration", " DESC"),
            ("added", " DESC"),
        ] {
            assert!(song_sort(sort).is_some(), "{sort}");
            assert_eq!(song_order(sort).sql(), order, "{sort}");
        }
        assert!(song_sort("shuffle").is_none());
        assert!(song_sort("sequence").is_none());
    }
}
