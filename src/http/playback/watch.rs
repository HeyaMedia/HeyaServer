//! A checked snapshot of the video playing in the same login as a question.
use super::{Result, Session, files, hidden, live, recall, tracks};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
pub struct Context {
    pub item: Uuid,
    pub file: Uuid,
    pub title: String,
    pub series: Option<String>,
    pub series_id: Option<Uuid>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub year: Option<i32>,
    pub audio: Option<String>,
    pub subtitles: Option<String>,
    pub subtitle_text: bool,
    pub safe_time: bool,
    pub start: i64,
    duration: i64,
    subtitle: Option<Uuid>,
    subtitle_stamp: Option<String>,
    #[sqlx(flatten)]
    source: files::LocalFile,
}

impl Context {
    pub fn position(&self, ms: u64) -> i64 {
        self.start + ms.min(self.duration as u64) as i64
    }

    pub async fn dialogue(
        &self,
        pool: &PgPool,
        session: &Session,
        playback: Uuid,
    ) -> Result<Vec<(u64, u64, String)>> {
        if !self.subtitle_text || !self.safe_time {
            return Ok(Vec::new());
        }
        recall(pool, playback).await?;
        let running = live::require(playback)?;
        running.check_subtitle_stamp(self.subtitle_stamp.as_deref())?;
        let mut selected = running.plan.clone();
        selected.subtitle_vtt = true;
        let input = files::input(pool, &self.source).await?;
        let bytes = tracks::vtt(
            pool,
            session.user,
            self.file,
            &self.source.stamp,
            &selected,
            input,
        )
        .await?;
        let current = load(pool, session, playback).await?;
        if current.file != self.file
            || current.item != self.item
            || current.subtitle != self.subtitle
            || current.subtitle_stamp != self.subtitle_stamp
            || live::require(playback)?.revision != running.revision
        {
            return Err(super::playback_changed());
        }
        let cues = tokio::task::spawn_blocking(move || super::subtitle_lines(&bytes))
            .await
            .map_err(super::ApiError::unavailable)??;
        Ok(cues)
    }
}

pub async fn load(pool: &PgPool, session: &Session, playback: Uuid) -> Result<Context> {
    let found = sqlx::query_as::<_, Context>(files::active_ticket!(
        "SELECT e.id AS item,f.id AS file,e.title,show.title AS series,show.id AS series_id,
            number.season_number AS season,episode.episode_number AS episode,e.year,
            au.language AS audio,sub.language AS subtitles,
            coalesce(sub.source<>'embedded' OR sub.codec IN ('subrip','ass','ssa','webvtt','mov_text','text'),false) AS subtitle_text,
            (e.kind='movie' OR p.part_duration_ms IS NOT NULL OR NOT EXISTS (
                 SELECT FROM entity_files link JOIN entities other ON other.id=link.entity_id
                 WHERE link.file_id=f.id AND other.kind='episode' AND other.id<>e.id
            )) AS safe_time,
            coalesce(p.part_start_ms,0) AS start,
            greatest(coalesce(p.part_duration_ms,f.duration_ms-p.part_start_ms,f.duration_ms,0),0) AS duration,
            p.subtitle_stream_id AS subtitle, subtitle.stamp AS subtitle_stamp,
            f.library_path_id,f.path,f.content_stamp AS stamp,f.container",
        "AND s.id=$1 AND s.token_hash=$2 AND p.id=$3 AND p.container IS NOT NULL
            AND e.kind IN ('movie','episode','music_video')",
        "JOIN entities e ON e.id=p.entity_id
         LEFT JOIN entities season ON season.id=e.parent_id
         LEFT JOIN entities show ON show.id=season.parent_id
         LEFT JOIN entity_specs number ON number.kind='season' AND number.id=season.id
         LEFT JOIN entity_specs episode ON episode.kind='episode' AND episode.id=e.id"
    )).bind(session.id).bind(&session.digest).bind(playback).fetch_optional(pool).await?;
    found.ok_or_else(hidden)
}
