//! Which person a name stands for among the credits of one album artist, or of
//! one compilation album, when a credit has no ID of its own.
//!
//! A credit without an ID goes to a person when the person is credited under
//! the same name on the same album, or elsewhere under the same album artist,
//! and no second person of that name is. The same name alone proves nothing.
//! The album artist's own name means the artist itself, and one word that two
//! people bear needs two songs or albums.
//! The rows are worked out from the credits of one library only, so that no
//! account learns anything from a library it cannot see.

use std::time::Instant;

use sqlx::PgPool;
use uuid::Uuid;

/// The note that credits changed since the last rebuild.
const JOB: &str = "music_names";
/// Changes are followed name by name. A pass over every credit makes up for
/// what no name tells, such as an artist who got an ID, and reads hundreds of
/// megabytes, so it is rare.
const BETWEEN_SECONDS: f64 = 21_600.0;
/// Past this many changed names, one pass over everything costs less than
/// looking up each.
const MANY: usize = 10_000;

/// The ID that stands for a credit's name where it has none itself. A credit
/// with a linked artist that has an ID, takes none.
macro_rules! derived_id {
    ($library:literal, $album:literal, $artist:literal, $folded:literal, $link:literal) => {
        concat!(
            "(SELECT p.mbid FROM music_name_people p WHERE p.library_id=",
            $library,
            " AND p.scope_id IN (",
            $album,
            ",",
            $artist,
            ") AND p.folded=",
            $folded,
            " AND NOT EXISTS (SELECT FROM entities_details k WHERE k.entity_id=",
            $link,
            " AND k.key='musicbrainz') LIMIT 1)"
        )
    };
}
pub(super) use derived_id;

/// The people that the credits show. The reading locks nothing of the library.
/// The three parts narrow it to some names; all of it hangs on the name, so the
/// rows of those names are the same either way.
macro_rules! wanted {
    ($keys:literal, $nameless:literal, $used:literal) => {
        concat!("
    CREATE TEMP TABLE wanted_names ON COMMIT DROP AS
    WITH artist_key AS MATERIALIZED (
        SELECT entity_id, min(lower(value)) AS mbid FROM entities_details
        WHERE key='musicbrainz' AND pg_input_is_valid(value,'uuid')", $keys, "
        GROUP BY entity_id HAVING min(lower(value))=max(lower(value))
    ), nameless AS MATERIALIZED (
        -- A linked artist with an ID is the file's own answer.
        SELECT DISTINCT library_id, album_id, folded FROM music_person_credits c
        WHERE mbid IS NULL
            AND NOT EXISTS (SELECT FROM artist_key k WHERE k.entity_id=c.artist_id)", $nameless, "
    ), album AS MATERIALIZED (
        -- A compilation artist stands for no one artist: its albums have nothing
        -- to do with each other.
        SELECT al.id, CASE WHEN lower(r.title) IN ('various artists','[unknown]')
                OR k.mbid IN ('89ad4ac3-39f7-470e-963a-56509c546377',
                              '125ec42a-7229-4250-afc5-e057484327fe')
            THEN al.id ELSE al.parent_id END AS scope_id,
            lower(btrim(r.title)) AS artist_name, k.mbid::uuid AS artist_mbid
        FROM (SELECT DISTINCT album_id FROM music_person_credits", $used, ") used
        JOIN entities al ON al.id=used.album_id
        JOIN entities r ON r.id=al.parent_id
        LEFT JOIN artist_key k ON k.entity_id=r.id
    ), need AS MATERIALIZED (
        SELECT DISTINCT n.library_id, a.scope_id, n.folded
        FROM nameless n JOIN album a ON a.id=n.album_id
    ), bearer AS (
        SELECT c.entity_id, c.library_id, c.album_id, c.folded, coalesce(c.mbid, k.mbid::uuid) AS mbid
        FROM music_person_credits c LEFT JOIN artist_key k ON k.entity_id=c.artist_id
        WHERE c.folded IN (SELECT folded FROM nameless)
            AND (c.mbid IS NOT NULL OR k.mbid IS NOT NULL)
    ), holder AS MATERIALIZED (
        SELECT library_id, folded, count(DISTINCT mbid) AS people FROM bearer GROUP BY 1,2
    )
    SELECT b.library_id, a.scope_id, b.folded, min(b.mbid::text)::uuid AS mbid
    FROM bearer b JOIN album a ON a.id=b.album_id
    JOIN need n ON n.library_id=b.library_id AND n.scope_id=a.scope_id AND n.folded=b.folded
    JOIN holder h ON h.library_id=b.library_id AND h.folded=b.folded
    GROUP BY 1,2,3 HAVING count(DISTINCT b.mbid)=1 AND CASE
        -- The album artist's own name means the album artist. A compilation
        -- album is its own scope and has no name to go by.
        WHEN bool_or(a.scope_id<>a.id AND b.folded=a.artist_name)
            THEN coalesce(min(b.mbid::text)::uuid=min(a.artist_mbid::text)::uuid,
                count(DISTINCT b.entity_id)>1)
        -- One word that the library knows as two people needs more than one
        -- song or album.
        ELSE strpos(b.folded,' ')>0 OR min(h.people)=1 OR count(DISTINCT b.entity_id)>1
    END")
    };
}

const WANTED: &str = wanted!("", "", "");

const WANTED_CHANGED: &str = wanted!(
    // As an array, so that each artist is looked up by itself.
    " AND entity_id = ANY(ARRAY(
        SELECT c.artist_id FROM music_person_credits c
        WHERE c.folded IN (SELECT folded FROM changed_names) AND c.artist_id IS NOT NULL
        UNION SELECT al.parent_id FROM music_person_credits c
        JOIN entities al ON al.id=c.album_id
        WHERE c.folded IN (SELECT folded FROM changed_names)))",
    " AND c.folded IN (SELECT folded FROM changed_names)",
    " WHERE folded IN (SELECT folded FROM changed_names)"
);

/// Note that credits changed.
pub(super) async fn changed(tx: &mut sqlx::PgConnection) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO background_rounds(job,marked_at,sweep_started_at,changes)
         VALUES($1,'epoch','epoch',1) ON CONFLICT(job) DO UPDATE SET changes=1
         WHERE background_rounds.changes<>1",
    )
    .bind(JOB)
    .execute(tx)
    .await?;
    Ok(())
}

/// Work the changed names, or everything if credits changed and the last pass
/// over everything is old. Only rows that differ are written, and their names
/// are counted again.
pub(super) async fn rebuild(pool: &PgPool) -> sqlx::Result<()> {
    let due: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM background_rounds WHERE job=$1
             AND (changes=0 OR marked_at>now()-make_interval(secs=>$2)))",
    )
    .bind(JOB)
    .bind(BETWEEN_SECONDS)
    .fetch_one(pool)
    .await?;
    let started = Instant::now();
    if due {
        noted(pool).await?;
    }
    let written = write(pool, due).await;
    if written.is_err() && due {
        changed(&mut *pool.acquire().await?).await?;
    }
    let written = written?;
    if written > 0 {
        tracing::info!(
            written,
            seconds = started.elapsed().as_secs(),
            "matched credit names to people"
        );
    }
    Ok(())
}

/// What changes from here on counts for the next pass over everything.
async fn noted(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO background_rounds(job,marked_at,sweep_started_at,changes)
         VALUES($1,now(),now(),0) ON CONFLICT(job) DO UPDATE
         SET marked_at=now(),sweep_started_at=now(),changes=0",
    )
    .bind(JOB)
    .execute(pool)
    .await?;
    Ok(())
}

async fn write(pool: &PgPool, mut all: bool) -> sqlx::Result<usize> {
    let mut tx = pool.begin().await?;
    // Taken with the work: a failed pass puts them back. One task runs the
    // rounds and this pass in turn; a second one could take a name here whose
    // credits it does not see yet.
    let mut names: Vec<String> = sqlx::query_scalar("DELETE FROM music_names_due RETURNING folded")
        .fetch_all(&mut *tx)
        .await?;
    names.sort_unstable();
    names.dedup();
    if !all && names.is_empty() {
        return Ok(0);
    }
    if !all && names.len() > MANY {
        noted(pool).await?;
        all = true;
    }
    if !all {
        sqlx::query("CREATE TEMP TABLE changed_names(folded text PRIMARY KEY) ON COMMIT DROP")
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO changed_names SELECT unnest($1::text[])")
            .bind(&names)
            .execute(&mut *tx)
            .await?;
        sqlx::query("ANALYZE changed_names")
            .execute(&mut *tx)
            .await?;
    }
    for statement in [
        "SET LOCAL work_mem='128MB'",
        "SET LOCAL statement_timeout='60s'",
        // A publication that holds an item goes first.
        "SET LOCAL lock_timeout='2s'",
        if all { WANTED } else { WANTED_CHANGED },
        "ANALYZE wanted_names",
    ] {
        sqlx::query(statement).execute(&mut *tx).await?;
    }
    // The old and the new person of a changed name are both counted again.
    let changed: Vec<(String, Uuid)> = sqlx::query_as(
        "WITH gone AS (
             DELETE FROM music_name_people p WHERE ($1 OR p.folded=ANY($2))
                 AND NOT EXISTS (SELECT FROM wanted_names w
                 WHERE w.library_id=p.library_id AND w.scope_id=p.scope_id
                     AND w.folded=p.folded AND w.mbid=p.mbid)
             RETURNING folded,mbid)
         SELECT folded,mbid FROM gone",
    )
    .bind(all)
    .bind(&names)
    .fetch_all(&mut *tx)
    .await?;
    let added: Vec<(String, Uuid)> = sqlx::query_as(
        "INSERT INTO music_name_people(library_id,scope_id,folded,mbid)
         SELECT w.library_id,w.scope_id,w.folded,w.mbid FROM wanted_names w
         JOIN entities e ON e.id=w.scope_id
         ON CONFLICT(library_id,scope_id,folded) DO NOTHING
         RETURNING folded,mbid",
    )
    .fetch_all(&mut *tx)
    .await?;
    let (names, ids): (Vec<String>, Vec<Uuid>) = changed.into_iter().chain(added).unzip();
    sqlx::query(
        "INSERT INTO music_credit_names(work,folded,mbid)
         SELECT DISTINCT false,folded,mbid FROM unnest($1::text[],$2::uuid[]) AS c(folded,mbid)",
    )
    .bind(&names)
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(names.len())
}
