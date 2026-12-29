use super::*;

/// A library of invented songs, `f1` to `f{songs}`.
async fn library(pool: &PgPool, songs: i32) -> Result<()> {
    crate::db::migrate(pool).await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','music');
         INSERT INTO library_paths(id,library_id,path) VALUES (md5('p')::uuid,md5('l')::uuid,'/m');
         INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,class,
                 content_stamp,status,duration_ms)
             SELECT md5('f'||n)::uuid,md5('l')::uuid,md5('p')::uuid,n||'.flac',1,now(),'primary',
                 's'||n,'ok',200000 FROM generate_series(1,{songs}) n;
         UPDATE library_files SET inspection_pending=false,rescan_needed=false,
             verification_needed=false;
         INSERT INTO file_streams(file_id,stream_index,kind,codec)
             SELECT id,0,'audio','flac' FROM library_files;
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
             SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,k,md5(parent)::uuid
             FROM (VALUES ('artist',NULL),('album','artist')) AS s(k,parent);
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
             SELECT id,library_id,path,path,path,path,'track',md5('album')::uuid FROM library_files;
         INSERT INTO entity_files(entity_id,file_id) SELECT id,id FROM library_files;"
    )))
    .execute(pool)
    .await?;
    Ok(())
}

async fn file(pool: &PgPool, n: i32) -> sqlx::Result<Uuid> {
    sqlx::query_scalar("SELECT md5('f'||$1::int)::uuid")
        .bind(n)
        .fetch_one(pool)
        .await
}

async fn state(pool: &PgPool, n: i32, step: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT version||' '||state FROM file_steps WHERE file_id=md5('f'||$1::int)::uuid AND step=$2",
    )
    .bind(n)
    .bind(step)
    .fetch_optional(pool)
    .await
}

#[test]
fn the_list_of_steps_is_sound() {
    for (n, step) in ALL.iter().enumerate() {
        assert!(find(step.name).unwrap().is(step));
        assert!(!step.version().is_empty());
        // What a step needs stands before it.
        for before in step.after {
            assert!(ALL[..n].iter().any(|one| one.name == *before));
        }
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_list_is_filled_from_what_was_there() -> Result<()> {
    let pg = crate::test_postgres::Postgres::start().await;
    let (_, pool) = pg.database("steps_test").await;
    library(&pool, 9).await?;
    // 1 has everything, 2 only measurements, 3 a model of before, 4 is silent,
    // 5 cannot be read, 6 and 7 wait for AcoustID, 8 was replaced since, and 9
    // has nothing.
    sqlx::raw_sql(
        "UPDATE passes SET done_at=NULL WHERE pass_type='fill';
         INSERT INTO sonic_analysis(file_id,model_version,embedding,clap_version,clap_embedding,
                 analyzed_ms,loudness_lufs,true_peak_dbtp,loudness_blocks,fingerprint)
             SELECT md5('f'||n)::uuid,CASE n WHEN 1 THEN 'discogs-1-mel96-v1' ELSE 'earlier' END,
                 array_fill(0.1::real,ARRAY[1280]),'clap2-small-audioxl-v1',
                 array_fill(0.1::real,ARRAY[512]),1000,-9,-1,'{1}','\\x01'
             FROM unnest(ARRAY[1,3]) n;
         INSERT INTO sonic_analysis(file_id,loudness_lufs,true_peak_dbtp,loudness_blocks,fingerprint)
             SELECT md5('f'||n)::uuid,-9,-1,'{1}','\\x01' FROM unnest(ARRAY[2,6,7,8]) n;
         INSERT INTO file_mix(file_id,has_beats,length_ms,sound_start_ms,sound_end_ms,opening,ending,
                 ending_start_ms) VALUES (md5('f1')::uuid,true,200000,0,200000,'\\x01','\\x01',0);
         UPDATE library_files SET duration_ms=30000 WHERE id=md5('f2')::uuid;
         INSERT INTO steps(family,done_at,file_id,stamp,result,parts,decoded_ms) VALUES
             ('diagnosis',now(),md5('f4')::uuid,'s4','silent','{loudness}',0),
             ('diagnosis',now(),md5('f5')::uuid,'s5','unreadable','{fingerprint}',0),
             ('diagnosis',now(),md5('f8')::uuid,'other','unreadable','{analysis}',0);
         UPDATE sonic_analysis SET acoustid_stamp='s2',acoustid_outcome='no_match'
             WHERE file_id=md5('f2')::uuid;
         UPDATE sonic_analysis SET acoustid_stamp='s6',acoustid_error='pending',
             acoustid_key=md5('k')::uuid,acoustid_attempts=2,acoustid_retry_at=now()
             WHERE file_id=md5('f6')::uuid;
         UPDATE sonic_analysis SET acoustid_stamp='s7',acoustid_error='unavailable',
             acoustid_attempts=1,acoustid_retry_at=now() WHERE file_id=md5('f7')::uuid;",
    )
    .execute(&pool)
    .await?;
    let count = async || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM file_steps")
            .fetch_one(&pool)
            .await
    };

    // Before it is through, a song without a row is not known, and not missing.
    assert!(!ready(&pool).await?);
    let before = counts::progress(&pool).await?.0;
    let before = serde_json::to_value(before)?;
    assert_eq!(
        (&before[4]["missing"], &before[4]["unknown"]),
        (&0.into(), &9.into())
    );
    // A transfer brings the existing receipts with it. An empty beat answer
    // has its own receipt. A model in the measurements can disagree with it.
    sqlx::raw_sql(
        "INSERT INTO file_steps(file_id,step,version,stamp,state,done_at)
         SELECT f.id,s.step,s.version,f.content_stamp,s.state,now()
         FROM library_files f CROSS JOIN (VALUES
             ('loudness','1','done'), ('levels','1','done'), ('fingerprint','1','done'),
             ('styles','discogs-1-mel96-v1','done'), ('clap','clap2-small-audioxl-v1','done'),
             ('edges','1','done'), ('beats','1','nothing')
         ) s(step,version,state) WHERE f.id=md5('f1')::uuid",
    )
    .execute(&pool)
    .await?;
    // A transfer can have receipts even for songs beyond the fill cursor.
    assert!(
        missing(&pool, file(&pool, 1).await?, &ALL[..6])
            .await?
            .is_empty()
    );
    assert_eq!(count().await?, 7);
    // Asking for a silent song fills only its own diagnosis.
    assert!(
        missing(&pool, file(&pool, 4).await?, &[&LOUDNESS])
            .await?
            .is_empty()
    );
    assert_eq!(
        state(&pool, 4, "loudness").await?.as_deref(),
        Some("1 unfit")
    );
    assert_eq!(state(&pool, 5, "loudness").await?, None);

    sqlx::raw_sql(
        "INSERT INTO file_steps(file_id,step,version,stamp,state)
         SELECT id,'loudness','1',content_stamp,'done' FROM library_files WHERE id=md5('f2')::uuid
         UNION ALL SELECT id,'styles','earlier',content_stamp,'done' FROM library_files WHERE id=md5('f3')::uuid;
         UPDATE sonic_analysis SET model_version='different' WHERE file_id=md5('f3')::uuid;
         UPDATE sonic_analysis SET embedding=array_fill(0.1::real,ARRAY[1280]) WHERE file_id=md5('f2')::uuid",
    ).execute(&pool).await?;
    fill(&pool).await?;
    assert!(ready(&pool).await?);
    let all = count().await?;
    for (n, step, wanted) in [
        (1, "loudness", Some("1 done")),
        (1, "clap", Some("clap2-small-audioxl-v1 done")),
        (1, "edges", Some("1 done")),
        (1, "beats", Some("1 nothing")),
        (2, "loudness", Some("1 done")),
        (2, "levels", None),
        (2, "styles", None),
        (2, "beats", Some("1 unfit")),
        (2, "acoustid", Some("1 nothing")),
        (3, "styles", Some("earlier done")),
        (4, "loudness", Some("1 unfit")),
        (4, "edges", Some("1 unfit")),
        (4, "clap", None),
        (5, "clap", Some("clap2-small-audioxl-v1 unfit")),
        (6, "acoustid", Some("1 waiting")),
        (7, "acoustid", Some("1 failed")),
        (8, "clap", None),
        (9, "loudness", None),
    ] {
        let found = state(&pool, n, step).await?;
        assert_eq!(found.as_deref(), wanted, "{n} {step}");
    }
    // Another run adds nothing, and what is noted since stays.
    sqlx::query("UPDATE passes SET filled_to=$1 WHERE pass_type='fill'")
        .bind(Uuid::nil())
        .execute(&pool)
        .await?;
    fill(&pool).await?;
    assert_eq!(count().await?, all);

    let styles = serde_json::to_value(counts::progress(&pool).await?.0)?[3].clone();
    assert_eq!(styles["name"], "styles");
    let numbers = ["done", "old", "unfit", "missing", "unknown"].map(|name| styles[name].clone());
    assert_eq!(numbers, [1, 1, 1, 6, 0].map(serde_json::Value::from));
    let songs = counts::songs(&pool, &STYLES, counts::Which::Missing, None, (0, 50)).await?;
    assert_eq!(songs.len(), 6);
    let songs = counts::songs(&pool, &STYLES, counts::Which::Old, None, (0, 50)).await?;
    assert_eq!(songs.len(), 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_new_version_is_wanted_first_and_in_use_when_it_is_through() -> Result<()> {
    const FIRST: Step = Step {
        name: "colour",
        title: "Colour",
        version: Version::Number(1),
        compared: true,
        ..LOUDNESS
    };
    const SECOND: Step = Step {
        version: Version::Name("two"),
        ..FIRST
    };
    let pg = crate::test_postgres::Postgres::start().await;
    let (_, pool) = pg.database("steps_test").await;
    library(&pool, 100).await?;
    let mut files = Vec::new();
    for n in 1..=100 {
        files.push(file(&pool, n).await?);
    }
    let mut conn = pool.acquire().await?;
    assert_eq!(due(&pool, &files, &[&FIRST]).await?.len(), 100);
    for file in &files {
        note(&mut conn, *file, &[(&FIRST, State::Done)]).await?;
    }
    assert!(due(&pool, &files, &[&FIRST]).await?.is_empty());
    assert_eq!(take_over(&pool, &FIRST, 100, 100).await?, "1");

    // The version goes up. Every song needs it, in the order that was asked
    // for, and the results of the first one stay in use.
    files.reverse();
    let songs = due(&pool, &files, &[&SECOND]).await?;
    assert_eq!(
        songs.iter().map(|song| song.file).collect::<Vec<_>>(),
        files
    );
    assert_eq!(in_use(&pool, &SECOND).await?, "1");
    for file in &files[..97] {
        note(&mut conn, *file, &[(&SECOND, State::Done)]).await?;
    }
    assert_eq!(due(&pool, &files, &[&SECOND]).await?.len(), 3);
    assert_eq!(take_over(&pool, &SECOND, 100, 97).await?, "1");
    assert_eq!(take_over(&pool, &SECOND, 100, 98).await?, "two");
    assert_eq!(in_use(&pool, &SECOND).await?, "two");

    // A file with other content needs it again.
    sqlx::query("UPDATE library_files SET content_stamp='new' WHERE id=$1")
        .bind(files[0])
        .execute(&pool)
        .await?;
    assert_eq!(due(&pool, &files, &[&SECOND]).await?.len(), 4);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_failure_waits_and_what_is_done_stays() -> Result<()> {
    let pg = crate::test_postgres::Postgres::start().await;
    let (_, pool) = pg.database("steps_test").await;
    library(&pool, 1).await?;
    let song = file(&pool, 1).await?;
    let mut conn = pool.acquire().await?;
    let ends: [&'static Step; 2] = [&EDGES, &BEATS];
    // The ends of a song start from its loudness.
    assert!(due(&pool, &[song], &ends).await?.is_empty());
    note(&mut conn, song, &[(&LOUDNESS, State::Done)]).await?;
    assert_eq!(due(&pool, &[song], &ends).await?.len(), 1);

    note(&mut conn, song, &[(&EDGES, State::Done)]).await?;
    let error = anyhow::anyhow!("an invented fault");
    failed(&pool, song, "s1", &ends, &error).await?;
    assert_eq!(state(&pool, 1, "edges").await?.as_deref(), Some("1 done"));
    assert_eq!(state(&pool, 1, "beats").await?.as_deref(), Some("1 failed"));
    // It is missing for a person who asks, and not due by itself yet.
    assert_eq!(missing(&pool, song, &ends).await?.len(), 1);
    assert!(due(&pool, &[song], &ends).await?.is_empty());
    failed(&pool, song, "s1", &ends, &error).await?;
    let (tries, hours): (i32, i64) = sqlx::query_as(
        "SELECT tries,round(extract(epoch FROM retry_at-now())/3600)::bigint
         FROM file_steps WHERE step='beats'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!((tries, hours), (2, 2));
    sqlx::query("UPDATE file_steps SET retry_at=now() WHERE step='beats'")
        .execute(&pool)
        .await?;
    assert_eq!(due(&pool, &[song], &ends).await?.len(), 1);

    // A damaged song is not tried again, and a missing model is not its fault.
    unfit(&mut conn, song, "s1", &ends).await?;
    assert_eq!(state(&pool, 1, "edges").await?.as_deref(), Some("1 done"));
    assert!(is_unfit(&pool, song, &BEATS).await?);
    assert!(due(&pool, &[song], &ends).await?.is_empty());
    let setup = anyhow::anyhow!("model_setup_failed");
    failed(&pool, song, "s1", &[&CLAP], &setup).await?;
    assert_eq!(state(&pool, 1, "clap").await?, None);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn each_hour_counts_songs_and_their_finished_steps() -> Result<()> {
    let pg = crate::test_postgres::Postgres::start().await;
    let (_, pool) = pg.database("music_hours").await;
    library(&pool, 4).await?;
    sqlx::query(
        "INSERT INTO file_steps(file_id,step,stamp,version,state,done_at)
         SELECT md5('f'||n)::uuid,step,'s'||n,'1',state,now()-make_interval(mins=>age)
         FROM (VALUES (1,'styles','done',20),(1,'clap','done',10),
                      (2,'beats','nothing',1350),(3,'beats','failed',15),(3,'levels','failed',15),
                      (4,'styles','done',1450)) AS s(n,step,state,age)",
    )
    .execute(&pool)
    .await?;
    let (hours, day) = counts::hours(&pool).await?;
    assert_eq!(day, 2);
    assert_eq!(counts::progress(&pool).await?.1, 1);
    assert_eq!(hours.len(), 24);
    assert_eq!(hours[23].songs, 1);
    assert_eq!(hours[1].songs, 1);
    assert_eq!(hours[23].steps["styles"], 1);
    assert_eq!(hours[23].steps["clap"], 1);
    assert_eq!(hours.iter().map(|h| h.songs).sum::<i64>(), 2);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn empty_beats_and_edges_survive_each_other_in_both_orders() -> Result<()> {
    use crate::sonic::{beats, edges};
    let pg = crate::test_postgres::Postgres::start().await;
    let (_, pool) = pg.database("mix_test").await;
    library(&pool, 2).await?;
    let empty = beats::Beats {
        tempo_bpm: None,
        start: None,
        end: None,
    };
    let edges = edges::Follower::default().edges(48000);
    let mut conn = pool.acquire().await?;
    for n in 1..=2 {
        let id = file(&pool, n).await?;
        if n == 1 {
            beats::save(&empty, &mut conn, id).await?;
            assert!(edges::known(&pool, &[id]).await?.is_empty());
        } else {
            edges.save(&mut conn, id).await?;
            let measured: bool =
                sqlx::query_scalar("SELECT has_beats FROM file_mix WHERE file_id=$1")
                    .bind(id)
                    .fetch_one(&mut *conn)
                    .await?;
            assert!(!measured);
        }
        // Neither the length nor the presence of a beat row completes a step.
        assert_eq!(missing(&pool, id, &[&EDGES, &BEATS]).await?.len(), 2);
        if n == 1 {
            edges.save(&mut conn, id).await?;
        } else {
            beats::save(&empty, &mut conn, id).await?;
        }
        let both: bool = sqlx::query_scalar(
            "SELECT has_beats AND tempo_bpm IS NULL AND length_ms=0 AND opening IS NOT NULL
             FROM file_mix WHERE file_id=$1",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
        assert!(both);
        assert!(edges::known(&pool, &[id]).await?.contains_key(&id));
        assert!(beats::known(&pool, &[id]).await?.is_empty());
        note(
            &mut conn,
            id,
            &[(&EDGES, State::Done), (&BEATS, State::Nothing)],
        )
        .await?;
        assert!(missing(&pool, id, &[&EDGES, &BEATS]).await?.is_empty());
        let recorded: bool = sqlx::query_scalar(
            "SELECT version=$2 AND done_at IS NOT NULL AND state='nothing' FROM file_steps
             WHERE file_id=$1 AND step='beats'",
        )
        .bind(id)
        .bind(BEATS.version())
        .fetch_one(&mut *conn)
        .await?;
        assert!(recorded);
    }
    Ok(())
}
