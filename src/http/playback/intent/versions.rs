use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub(super) struct VideoPart {
    pub index: usize,
    pub file_id: Uuid,
    pub start_ms: Option<i64>,
    pub duration_ms: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct VideoVersion {
    file_id: Uuid,
    part_index: usize,
    selected: bool,
    size_bytes: i64,
    width: Option<u32>,
    height: Option<u32>,
    hdr: bool,
    cut: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Candidate {
    file_id: Uuid,
    present: bool,
    position: i32,
    size_bytes: i64,
    extension: String,
    probe: Value,
    duration_ms: Option<i64>,
    hdr: bool,
    saved: bool,
}

impl Candidate {
    fn video(&self) -> Option<&Value> {
        self.probe["streams"]
            .as_array()?
            .iter()
            .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
    }

    fn rank(
        &self,
        profile: &Profile,
        explicit: Option<Uuid>,
    ) -> (bool, bool, u8, bool, std::cmp::Reverse<u64>, Uuid) {
        let (rank, map) = if self.probe["pending"] == true {
            (3, false)
        } else {
            match plan::decide(&self.probe, profile, &self.extension) {
                Ok(p) => (
                    match p.action {
                        Action::Direct => 0,
                        Action::Remux => 1,
                        Action::ConvertAudio => 2,
                        Action::Transcode => 4,
                    },
                    p.client_tone_mapping,
                ),
                Err(_) => (5, false),
            }
        };
        let height = self
            .video()
            .and_then(|v| v["height"].as_u64())
            .unwrap_or_default();
        (
            Some(self.file_id) != explicit,
            !self.saved || rank == 5,
            rank,
            map,
            std::cmp::Reverse(height),
            self.file_id,
        )
    }
}

pub(super) struct Work {
    pub parts: Vec<VideoPart>,
    pub versions: Vec<VideoVersion>,
    pub duration_ms: Option<i64>,
}

impl Work {
    pub fn locate(&self, position: i64, file: Option<Uuid>) -> Result<(usize, i64)> {
        let part = if let Some(file) = file {
            self.parts
                .iter()
                .find(|p| p.file_id == file)
                .ok_or_else(hidden)?
        } else {
            self.parts
                .iter()
                .rev()
                .find(|p| p.start_ms.is_some_and(|offset| offset <= position))
                .ok_or_else(hidden)?
        };
        Ok((
            part.index,
            position
                .saturating_sub(part.start_ms.unwrap_or_default())
                .max(0),
        ))
    }
}

pub(super) async fn choose(
    pool: &PgPool,
    user: Uuid,
    item: Uuid,
    file: Option<Uuid>,
    profile: &Profile,
) -> Result<Work> {
    let rows=sqlx::query_as::<_,Candidate>(
      "SELECT f.id file_id,s.position,f.size_bytes,lower(reverse(split_part(reverse(f.path),'.',1))) extension,
            NOT f.retired AND f.missing_since IS NULL AS present,
            coalesce(f.probe,'{}') probe,t.duration_ms,coalesce(t.hdr,false) hdr,
            coalesce((p.reading_state#>'{video,files}') ? f.id::text,false) saved
       FROM media_source s JOIN media_item i ON i.id=s.item_id JOIN library_access a ON a.library_id=i.library_id
       JOIN library_file f ON f.id=s.file_id AND f.library_id=i.library_id
       LEFT JOIN media_progress p ON p.account_id=a.account_id AND p.item_id=i.id
       LEFT JOIN LATERAL browse_probe_facts(f.probe) t ON true
       WHERE a.account_id=$1 AND i.id=$2 AND i.available AND f.class='primary' ORDER BY s.position,f.id")
        .bind(user).bind(item).fetch_all(pool).await?;
    if let Some(id) = file {
        let requested = rows.iter().find(|r| r.file_id == id).ok_or_else(hidden)?;
        if !requested.present {
            return Err(bad("missing_source"));
        }
        if requested.probe["encrypted"] == true {
            return Err(bad("encrypted"));
        }
        if requested.probe.get("error").is_some() {
            return Err(bad("not_playable"));
        }
    }
    if rows.is_empty() {
        return Err(bad("missing_source"));
    }
    let mut groups = BTreeMap::<i32, Vec<Candidate>>::new();
    for row in rows {
        groups.entry(row.position).or_default().push(row);
    }
    let mut parts = Vec::new();
    let mut versions = Vec::new();
    let mut start = Some(0i64);
    for (index, mut candidates) in groups.into_values().enumerate() {
        // A missing disc cannot turn the next disc into the start of the movie.
        candidates.retain(|c| c.present);
        if candidates.is_empty() {
            return Err(bad("missing_source"));
        }
        let encrypted = candidates.iter().any(|c| c.probe["encrypted"] == true);
        candidates.retain(|c| c.probe.get("error").is_none() && c.probe["encrypted"] != true);
        if candidates.is_empty() {
            return Err(bad(if encrypted {
                "encrypted"
            } else {
                "not_playable"
            }));
        }
        candidates.sort_by_key(|c| c.rank(profile, file));
        let active = &candidates[0];
        let duration_ms = active.duration_ms;
        parts.push(VideoPart {
            index,
            file_id: active.file_id,
            start_ms: start,
            duration_ms,
        });
        start = start.zip(duration_ms).and_then(|(a, b)| a.checked_add(b));
        for (i, candidate) in candidates.iter().enumerate() {
            let dim = |key: &str| candidate.video()?.get(key)?.as_u64()?.try_into().ok();
            versions.push(VideoVersion {
                file_id: candidate.file_id,
                part_index: index,
                selected: i == 0,
                size_bytes: candidate.size_bytes,
                width: dim("width"),
                height: dim("height"),
                hdr: candidate.hdr,
                cut: candidate.probe["format"]["tags"]["edition"]
                    .as_str()
                    .map(str::to_owned),
            });
        }
    }
    Ok(Work {
        parts,
        versions,
        duration_ms: start,
    })
}
