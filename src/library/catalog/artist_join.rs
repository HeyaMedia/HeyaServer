//! Two artist entries of one library that hold the same record are one artist
//! when the names prove it as well: the record knows both names, or they are
//! one name after the fold. Every entry also needs proof that its match does
//! not rest on the name: its files carry the artist's ID, or a credit of the
//! provider on one of its albums or songs, or of the entry itself, does. Such
//! entries are joined. The same rule keeps a new folder with the artist that
//! is there.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::Result;
use heya_metadata_client::{Client, Read};
use sqlx::{Acquire, PgConnection, PgPool, postgres::PgAdvisoryLock};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

const PAUSE: Duration = Duration::from_secs(600);
/// What a join removed is kept this long, so that a wrong record can be
/// taken apart by hand.
const KEPT: Duration = Duration::from_secs(90 * 24 * 60 * 60);

/// How long a record that lists no names is not asked for again.
const ASK_AGAIN: Duration = Duration::from_secs(3600);

/// The names of records, as the service gave them. None where it lists none.
type Names = HashMap<Uuid, (Instant, Option<HashSet<String>>)>;

struct Entry {
    id: Uuid,
    title: String,
    by_hand: bool,
    songs: i64,
}

/// A name without accents, punctuation, case and a leading "The".
fn fold(name: &str) -> String {
    let lower = name
        .nfkc()
        .collect::<String>()
        .to_lowercase()
        .replace('&', " and ");
    let lower = lower.trim();
    lower
        .strip_prefix("the ")
        .unwrap_or(lower)
        // Only the accents of European scripts: other marks tell letters apart.
        .nfd()
        .filter(|c| !is_combining_mark(*c) || !('\u{300}'..='\u{36f}').contains(c))
        .nfc()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

pub async fn run(pool: &PgPool, client: &Client) {
    let mut names = Names::new();
    loop {
        if let Err(error) = pass(pool, client, &mut names).await {
            tracing::warn!(%error, "could not join the artist entries of one record");
        }
        tokio::time::sleep(PAUSE).await;
    }
}

async fn pass(pool: &PgPool, client: &Client, names: &mut Names) -> Result<()> {
    let lock = PgAdvisoryLock::new("heya:metadata:artist-join");
    let Some(mut held) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(());
    };
    let result = join_all(
        &mut held,
        client,
        names,
        &crate::storage::dir("artist-joins"),
    )
    .await;
    held.release_now().await?;
    result
}

/// The names that the record itself lists. A record that lists none proves no
/// name: its aliases hold misspellings too.
async fn known(client: &Client, names: &mut Names, record: Uuid) -> Option<HashSet<String>> {
    if let Some((read, found)) = names.get(&record)
        && (found.is_some() || read.elapsed() < ASK_AGAIN)
    {
        return found.clone();
    }
    let found = match client.record(record, None, None).await {
        Ok(Read::Found { value, .. }) => value
            .record
            .names
            .map(|list| list.iter().map(|name| fold(name)).collect()),
        Ok(_) => None,
        Err(error) => {
            tracing::debug!(%error, %record, "could not read the names of an artist");
            None
        }
    };
    names.insert(record, (Instant::now(), found.clone()));
    found
}

async fn join_all(
    conn: &mut PgConnection,
    client: &Client,
    names: &mut Names,
    saved: &Path,
) -> Result<()> {
    forget_old(saved);
    type Row = (Uuid, Uuid, Uuid, String, bool, i64, bool);
    let rows: Vec<Row> = sqlx::query_as(
        "WITH matched AS MATERIALIZED (
             SELECT e.library_id,m.provider_entity_key AS record,e.id,e.title,
                 m.review_choice_key IS NOT NULL AS by_hand
             FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
             WHERE e.kind='artist' AND e.available AND m.match_state='ready'
               AND m.provider_entity_key IS NOT NULL
         ), twice AS (
             SELECT library_id,record FROM matched GROUP BY 1,2 HAVING count(*)>1
         )
         SELECT library_id,record::uuid,id,title,by_hand,
             (SELECT count(*) FROM entities a JOIN entities t ON t.parent_id=a.id AND t.available
                 WHERE a.parent_id=matched.id),
             -- Whether more than its name ties the entry to the record.
             EXISTS (SELECT FROM music_contributors c WHERE c.artist_id=matched.id
                     AND c.source='provider' AND c.musicbrainz_key::text=matched.record::text)
             OR EXISTS (SELECT FROM entities a
                 JOIN entities t ON t.id=a.id OR t.parent_id=a.id
                 JOIN music_contributors c ON c.entity_id=t.id AND c.source='provider'
                     AND c.musicbrainz_key::text=matched.record::text
                 WHERE a.parent_id=matched.id)
             OR EXISTS (SELECT FROM entities a JOIN entities t ON t.parent_id=a.id
                 JOIN entity_files x ON x.entity_id=t.id
                 JOIN file_details d ON d.file_id=x.file_id AND d.key IN
                     ('probe_music_tag_musicbrainz_artistid',
                      'probe_music_tag_musicbrainz_albumartistid')
                 WHERE a.parent_id=matched.id AND strpos(lower(d.value),matched.record::text)>0)
         FROM matched JOIN twice USING (library_id,record)",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut records = BTreeMap::<(Uuid, Uuid), Vec<Entry>>::new();
    for (library, record, id, title, by_hand, songs, proven) in rows {
        if proven {
            records.entry((library, record)).or_default().push(Entry {
                id,
                title,
                by_hand,
                songs,
            });
        }
    }
    let mut joined = 0;
    for ((library, record), entries) in records {
        if entries.len() < 2 {
            continue;
        }
        // The names that the record knows are one artist, and so are two
        // spellings of one name that it does not know.
        let known = known(client, names, record).await.unwrap_or_default();
        let mut artists = BTreeMap::<String, Vec<Entry>>::new();
        for entry in entries {
            let name = fold(&entry.title);
            if name.is_empty() {
                continue;
            }
            let name = if known.contains(&name) {
                String::new()
            } else {
                name
            };
            artists.entry(name).or_default().push(entry);
        }
        for mut entries in artists.into_values() {
            if entries.len() < 2 {
                continue;
            }
            // A match made by hand stays, then the entry with the most songs.
            entries.sort_by_key(|e| (!e.by_hand, std::cmp::Reverse(e.songs), e.id));
            let keep = entries[0].id;
            let gone: Vec<Uuid> = entries[1..].iter().map(|e| e.id).collect();
            // One artist that cannot be joined now does not hold back the others.
            match join(conn, library, &record.to_string(), keep, &gone, saved).await {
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
             UNION SELECT entity_id FROM item_credits WHERE credit_type='artist' AND artist_id=ANY($1)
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
             'details',(SELECT jsonb_agg(to_jsonb(d)) FROM entity_fields d WHERE d.field_type='detail' AND entity_id=ANY($1)),
             'edits',(SELECT jsonb_agg(to_jsonb(o)) FROM entity_fields o WHERE o.field_type='edit' AND entity_id=ANY($1)),
             'credits',(SELECT jsonb_agg(to_jsonb(c)) FROM item_credits c WHERE c.credit_type='artist' AND artist_id=ANY($2)),
             'person_credits',(SELECT jsonb_agg(to_jsonb(c)) FROM credit_entries c
                 WHERE c.entry_type='person' AND artist_id=ANY($2)),
             'contributors',(SELECT jsonb_agg(to_jsonb(c)) FROM music_contributors c
                 WHERE artist_id=ANY($2)),
             'role_people',(SELECT jsonb_agg(to_jsonb(c)) FROM credit_totals c
                 WHERE c.entry_type='person' AND artist_id=ANY($2)),
             'albums',(SELECT jsonb_agg(jsonb_build_object('album',id,'artist',parent_id))
                 FROM entities WHERE parent_id=ANY($1)),
             'progress',(SELECT jsonb_agg(to_jsonb(p)-'chosen'-'hidden'-'shift_ms') FROM account_items p WHERE p.position_unit IS NOT NULL AND entity_id=ANY($1)),
             'lists',(SELECT jsonb_agg(to_jsonb(i)) FROM list_items i WHERE i.origin='saved' AND entity_id=ANY($1)),
             'plays',(SELECT jsonb_agg(to_jsonb(p)) FROM play_events p WHERE entity_id=ANY($1))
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
        "UPDATE entities SET parent_id=$1,changed_at=clock_timestamp() WHERE parent_id=ANY($2)",
        "UPDATE entities SET changed_at=clock_timestamp() WHERE $1::uuid IS NOT NULL
             AND id IN (SELECT entity_id FROM item_credits WHERE credit_type='artist' AND artist_id=ANY($2))",
        "INSERT INTO item_credits(credit_type,entity_id,artist_id,role,record,position)
             SELECT 'artist',entity_id,$1,role,record,position FROM item_credits WHERE credit_type='artist' AND artist_id=ANY($2)
             ON CONFLICT DO NOTHING",
        "DELETE FROM item_credits WHERE credit_type='artist' AND $1::uuid IS NOT NULL AND artist_id=ANY($2)",
        "UPDATE credit_entries SET artist_id=$1 WHERE entry_type='person' AND artist_id=ANY($2)",
        "UPDATE music_contributors SET artist_id=$1 WHERE artist_id=ANY($2)",
        "UPDATE credit_totals SET artist_id=$1 WHERE entry_type='person' AND artist_id=ANY($2)",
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
            "UPDATE entity_fields d SET entity_id=$1 WHERE d.field_type='detail' AND d.entity_id=$2 AND NOT EXISTS (
                 SELECT FROM entity_fields k WHERE k.field_type='detail' AND k.entity_id=$1 AND k.key=d.key)",
            "UPDATE entity_fields o SET entity_id=$1 WHERE o.field_type='edit' AND o.entity_id=$2 AND NOT EXISTS (
                 SELECT FROM entity_fields k WHERE k.field_type='edit' AND k.entity_id=$1 AND k.key=o.key)",
            // Only progress moves. Keep a choice already on the destination,
            // even if the source also has one.
            "WITH kept AS (
                 DELETE FROM account_items k USING account_items g
                 WHERE k.entity_id=$1 AND g.entity_id=$2 AND k.account_id=g.account_id
                   AND k.position_unit IS NULL AND k.shift_ms IS NOT NULL AND g.position_unit IS NOT NULL
                 RETURNING k.account_id,k.chosen,k.hidden,k.shift_ms
             )
             UPDATE account_items g SET (chosen,hidden,shift_ms)=(
                 SELECT chosen,hidden,shift_ms FROM kept WHERE account_id=g.account_id)
             WHERE g.entity_id=$2 AND g.position_unit IS NOT NULL
               AND (g.shift_ms IS NOT NULL OR g.account_id IN (SELECT account_id FROM kept))",
            "UPDATE account_items p SET entity_id=$1 WHERE p.position_unit IS NOT NULL AND p.entity_id=$2
             AND NOT EXISTS (SELECT FROM account_items k WHERE k.position_unit IS NOT NULL
                 AND k.entity_id=$1 AND k.account_id=p.account_id)",
            "UPDATE lists l SET current_item_id=k.id FROM list_items i JOIN list_items k
                 ON k.origin='saved' AND i.origin='saved' AND k.list_id=i.list_id AND k.entity_id=$1
             WHERE l.origin='saved' AND l.current_item_id=i.id AND i.entity_id=$2",
            "DELETE FROM list_items i WHERE i.origin='saved' AND i.entity_id=$2 AND EXISTS (
                 SELECT FROM list_items k WHERE k.origin='saved' AND k.list_id=i.list_id AND k.entity_id=$1)",
            "UPDATE list_items SET entity_id=$1 WHERE origin='saved' AND entity_id=$2",
            "UPDATE play_events SET entity_id=$1 WHERE entity_id=$2",
            "UPDATE playbacks SET entity_id=$1 WHERE entity_id=$2",
            "UPDATE playbacks SET next_entity_id=$1 WHERE next_entity_id=$2",
            "UPDATE lists SET queue_page_entity_id=$1 WHERE origin='saved' AND queue_page_entity_id=$2",
            "UPDATE lists SET queue_music_seed_id=$1 WHERE origin='saved' AND queue_music_seed_id=$2",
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
    super::project::refresh(&mut tx, library, &affected).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn moving_artist_progress_does_not_move_lyric_choices() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("artist_progress").await;
        crate::db::migrate(&pool).await?;
        // A transfer can have a choice on any entity, even though the
        // lyrics page only offers choices for tracks.
        sqlx::raw_sql(
            "INSERT INTO accounts(id,username,password_hash)
               SELECT md5(n)::uuid,n,'x' FROM unnest(ARRAY['one','two']) n;
             INSERT INTO libraries(id,name,kind) VALUES(md5('music')::uuid,'music','music');
             INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title)
               SELECT md5(k)::uuid,md5('music')::uuid,k,'artist',k,k,k FROM unnest(ARRAY['kept','gone']) k;
             INSERT INTO entity_specs(id,kind) SELECT id,'artist' FROM entities WHERE kind='artist';
             INSERT INTO entity_metadata(entity_id,kind,match_state,provider_entity_key,refreshed_at)
               SELECT id,'artist','ready',md5('record')::uuid,now() FROM entities WHERE kind='artist';
             INSERT INTO account_items(account_id,entity_id,position_unit,play_count,hidden,shift_ms)
               SELECT id,md5('gone')::uuid,'ms',4,'{}',25 FROM accounts;
             INSERT INTO account_items(account_id,entity_id,hidden,shift_ms)
               VALUES(md5('two')::uuid,md5('kept')::uuid,'{}',75);",
        )
        .execute(&pool)
        .await?;
        let (library, record, kept, gone): (Uuid, String, Uuid, Uuid) = sqlx::query_as(
            "SELECT md5('music')::uuid,md5('record')::uuid::text,md5('kept')::uuid,md5('gone')::uuid",
        )
        .fetch_one(&pool)
        .await?;
        let saved = tempfile::tempdir()?;
        let mut conn = pool.acquire().await?;
        assert!(join(&mut conn, library, &record, kept, &[gone], saved.path()).await?);
        let rows: Vec<(i32, Option<i32>)> = sqlx::query_as(
            "SELECT p.play_count,p.shift_ms FROM account_items p JOIN accounts a ON a.id=p.account_id
             WHERE p.position_unit IS NOT NULL AND p.entity_id=$1 ORDER BY a.username",
        )
        .bind(kept)
        .fetch_all(&pool)
        .await?;
        assert_eq!(rows, [(4, None), (4, Some(75))]);
        let path = std::fs::read_dir(saved.path())?.next().unwrap()?.path();
        let snapshot: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let progress = snapshot["progress"].as_array().unwrap();
        assert_eq!(progress.len(), 2);
        for row in progress {
            for key in ["chosen", "hidden", "shift_ms"] {
                assert!(row.get(key).is_none(), "progress snapshot contains {key}");
            }
        }
        Ok(())
    }
}
