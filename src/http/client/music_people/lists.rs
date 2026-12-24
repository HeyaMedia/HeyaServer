//! Keep the rows of the Credits page equal to the credits. Triggers note the
//! items whose credits changed, and a round writes their credits to
//! `music_person_credits` and `music_work_credits` and counts again only the
//! names and works that they carry. A read of all credits fills the page until
//! those tables are filled, and once a day after that.
use sqlx::PgPool;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// From a `credit` step to the people of the page, as `fresh`. `$artists`
/// narrows the artists that are read, `$keys` the people that are listed.
macro_rules! people_from {
    ($artists:literal, $keys:literal) => {
        concat!(
            "
        named AS MATERIALIZED (
            SELECT c.library_id,c.role,c.name,c.folded,c.mbid,c.artist_id,c.track_id,c.album_id
            FROM credit c WHERE c.",
            any_role!(),
            "),
        alias AS (
            SELECT folded,min(mbid::text)::uuid AS mbid FROM named WHERE mbid IS NOT NULL
            GROUP BY folded HAVING count(DISTINCT mbid)=1),
        artist AS (
            SELECT a.id,min(lower(d.value)) AS first,max(lower(d.value)) AS last FROM entities a
            LEFT JOIN entities_details d ON d.entity_id=a.id AND d.key='musicbrainz'
            WHERE a.kind='artist' AND a.available ",
            $artists,
            " GROUP BY a.id),
        person AS (
            SELECT n.library_id,n.role,n.name,n.track_id,n.album_id,
                coalesce(n.mbid,a.mbid) AS mbid,
                coalesce('mbid:'||coalesce(n.mbid,a.mbid)::text,'name:'||n.folded) AS key,
                -- An artist that carries another ID is someone else.
                CASE WHEN coalesce(n.mbid,a.mbid) IS NULL OR artist.first IS NULL
                    OR (artist.first,artist.last)
                        =(coalesce(n.mbid,a.mbid)::text,coalesce(n.mbid,a.mbid)::text)
                    THEN artist.id END AS artist_id
            FROM named n LEFT JOIN alias a ON n.mbid IS NULL AND a.folded=n.folded
            LEFT JOIN artist ON artist.id=n.artist_id),
        listed AS (
            SELECT library_id,role,key,mode() WITHIN GROUP (ORDER BY name) AS name,
                string_agg(DISTINCT name,E'\\n' ORDER BY name) AS spellings,mbid,
                mode() WITHIN GROUP (ORDER BY artist_id) AS artist_id,
                count(DISTINCT track_id)::int AS tracks,count(DISTINCT album_id)::int AS albums
            FROM person ",
            $keys,
            " GROUP BY library_id,role,key,mbid),
        fresh AS MATERIALIZED (
            SELECT listed.*,md5(ROW(role,key,name,spellings,mbid,artist_id,tracks,albums)::text)::uuid
                AS fingerprint FROM listed),"
        )
    };
}

/// From the steps of `works!` to the works of the page, as `fresh`. `$names`
/// gives the name of each composer, `$only` narrows the works that are listed.
macro_rules! works_listed {
    ($names:literal, $only:literal) => {
        concat!(
            "
        placed AS (SELECT al.library_id,i.* FROM identified i
            JOIN entities al ON al.id=i.album_id ",
            $only,
            "),
        composed_by AS (
            SELECT u.library_id,u.key,array_agg(u.composer ORDER BY u.composer) AS keys,
                array_agg(n.name ORDER BY lower(n.name),n.key)
                    FILTER (WHERE n.name IS NOT NULL) AS names
            FROM (SELECT DISTINCT p.library_id,p.key,k.composer FROM placed p
                CROSS JOIN unnest(p.keys) AS k(composer)) u
            LEFT JOIN ",
            $names,
            " n ON n.key=u.composer GROUP BY u.library_id,u.key),
        listed AS (
            SELECT p.library_id,p.key,mode() WITHIN GROUP (ORDER BY p.title) AS title,
                string_agg(DISTINCT p.title,E'\\n' ORDER BY p.title) AS spellings,p.mbid,
                count(DISTINCT p.album_id)::int AS recordings,
                count(DISTINCT coalesce(p.number::text,lower(p.movement)))::int AS movements
            FROM placed p GROUP BY p.library_id,p.key,p.mbid HAVING count(p.title)>0),
        whole AS (
            SELECT l.*,coalesce(c.keys,'{}') AS composer_keys,
                coalesce(c.names,'{}') AS composers
            FROM listed l LEFT JOIN composed_by c ON c.library_id=l.library_id AND c.key=l.key),
        fresh AS MATERIALIZED (
            SELECT whole.*,md5(ROW(key,title,spellings,mbid,composer_keys,composers,recordings,
                movements)::text)::uuid AS fingerprint FROM whole),"
        )
    };
}

static EDITED: Notify = Notify::const_new();
const LOOK: Duration = Duration::from_secs(5 * 60);
/// While credits keep changing, a pass runs this often at most.
const BETWEEN: Duration = Duration::from_secs(30 * 60);
const JOB: &str = "music_credits_page";
/// The first filling of the stored credits: `sweep_after` is how far it got,
/// `changes` is 1 when it is done.
const FILL: &str = "music_credits_fill";
/// Items that a round, or a slice of the first filling, takes at most.
const ROUND: i64 = 2_000;
const SLICE: i64 = 5_000;
const EVERY: Duration = Duration::from_secs(60);
const BACKLOG: Duration = Duration::from_secs(20);
/// Off until the rounds are shown to hold no lock for long. The read of
/// everything keeps the page.
const ROUNDS: bool = false;
/// More names than this are counted by the read of everything.
const MANY: usize = 40_000;

/// Someone changed the library by hand and expects to see it.
pub(crate) fn edited() {
    EDITED.notify_one();
}

pub(crate) async fn follow(pool: PgPool, stop: CancellationToken) -> anyhow::Result<()> {
    let mut asked = false;
    // A start has enough to do. The rows of the last pass are still there.
    tokio::select! {
        () = stop.cancelled() => return Ok(()),
        () = tokio::time::sleep(Duration::from_secs(60)) => {}
    }
    loop {
        let wait = match step(&pool, asked).await {
            Ok(true) => BACKLOG,
            Ok(false) => EVERY,
            Err(error) => {
                tracing::warn!(%error, "could not list the music credits");
                LOOK
            }
        };
        asked = false;
        tokio::select! {
            () = stop.cancelled() => return Ok(()),
            () = tokio::time::sleep(wait) => {}
            () = EDITED.notified() => {
                asked = true;
                // One edit is often followed by more.
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// One step of whatever is to do. True: more is waiting.
async fn step(pool: &PgPool, asked: bool) -> sqlx::Result<bool> {
    if !ROUNDS {
        look(pool, asked).await?;
        return Ok(false);
    }
    let fill: Option<(Option<Uuid>, i64)> =
        sqlx::query_as("SELECT sweep_after,changes FROM background_rounds WHERE job=$1")
            .bind(FILL)
            .fetch_optional(pool)
            .await?;
    if !matches!(fill, Some((_, 1))) {
        // Until the filling is done, the read of everything keeps the page.
        look(pool, asked).await?;
        self::fill(pool, fill.and_then(|(after, _)| after)).await?;
        return Ok(true);
    }
    let daily: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM background_rounds WHERE job=$1
             AND marked_at>now()-interval '1 day')",
    )
    .bind(JOB)
    .fetch_one(pool)
    .await?;
    let more = round(pool).await?;
    if daily {
        pass(pool).await?;
        sqlx::query(
            "INSERT INTO background_rounds(job,marked_at,sweep_started_at)
             VALUES($1,now(),now()) ON CONFLICT(job) DO UPDATE
             SET marked_at=excluded.marked_at,sweep_started_at=excluded.sweep_started_at",
        )
        .bind(JOB)
        .execute(pool)
        .await?;
    }
    Ok(more)
}

/// Run a pass if someone asked, or if something changed and the last pass is
/// old enough. One runs each day whatever the counts say.
async fn look(pool: &PgPool, asked: bool) -> sqlx::Result<()> {
    // Grows or shrinks with the credits, the works and what can be played.
    let changes: i64 = sqlx::query_scalar(
        "SELECT (SELECT coalesce(sum(n_tup_ins+n_tup_upd+n_tup_del),0)::bigint
                 FROM pg_stat_user_tables
                 WHERE relname IN ('music_contributors','music_works'))
             +(SELECT count(*) FROM entities WHERE NOT available AND kind IN ('album','track'))
             +(SELECT count(*) FROM libraries WHERE removed_at IS NOT NULL)",
    )
    .fetch_one(pool)
    .await?;
    let due: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM background_rounds WHERE job=$1
             AND marked_at>now()-interval '1 day'
             AND (changes=$2 OR marked_at>now()-make_interval(secs=>$3)))",
    )
    .bind(JOB)
    .bind(changes)
    // A pass must not miss its turn by the seconds that the last one took.
    .bind((BETWEEN - LOOK / 2).as_secs_f64())
    .fetch_one(pool)
    .await?;
    if !(asked || due) {
        return Ok(());
    }
    let started: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(pool)
        .await?;
    pass(pool).await?;
    sqlx::query(
        "INSERT INTO background_rounds(job,marked_at,sweep_started_at,changes)
         VALUES($1,$2,$2,$3) ON CONFLICT(job) DO UPDATE
         SET marked_at=excluded.marked_at,sweep_started_at=excluded.sweep_started_at,
             changes=excluded.changes",
    )
    .bind(JOB)
    .bind(started)
    .bind(changes)
    .execute(pool)
    .await?;
    Ok(())
}

async fn pass(pool: &PgPool) -> sqlx::Result<()> {
    let started = Instant::now();
    // Both statements group several hundred thousand credits. They would
    // write their sorts to disk with the usual memory.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL work_mem = '256MB'")
        .execute(&mut *tx)
        .await?;
    let people = sqlx::query(concat!(
        "WITH ",
        credit!("JOIN libraries own ON own.id=e.library_id"),
        ",",
        people_from!("", ""),
        "
        gone AS (
            DELETE FROM music_role_people p WHERE NOT EXISTS (SELECT FROM fresh f
                WHERE f.library_id=p.library_id AND f.fingerprint=p.fingerprint))
        INSERT INTO music_role_people(library_id,fingerprint,role,key,name,spellings,mbid,
            artist_id,tracks,albums)
        SELECT library_id,fingerprint,role,key,name,spellings,mbid,artist_id,tracks,albums
        FROM fresh ON CONFLICT DO NOTHING"
    ))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let works = sqlx::query(concat!(
        works!("true", "JOIN libraries own ON own.id=e.library_id"),
        ",",
        works_listed!("names", ""),
        "
        gone AS (
            DELETE FROM music_work_titles w WHERE NOT EXISTS (SELECT FROM fresh f
                WHERE f.library_id=w.library_id AND f.fingerprint=w.fingerprint))
        INSERT INTO music_work_titles(library_id,fingerprint,key,title,spellings,mbid,
            composer_keys,composers,recordings,movements)
        SELECT library_id,fingerprint,key,title,spellings,mbid,composer_keys,composers,
            recordings,movements
        FROM fresh ON CONFLICT DO NOTHING"
    ))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    if people + works > 0 {
        tracing::info!(
            people,
            works,
            seconds = started.elapsed().as_secs(),
            "listed music credits"
        );
    }
    Ok(())
}

/// Replace the stored credits of `items`. With `note`, their names and works are
/// listed to be counted again; those of the rows that go are noted by a trigger.
async fn store(tx: &mut sqlx::PgConnection, items: &[Uuid], note: bool) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM music_person_credits WHERE entity_id=ANY($1)")
        .bind(items)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM music_work_credits WHERE entity_id=ANY($1)")
        .bind(items)
        .execute(&mut *tx)
        .await?;
    // What `credit!` reads.
    sqlx::query(
        "WITH stored AS (
            INSERT INTO music_person_credits(entity_id,n,album_id,library_id,role,name,folded,
                mbid,artist_id)
            SELECT c.entity_id,row_number() OVER (PARTITION BY c.entity_id
                    ORDER BY c.source,c.ordinal),
                CASE WHEN e.kind='track' THEN al.id ELSE e.id END,e.library_id,c.role,c.name,
                lower(btrim(c.name)),c.musicbrainz_key,c.artist_id
            FROM music_contributors c
            JOIN entities e ON e.id=c.entity_id AND e.available
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            LEFT JOIN entities al ON e.kind='track' AND al.id=e.parent_id AND al.available
            WHERE c.entity_id=ANY($1)
                AND (e.kind='album' OR (e.kind='track' AND al.id IS NOT NULL))
            RETURNING folded,mbid)
        INSERT INTO music_credit_names(work,folded,mbid)
        SELECT DISTINCT false,folded,mbid FROM stored WHERE $2",
    )
    .bind(items)
    .bind(note)
    .execute(&mut *tx)
    .await?;
    // What the `work` step of `works!` reads.
    sqlx::query(
        "WITH stored AS (
            INSERT INTO music_work_credits(entity_id,n,album_id,library_id,mbid,title,folded,
                movement,number)
            SELECT w.entity_id,row_number() OVER (PARTITION BY w.entity_id
                    ORDER BY w.source,w.ordinal),
                al.id,e.library_id,w.musicbrainz_key,nullif(btrim(w.title),''),
                lower(nullif(btrim(w.title),'')),nullif(btrim(w.movement),''),w.movement_number
            FROM music_works w
            JOIN entities e ON e.id=w.entity_id AND e.available
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN entities al ON al.id=e.parent_id AND al.available
            WHERE w.entity_id=ANY($1)
            RETURNING folded,mbid)
        INSERT INTO music_credit_names(work,folded,mbid)
        SELECT DISTINCT true,folded,mbid FROM stored WHERE $2",
    )
    .bind(items)
    .bind(note)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Store the next slice of all credits. After the last one, a read of everything
/// sets the page, and the rounds take over.
async fn fill(pool: &PgPool, after: Option<Uuid>) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    let items: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entities WHERE id>$1 AND kind IN ('album','track') ORDER BY id LIMIT $2",
    )
    .bind(after.unwrap_or_default())
    .bind(SLICE)
    .fetch_all(&mut *tx)
    .await?;
    let done = items.is_empty();
    if done {
        // Names noted before the read below are part of what it reads.
        let noted: i64 = sqlx::query_scalar("SELECT coalesce(max(id),0) FROM music_credit_names")
            .fetch_one(pool)
            .await?;
        pass(pool).await?;
        sqlx::query("DELETE FROM music_credit_names WHERE id<=$1")
            .bind(noted)
            .execute(&mut *tx)
            .await?;
    } else {
        store(&mut tx, &items, false).await?;
    }
    sqlx::query(
        "INSERT INTO background_rounds(job,marked_at,sweep_started_at,sweep_after,changes)
         VALUES($1,now(),now(),$2,$3) ON CONFLICT(job) DO UPDATE
         SET marked_at=excluded.marked_at,sweep_after=excluded.sweep_after,
             changes=excluded.changes",
    )
    .bind(FILL)
    .bind(items.last())
    .bind(i64::from(done))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if done {
        tracing::info!("stored all music credits");
    }
    Ok(())
}

/// Store the credits of the items that changed, and count their names and works
/// again. True: more items are waiting.
async fn round(pool: &PgPool) -> sqlx::Result<bool> {
    let due: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM music_credits_due)
             OR EXISTS (SELECT FROM music_credit_names)",
    )
    .fetch_one(pool)
    .await?;
    if !due {
        return Ok(false);
    }
    let started = Instant::now();
    // The credits are stored in a short transaction of their own: it locks the
    // rows that the stored credits refer to, which writers of the library wait
    // for.
    let mut tx = pool.begin().await?;
    // What is deleted here is read below, in the same transaction.
    let items: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM music_credits_due WHERE entity_id IN (
             SELECT entity_id FROM music_credits_due ORDER BY entity_id LIMIT $1 FOR UPDATE)
         RETURNING entity_id",
    )
    .bind(ROUND)
    .fetch_all(&mut *tx)
    .await?;
    store(&mut tx, &items, true).await?;
    // An artist among them: the credits that name them. An album: the works on
    // it, whose composers may be the album's.
    sqlx::query(
        "INSERT INTO music_credit_names(work,folded,mbid)
         SELECT DISTINCT false,folded,mbid FROM music_person_credits WHERE artist_id=ANY($1)
         UNION ALL
         SELECT DISTINCT true,folded,mbid FROM music_work_credits WHERE album_id=ANY($1)",
    )
    .bind(&items)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    // The names stay listed until their count is committed.
    let mut tx = pool.begin().await?;
    // The planner expects one row from each step of the counts and would nest
    // them, which takes minutes instead of seconds.
    for setting in [
        "SET LOCAL work_mem = '64MB'",
        "SET LOCAL enable_nestloop = off",
        "SET LOCAL statement_timeout = '90s'",
    ] {
        sqlx::query(setting).execute(&mut *tx).await?;
    }
    let noted: Vec<(bool, Option<String>, Option<Uuid>)> =
        sqlx::query_as("DELETE FROM music_credit_names RETURNING work,folded,mbid")
            .fetch_all(&mut *tx)
            .await?;
    let mut names = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut titles = BTreeSet::new();
    let mut work_ids = BTreeSet::new();
    for (work, folded, mbid) in noted {
        if work {
            titles.extend(folded);
            work_ids.extend(mbid);
        } else {
            names.extend(folded);
            ids.extend(mbid);
        }
    }
    let names: Vec<String> = names.into_iter().collect();
    let ids: Vec<Uuid> = ids.into_iter().collect();
    if names.len() + titles.len() > MANY {
        tx.commit().await?;
        pass(pool).await?;
        return Ok(items.len() as i64 == ROUND);
    }
    // A composer who changed changes the works that they wrote.
    let theirs: Vec<(Option<String>, Option<Uuid>)> = sqlx::query_as(
        "WITH composer AS MATERIALIZED (
            SELECT entity_id FROM music_person_credits WHERE role='composer'
                AND folded=ANY(ARRAY(SELECT unnest($1::text[]) UNION
                    SELECT folded FROM music_person_credits WHERE mbid=ANY($2))))
         SELECT folded,mbid FROM music_work_credits
             WHERE entity_id=ANY(ARRAY(SELECT entity_id FROM composer))
         UNION
         SELECT folded,mbid FROM music_work_credits
             WHERE album_id=ANY(ARRAY(SELECT entity_id FROM composer))",
    )
    .bind(&names)
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    for (folded, mbid) in theirs {
        titles.extend(folded);
        work_ids.extend(mbid);
    }
    let titles: Vec<String> = titles.into_iter().collect();
    let work_ids: Vec<Uuid> = work_ids.into_iter().collect();
    // Works first: each insert locks its library until the commit, and the
    // count of the works takes the longest.
    let works = count_works(&mut tx, &titles, &work_ids).await?;
    let people = count_people(&mut tx, &names, &ids).await?;
    tx.commit().await?;
    if people + works > 0 {
        tracing::debug!(
            items = items.len(),
            people,
            works,
            milliseconds = started.elapsed().as_millis() as u64,
            "listed changed music credits"
        );
    }
    Ok(items.len() as i64 == ROUND)
}

/// Count the people again who have one of these names or IDs.
async fn count_people(
    tx: &mut sqlx::PgConnection,
    names: &[String],
    ids: &[Uuid],
) -> sqlx::Result<u64> {
    if names.is_empty() && ids.is_empty() {
        return Ok(0);
    }
    // Under an ID count its own credits and those of the names that have no
    // other ID, so the IDs of each name are read too, and their names.
    let result = sqlx::query(concat!(
        "WITH m AS MATERIALIZED (
            SELECT unnest($2::uuid[]) AS mbid UNION
            SELECT mbid FROM music_person_credits WHERE folded=ANY($1) AND mbid IS NOT NULL),
        g AS MATERIALIZED (
            SELECT unnest($1::text[]) AS folded UNION
            SELECT folded FROM music_person_credits WHERE mbid=ANY(ARRAY(SELECT mbid FROM m))),
        credit AS MATERIALIZED (
            SELECT library_id,role,name,folded,mbid,artist_id,
                CASE WHEN entity_id<>album_id THEN entity_id END AS track_id,album_id
            FROM music_person_credits WHERE folded=ANY(ARRAY(SELECT folded FROM g))),
        keys AS MATERIALIZED (
            SELECT 'mbid:'||mbid::text AS key FROM m UNION SELECT 'name:'||unnest($1::text[])),",
        people_from!(
            "AND a.id IN (SELECT artist_id FROM named)",
            "WHERE key IN (SELECT key FROM keys)"
        ),
        "
        gone AS (
            DELETE FROM music_role_people p WHERE p.key=ANY(ARRAY(SELECT key FROM keys))
                AND NOT EXISTS (SELECT FROM fresh f
                    WHERE f.library_id=p.library_id AND f.fingerprint=p.fingerprint))
        INSERT INTO music_role_people(library_id,fingerprint,role,key,name,spellings,mbid,
            artist_id,tracks,albums)
        SELECT library_id,fingerprint,role,key,name,spellings,mbid,artist_id,tracks,albums
        FROM fresh ON CONFLICT DO NOTHING"
    ))
    .bind(names)
    .bind(ids)
    .execute(tx)
    .await?;
    Ok(result.rows_affected())
}

/// Count the works again that have one of these lowercase titles or IDs.
async fn count_works(
    tx: &mut sqlx::PgConnection,
    titles: &[String],
    ids: &[Uuid],
) -> sqlx::Result<u64> {
    if titles.is_empty() && ids.is_empty() {
        return Ok(0);
    }
    // As for people: an ID takes the rows of a title that has no other ID.
    let result = sqlx::query(concat!(
        "WITH m AS MATERIALIZED (
            SELECT unnest($2::uuid[]) AS mbid UNION
            SELECT mbid FROM music_work_credits WHERE folded=ANY($1) AND mbid IS NOT NULL),
        g AS MATERIALIZED (
            SELECT unnest($1::text[]) AS folded UNION
            SELECT folded FROM music_work_credits
            WHERE mbid=ANY(ARRAY(SELECT mbid FROM m)) AND folded IS NOT NULL),
        work AS MATERIALIZED (
            SELECT entity_id AS track_id,album_id,mbid,title,folded,movement,number,
                0 AS priority,n AS ordinal
            FROM music_work_credits
            WHERE folded=ANY(ARRAY(SELECT folded FROM g))
                OR mbid=ANY(ARRAY(SELECT mbid FROM m))),
        credit AS NOT MATERIALIZED (
            SELECT entity_id,role,name,folded,mbid FROM music_person_credits
            WHERE folded=ANY(ARRAY(SELECT folded FROM music_person_credits
                WHERE role='composer' AND entity_id=ANY(ARRAY(
                    SELECT track_id FROM work UNION SELECT album_id FROM work))))),
        ",
        works_from!(),
        // The name of a composer is the one most of all their works use, not
        // only of the works that are counted here.
        ",
        theirs AS MATERIALIZED (
            SELECT entity_id,role,name,folded,mbid FROM music_person_credits
            WHERE folded=ANY(ARRAY(SELECT folded FROM composer UNION
                SELECT folded FROM music_person_credits WHERE mbid=ANY(ARRAY(
                    SELECT substr(key,6)::uuid FROM composed WHERE key LIKE 'mbid:%'))))),
        their_alias AS (
            SELECT folded,min(mbid::text)::uuid AS mbid FROM theirs
            WHERE mbid IS NOT NULL GROUP BY folded HAVING count(DISTINCT mbid)=1),
        keyed AS MATERIALIZED (
            SELECT t.entity_id,t.name,k.key FROM theirs t
            LEFT JOIN their_alias a ON t.mbid IS NULL AND a.folded=t.folded
            CROSS JOIN LATERAL (SELECT
                coalesce('mbid:'||coalesce(t.mbid,a.mbid)::text,'name:'||t.folded) AS key) k
            WHERE t.role='composer' AND k.key IN (SELECT key FROM composed)),
        all_names AS (
            SELECT key,mode() WITHIN GROUP (ORDER BY name) AS name FROM (
                SELECT k.key,k.name FROM keyed k WHERE EXISTS (
                    SELECT FROM music_work_credits w WHERE w.entity_id=k.entity_id)
                UNION ALL
                SELECT k.key,k.name FROM keyed k
                JOIN (SELECT DISTINCT entity_id,album_id FROM music_work_credits
                    WHERE album_id=ANY(ARRAY(SELECT entity_id FROM keyed))) w
                    ON w.album_id=k.entity_id
                WHERE NOT EXISTS (SELECT FROM music_person_credits o
                    WHERE o.entity_id=w.entity_id AND o.role='composer')) both_ways
            GROUP BY key),",
        works_listed!(
            "all_names",
            "WHERE i.mbid IN (SELECT mbid FROM m)
                OR (i.mbid IS NULL AND i.folded IN (SELECT unnest($1::text[])))"
        ),
        "
        gone AS (
            DELETE FROM music_work_titles w
            WHERE (w.mbid IN (SELECT mbid FROM m)
                    OR (w.mbid IS NULL AND lower(w.title) IN (SELECT unnest($1::text[]))))
                AND NOT EXISTS (SELECT FROM fresh f
                    WHERE f.library_id=w.library_id AND f.fingerprint=w.fingerprint))
        INSERT INTO music_work_titles(library_id,fingerprint,key,title,spellings,mbid,
            composer_keys,composers,recordings,movements)
        SELECT library_id,fingerprint,key,title,spellings,mbid,composer_keys,composers,
            recordings,movements
        FROM fresh ON CONFLICT DO NOTHING"
    ))
    .bind(titles)
    .bind(ids)
    .execute(tx)
    .await?;
    Ok(result.rows_affected())
}
