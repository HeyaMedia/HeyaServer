//! Public feeds in tables, and the task that keeps them up to date.
use std::{collections::HashSet, time::Duration};

use chrono::{DateTime, Utc};
use reqwest::Url;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::http::events::notify_podcast;

use super::{
    ApiError, Result,
    feed::{self, Feed},
    files, net,
    store::{episode_id, feed_key},
};

/// An episode dated this long before the last reading is no news. It is there
/// again under another key, or the feed goes further back than before.
const LATE: chrono::TimeDelta = chrono::TimeDelta::days(7);

/// Write a feed. Episodes that it no longer names stay. Those that come once the
/// whole feed was read are new, and the accounts that follow it hear of them.
pub(super) async fn save(
    pool: &PgPool,
    key: &str,
    url: &str,
    feed: Feed,
    whole: bool,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let (now, known_since): (DateTime<Utc>, Option<DateTime<Utc>>) = sqlx::query_as(
        "INSERT INTO podcast_feeds AS f(feed_key,feed_url,title,publisher,summary,website,image_url,
             language,categories,explicit,checked_at,whole_at,due_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$11,now(),CASE WHEN $10 THEN now() END,
             CASE WHEN $10 THEN now()+interval '1 hour' ELSE now() END)
         ON CONFLICT(feed_key) DO UPDATE SET title=excluded.title,publisher=excluded.publisher,
             summary=excluded.summary,website=excluded.website,image_url=excluded.image_url,
             language=excluded.language,categories=excluded.categories,
             explicit=excluded.explicit,checked_at=now(),failures=0,
             whole_at=coalesce(excluded.whole_at,f.whole_at),
             due_at=CASE WHEN f.whole_at IS NULL THEN excluded.due_at ELSE now()+interval '1 hour' END
         RETURNING now(),CASE WHEN OLD.whole_at IS NOT NULL THEN OLD.checked_at END",
    )
    .bind(key)
    .bind(url)
    .bind(&feed.title)
    .bind(&feed.publisher)
    .bind(&feed.summary)
    .bind(feed.website.as_ref().map(Url::as_str))
    .bind(feed.image_url.as_ref().map(Url::as_str))
    .bind(&feed.language)
    .bind(&feed.categories)
    .bind(whole)
    .bind(feed.explicit)
    .fetch_one(&mut *tx)
    .await?;
    let entries = &feed.episodes;
    macro_rules! column {
        ($value:expr) => {
            entries.iter().map($value).collect::<Vec<_>>()
        };
    }
    let found: bool = sqlx::query_scalar(
        "WITH saved AS (INSERT INTO podcast_episodes AS e(id,feed_key,episode_key,title,summary,
             published_at,duration_seconds,audio_url,explicit,chapters_url,found_at)
         SELECT n.id,$1,n.key,n.title,n.summary,n.published_at,n.duration,n.audio,n.explicit,
             n.chapters,
             CASE WHEN $11::timestamptz<coalesce(n.published_at,'infinity') THEN now() END
         FROM unnest($2::uuid[],$3::text[],$4::text[],$5::text[],$6::timestamptz[],$7::int[],
             $8::text[],$9::boolean[],$10::text[])
             AS n(id,key,title,summary,published_at,duration,audio,explicit,chapters)
         ON CONFLICT(feed_key,episode_key) DO UPDATE SET title=excluded.title,
             summary=excluded.summary,published_at=excluded.published_at,
             duration_seconds=excluded.duration_seconds,audio_url=excluded.audio_url,
             explicit=excluded.explicit,chapters_url=excluded.chapters_url,
             chapters_at=CASE WHEN (e.summary,e.audio_url,e.chapters_url) IS NOT DISTINCT FROM
                 (excluded.summary,excluded.audio_url,excluded.chapters_url) THEN e.chapters_at END
         WHERE (e.title,e.summary,e.published_at,e.duration_seconds,e.audio_url,e.explicit,
                e.chapters_url) IS DISTINCT FROM
             (excluded.title,excluded.summary,excluded.published_at,excluded.duration_seconds,
              excluded.audio_url,excluded.explicit,excluded.chapters_url)
         RETURNING OLD.id IS NULL AND NEW.found_at IS NOT NULL AS found)
         SELECT coalesce(bool_or(found),false) FROM saved",
    )
    .bind(key)
    .bind(column!(|e| episode_id(key, &e.source_key)))
    .bind(column!(|e| e.source_key.as_str()))
    .bind(column!(|e| e.title.as_str()))
    .bind(column!(|e| e.summary.as_str()))
    .bind(column!(|e| e.published_at))
    .bind(column!(|e| e.duration_seconds))
    .bind(column!(|e| e.audio_url.as_str()))
    .bind(column!(|e| e.explicit))
    .bind(column!(|e| e.chapters_url.as_deref()))
    .bind(known_since.map(|at| at - LATE))
    .fetch_one(&mut *tx)
    .await?;
    if found {
        notify_podcast(&mut tx, key, now).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Whether the feed answered within this time.
pub(super) async fn recent(pool: &PgPool, key: &str, within: Duration) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM podcast_feeds
             WHERE feed_key=$1 AND checked_at>now()-make_interval(secs=>$2))",
    )
    .bind(key)
    .bind(within.as_secs_f64())
    .fetch_one(pool)
    .await?)
}

async fn read_one(pool: &PgPool, key: &str, url: &str, whole: bool) -> Result<()> {
    let address = net::url(url).map_err(|_| ApiError::unavailable("feed address"))?;
    let read = if whole {
        feed::import_whole(address).await
    } else {
        feed::import(address).await
    };
    match read {
        Ok(feed) => save(pool, key, url, feed, whole).await,
        Err(_) => {
            // Ask less often while it does not answer, at least once a day. A
            // feed that is too large as a whole still has its newest episodes.
            sqlx::query(
                "UPDATE podcast_feeds SET failures=least(failures+1,10),
                     whole_at=CASE WHEN $2 AND failures>=2 THEN now() ELSE whole_at END,
                     due_at=now()+least(interval '10 minutes'*power(2,failures),interval '1 day')
                 WHERE feed_key=$1",
            )
            .bind(key)
            .bind(whole)
            .execute(pool)
            .await?;
            Ok(())
        }
    }
}

async fn round(pool: &PgPool) -> Result<()> {
    // Followed feeds without a row, such as those of a restored backup.
    let missing: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT s.feed_key,s.feed_url FROM podcast_state s
         WHERE s.episode_key IS NULL AND NOT EXISTS (
             SELECT FROM podcast_feeds f WHERE f.feed_key=s.feed_key)",
    )
    .fetch_all(pool)
    .await?;
    for (key, url) in missing {
        // Earlier versions kept feeds in files.
        if let Some(feed) = files::read(&key).await {
            save(pool, &key, &url, feed, false).await?;
            continue;
        }
        sqlx::query(
            "INSERT INTO podcast_feeds(feed_key,feed_url,title) VALUES ($1,$2,$2)
             ON CONFLICT DO NOTHING",
        )
        .bind(key)
        .bind(url)
        .execute(pool)
        .await?;
    }
    // Those that no account has a mark of go a week after the last look.
    sqlx::query(
        "DELETE FROM podcast_feeds f WHERE coalesce(checked_at,due_at)<now()-interval '7 days'
           AND NOT EXISTS (SELECT FROM podcast_state s
               WHERE s.feed_key=f.feed_key OR s.feed_url=f.feed_url)",
    )
    .execute(pool)
    .await?;
    // Claiming the row first keeps a second server from the same feed.
    let due: Vec<(String, String, bool)> = sqlx::query_as(
        "UPDATE podcast_feeds f SET due_at=now()+interval '10 minutes'
         WHERE feed_key IN (SELECT feed_key FROM podcast_feeds f
             WHERE due_at<=now() AND (whole_at IS NULL OR EXISTS (
                 SELECT FROM podcast_state s WHERE s.feed_key=f.feed_key AND s.episode_key IS NULL))
             ORDER BY due_at LIMIT 20 FOR UPDATE SKIP LOCKED)
         RETURNING feed_key,feed_url,whole_at IS NULL OR whole_at<now()-interval '7 days'",
    )
    .fetch_all(pool)
    .await?;
    let mut hosts = HashSet::new();
    for (key, url, whole) in due {
        // Many shows share a host, which gets one question at a time.
        let host = Url::parse(&url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        if !hosts.insert(host) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        // One feed that cannot be saved does not hold up the others.
        if read_one(pool, &key, &url, whole).await.is_err() {
            tracing::warn!("could not save a podcast feed");
        }
    }
    Ok(())
}

/// Read the feeds that are due until the server stops.
pub(crate) async fn follow(pool: PgPool, stop: CancellationToken) -> anyhow::Result<()> {
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            result = round(&pool) => if result.is_err() {
                tracing::warn!("could not read the podcast feeds");
            }
        }
    }
}

/// The key of a feed by its address.
pub(super) fn key(url: &Url) -> String {
    feed_key(url.as_str())
}
