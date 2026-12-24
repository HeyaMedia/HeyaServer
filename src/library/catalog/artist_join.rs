//! Two artist entries of one library that hold the same record and are one
//! name after the fold are one artist. They are joined.

use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::Result;
use sqlx::{Acquire, PgConnection, PgPool, postgres::PgAdvisoryLock};
use uuid::Uuid;

use crate::metadata::name_key;

const PAUSE: Duration = Duration::from_secs(600);
/// What a join removed is kept this long, so that a wrong record can be
/// taken apart by hand.
const KEPT: Duration = Duration::from_secs(90 * 24 * 60 * 60);

struct Entry {
    id: Uuid,
    title: String,
    by_hand: bool,
    songs: i64,
}

pub(crate) async fn run(pool: &PgPool) {
    loop {
        if let Err(error) = pass(pool).await {
            tracing::warn!(%error, "could not join the artist entries of one record");
        }
        tokio::time::sleep(PAUSE).await;
    }
}

async fn pass(pool: &PgPool) -> Result<()> {
    let lock = PgAdvisoryLock::new("heya:metadata:artist-join");
    let Some(mut held) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(());
    };
    let result = join_all(&mut held, &crate::storage::dir("artist-joins")).await;
    held.release_now().await?;
    result
}

async fn join_all(conn: &mut PgConnection, saved: &Path) -> Result<()> {
    forget_old(saved);
    type Row = (Uuid, String, Uuid, String, bool, i64);
    let rows: Vec<Row> = sqlx::query_as(
        "WITH matched AS (
             SELECT e.library_id,m.provider_entity_key::text AS record,e.id,e.title,
                 m.review_choice_key IS NOT NULL AS by_hand
             FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
             WHERE e.kind='artist' AND e.available AND m.match_state='ready'
               AND m.provider_entity_key IS NOT NULL
         ), twice AS (
             SELECT library_id,record FROM matched GROUP BY 1,2 HAVING count(*)>1
         )
         SELECT library_id,record,id,title,by_hand,
             (SELECT count(*) FROM entities a JOIN entities t ON t.parent_id=a.id AND t.available
                 WHERE a.parent_id=matched.id)
         FROM matched JOIN twice USING (library_id,record)",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut groups = BTreeMap::<(Uuid, String, String), Vec<Entry>>::new();
    for (library, record, id, title, by_hand, songs) in rows {
        let fold = name_key(&title);
        if !fold.is_empty() {
            groups
                .entry((library, record, fold))
                .or_default()
                .push(Entry {
                    id,
                    title,
                    by_hand,
                    songs,
                });
        }
    }
    let mut joined = 0;
    for ((library, record, _), mut entries) in groups {
        // A match made by hand joins only another made by hand.
        if entries.len() < 2 || entries.iter().any(|e| e.by_hand != entries[0].by_hand) {
            continue;
        }
        // The entry with the most songs stays.
        entries.sort_by_key(|e| (std::cmp::Reverse(e.songs), e.id));
        let keep = entries[0].id;
        let gone: Vec<Uuid> = entries[1..].iter().map(|e| e.id).collect();
        // One artist that cannot be joined now does not hold back the others.
        match join(conn, library, &record, keep, &gone, saved).await {
            Ok(true) => {
                joined += 1;
                tracing::info!(
                    name = %entries[0].title,
                    kept = %keep,
                    joined = ?gone,
                    "joined artist entries of one record"
                );
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, kept = %keep, "could not join artist entries");
            }
        }
    }
    // So many at once is unusual and worth a look.
    if joined > 20 {
        tracing::warn!(joined, "joined many artist entries in one pass");
    }
    Ok(())
}

async fn join(
    conn: &mut PgConnection,
    library: Uuid,
    record: &str,
    keep: Uuid,
    gone: &[Uuid],
    saved: &Path,
) -> Result<bool> {
    let artists: Vec<Uuid> = std::iter::once(keep).chain(gone.iter().copied()).collect();
    let mut tx = conn.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='10s'")
        .execute(&mut *tx)
        .await?;
    // Their albums, songs and every item that credits one of them, locked in
    // the order in which a publication locks.
    let affected: Vec<Uuid> = sqlx::query_scalar(
        "WITH albums AS (SELECT id FROM entities WHERE parent_id=ANY($1)),
         affected AS (
             SELECT unnest($1) AS id
             UNION SELECT id FROM albums
             UNION SELECT id FROM entities WHERE parent_id IN (SELECT id FROM albums)
             UNION SELECT entity_id FROM music_credits WHERE artist_id=ANY($1)
         )
         SELECT e.id FROM entities e JOIN affected USING (id) ORDER BY e.id FOR UPDATE OF e",
    )
    .bind(&artists)
    .fetch_all(&mut *tx)
    .await?;
    // A file under inspection can still change where its song belongs.
    let waits: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_files x JOIN library_files f ON f.id=x.file_id
             WHERE x.entity_id=ANY($1) AND (f.inspection_pending OR f.rescan_needed))",
    )
    .bind(&affected)
    .fetch_one(&mut *tx)
    .await?;
    let same: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM entity_metadata
         WHERE entity_id=ANY($1) AND match_state='ready' AND provider_entity_key::text=$2",
    )
    .bind(&artists)
    .bind(record)
    .fetch_one(&mut *tx)
    .await?;
    if waits || same != artists.len() as i64 {
        return Ok(false);
    }

    let before: String = sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'kept',$3::uuid,
             'entities',(SELECT jsonb_agg(to_jsonb(e)) FROM entities e WHERE id=ANY($1)),
             'metadata',(SELECT jsonb_agg(to_jsonb(m)) FROM entity_metadata m WHERE entity_id=ANY($1)),
             'details',(SELECT jsonb_agg(to_jsonb(d)) FROM entities_details d WHERE entity_id=ANY($1)),
             'edits',(SELECT jsonb_agg(to_jsonb(o)) FROM entity_overrides o WHERE entity_id=ANY($1)),
             'credits',(SELECT jsonb_agg(to_jsonb(c)) FROM music_credits c WHERE artist_id=ANY($2)),
             'person_credits',(SELECT jsonb_agg(to_jsonb(c)) FROM music_person_credits c
                 WHERE artist_id=ANY($2)),
             'contributors',(SELECT jsonb_agg(to_jsonb(c)) FROM music_contributors c
                 WHERE artist_id=ANY($2)),
             'role_people',(SELECT jsonb_agg(to_jsonb(c)) FROM music_role_people c
                 WHERE artist_id=ANY($2)),
             'albums',(SELECT jsonb_agg(jsonb_build_object('album',id,'artist',parent_id))
                 FROM entities WHERE parent_id=ANY($1)),
             'progress',(SELECT jsonb_agg(to_jsonb(p)) FROM entity_progress p WHERE entity_id=ANY($1)),
             'lists',(SELECT jsonb_agg(to_jsonb(i)) FROM list_items i WHERE entity_id=ANY($1))
         )::text",
    )
    .bind(&artists)
    .bind(gone)
    .bind(keep)
    .fetch_one(&mut *tx)
    .await?;
    std::fs::create_dir_all(saved)?;
    std::fs::write(
        saved.join(format!("{}-{keep}.json", Uuid::now_v7())),
        before,
    )?;

    let was = super::visible(&mut tx, library, &affected).await?;
    for statement in [
        "UPDATE entities SET parent_id=$1,changed_at=now() WHERE parent_id=ANY($2)",
        "UPDATE entities SET changed_at=now() WHERE $1::uuid IS NOT NULL
             AND id IN (SELECT entity_id FROM music_credits WHERE artist_id=ANY($2))",
        "INSERT INTO music_credits(entity_id,artist_id,role)
             SELECT entity_id,$1,role FROM music_credits WHERE artist_id=ANY($2)
             ON CONFLICT DO NOTHING",
        "DELETE FROM music_credits WHERE $1::uuid IS NOT NULL AND artist_id=ANY($2)",
        "UPDATE music_person_credits SET artist_id=$1 WHERE artist_id=ANY($2)",
        "UPDATE music_contributors SET artist_id=$1 WHERE artist_id=ANY($2)",
        "UPDATE music_role_people SET artist_id=$1 WHERE artist_id=ANY($2)",
    ] {
        sqlx::query(statement)
            .bind(keep)
            .bind(gone)
            .execute(&mut *tx)
            .await?;
    }
    // What accounts and editors put on an entry goes to the one that stays.
    // Where both have it, the kept one wins.
    for &old in gone {
        for statement in [
            "UPDATE entities_details d SET entity_id=$1 WHERE d.entity_id=$2 AND NOT EXISTS (
                 SELECT FROM entities_details k WHERE k.entity_id=$1 AND k.key=d.key)",
            "UPDATE entity_overrides o SET entity_id=$1 WHERE o.entity_id=$2 AND NOT EXISTS (
                 SELECT FROM entity_overrides k WHERE k.entity_id=$1 AND k.key=o.key)",
            "UPDATE entity_progress p SET entity_id=$1 WHERE p.entity_id=$2 AND NOT EXISTS (
                 SELECT FROM entity_progress k WHERE k.entity_id=$1 AND k.account_id=p.account_id)",
            "UPDATE lists l SET current_item_id=k.id FROM list_items i JOIN list_items k
                 ON k.list_id=i.list_id AND k.entity_id=$1
             WHERE l.current_item_id=i.id AND i.entity_id=$2",
            "DELETE FROM list_items i WHERE i.entity_id=$2 AND EXISTS (
                 SELECT FROM list_items k WHERE k.list_id=i.list_id AND k.entity_id=$1)",
            "UPDATE list_items SET entity_id=$1 WHERE entity_id=$2",
            "UPDATE lists SET queue_page_entity_id=$1 WHERE queue_page_entity_id=$2",
            "UPDATE lists SET queue_music_seed_id=$1 WHERE queue_music_seed_id=$2",
            "UPDATE entities k SET added_at=least(k.added_at,g.added_at) FROM entities g
             WHERE k.id=$1 AND g.id=$2",
        ] {
            sqlx::query(statement)
                .bind(keep)
                .bind(old)
                .execute(&mut *tx)
                .await?;
        }
    }
    sqlx::query("DELETE FROM entities WHERE id=ANY($1)")
        .bind(gone)
        .execute(&mut *tx)
        .await?;
    super::project::refresh(&mut tx, library, Some(&affected)).await?;
    let mut now = super::visible(&mut tx, library, &affected).await?;
    let mut events = Vec::new();
    for (id, (item, stamp)) in was {
        match now.remove(&id) {
            None => events.push((Some(item), None)),
            Some((current, updated)) if stamp != updated || item.parent_id != current.parent_id => {
                events.push((Some(item), Some(current)));
            }
            _ => {}
        }
    }
    events.extend(now.into_values().map(|(item, _)| (None, Some(item))));
    crate::http::notify_catalog_batch(&mut tx, library, events).await?;
    tx.commit().await?;
    Ok(true)
}

fn forget_old(saved: &Path) {
    let Ok(entries) = std::fs::read_dir(saved) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|file| file.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > KEPT));
        if old && let Err(error) = std::fs::remove_file(entry.path()) {
            tracing::warn!(%error, "could not remove an old record of a join");
        }
    }
}
