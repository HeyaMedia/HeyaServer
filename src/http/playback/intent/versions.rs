use super::*;
use std::collections::BTreeMap;

use crate::rights::Limits;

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
    edition_label: Option<String>,
    #[sqlx(skip)]
    probe: Value,
    duration_ms: Option<i64>,
    hdr: bool,
    saved: bool,
    /// As the version chosen at another episode of the show.
    alike: bool,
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
        limits: &Limits,
    ) -> (bool, bool, bool, u8, bool, std::cmp::Reverse<u64>, Uuid) {
        let (rank, map) = if self.probe["pending"] == true {
            (3, false)
        } else {
            match plan::decide(&self.probe, profile, &self.extension, limits) {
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
            !self.alike || rank == 5,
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
    limits: &Limits,
) -> Result<Work> {
    let mut conn = pool.acquire().await?;
    let mut rows = sqlx::query_as::<_, Candidate>(concat!(
        // The version last taken at an episode that had several to take from.
        "WITH before AS MATERIALIZED (SELECT taken.edition_label,
                (SELECT max(v.width) FROM file_streams v
                    WHERE v.file_id=taken.file_id AND v.kind='video') AS width
             FROM entities i JOIN entities season ON season.id=i.parent_id
             JOIN entities other ON other.parent_id=season.parent_id
             JOIN entities e ON e.parent_id=other.id AND e.id<>i.id
             JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=e.id
             JOIN entity_files taken ON taken.entity_id=e.id AND taken.file_id=p.preferred_file_id
             WHERE i.id=$2 AND i.kind='episode' AND (SELECT count(*) FROM entity_files several
                 WHERE several.entity_id=e.id AND several.part_number=taken.part_number)>1
             ORDER BY p.updated_at DESC LIMIT 1)
         SELECT f.id AS file_id,link.part_number AS position,f.size_bytes,link.edition_label,
                lower(reverse(split_part(reverse(f.path),'.',1))) AS extension,
                f.status<>'missing' AS present,f.duration_ms,
                EXISTS (SELECT FROM file_streams v WHERE v.file_id=f.id AND v.kind='video' AND v.hdr) AS hdr,
                -- The other parts follow the edition of the saved one.
                coalesce(p.preferred_file_id=f.id OR chosen.part_number<>link.part_number
                    AND chosen.edition_label=link.edition_label,false) AS saved,
                EXISTS (SELECT FROM before b WHERE b.edition_label IS NOT DISTINCT FROM link.edition_label
                    AND b.width IS NOT DISTINCT FROM (SELECT max(v.width) FROM file_streams v
                        WHERE v.file_id=f.id AND v.kind='video')) AS alike
         FROM entity_files link JOIN entities i ON i.id=link.entity_id
         JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         JOIN library_access a ON a.library_id=i.library_id
         JOIN library_files f ON f.id=link.file_id
         JOIN library_paths path ON path.id=f.library_path_id AND path.library_id=i.library_id
         LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id=a.account_id AND p.entity_id=i.id
         LEFT JOIN entity_files chosen ON chosen.entity_id=i.id AND chosen.file_id=p.preferred_file_id
         WHERE a.account_id=$1 AND i.id=$2 AND i.available AND f.class='primary'",
        crate::rights::age_open!("i", "$1"),
        "ORDER BY link.part_number,f.id"
    )).bind(user).bind(item).fetch_all(&mut *conn).await?;
    let ids: Vec<_> = rows
        .iter()
        .filter(|row| row.present)
        .map(|row| row.file_id)
        .collect();
    let mut facts = crate::library::inventory::facts::load(&mut conn, &ids)
        .await
        .map_err(ApiError::unavailable)?;
    for row in rows.iter_mut().filter(|row| row.present) {
        row.probe = facts
            .remove(&row.file_id)
            .map(|facts| facts.probe)
            .ok_or_else(hidden)?;
    }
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
        // Ranking decides how to play a file, so each is ranked once.
        candidates.sort_by_cached_key(|c| c.rank(profile, file, limits));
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
                cut: candidate.edition_label.clone(),
            });
        }
    }
    Ok(Work {
        parts,
        versions,
        duration_ms: start,
    })
}
