//! Every part of a profile counts its changes, for its own account only.
use std::{collections::BTreeMap, time::Duration};

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{Api, Postgres, Service};

type Marks = BTreeMap<String, i64>;

async fn marks(db: &PgPool, account: Uuid) -> Marks {
    sqlx::query_as::<_, (String, i64)>(
        "SELECT section,revision FROM revisions WHERE scope='profile' AND account_id=$1",
    )
    .bind(account)
    .fetch_all(db)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

/// Run a statement and name the sections of `account` that it moved. The other
/// account hears nothing of it.
async fn moved(db: &PgPool, account: Uuid, other: Uuid, sql: &str) -> String {
    let (before, quiet) = (marks(db, account).await, marks(db, other).await);
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.replace("$A", &account.to_string())))
        .execute(db)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    assert_eq!(marks(db, other).await, quiet, "another account: {sql}");
    let after = marks(db, account).await;
    for (name, revision) in &before {
        assert!(after[name] >= *revision, "{name} went back: {sql}");
    }
    after
        .into_iter()
        .filter(|(name, revision)| before.get(name) != Some(revision))
        .map(|(name, _)| name)
        .collect::<Vec<_>>()
        .join(",")
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn mixed_profile_writes_count_only_the_visible_rows() {
    let pg = Postgres::start().await;
    let (_, db) = pg.database("backend").await;
    sqlx::raw_sql(
        "INSERT INTO accounts(id,username,password_hash)
           SELECT md5(n)::uuid,n,'x' FROM unnest(ARRAY['one','two']) n;
         INSERT INTO libraries(id,name,kind) VALUES(md5('music')::uuid,'music','music');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
           SELECT md5(k)::uuid,md5('music')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
             ('artist','artist',NULL),('album','album','artist'),('other','album','artist'),
             ('song','track','album')) AS s(k,kind,parent);",
    )
    .execute(&db)
    .await
    .unwrap();
    let (a, b): (Uuid, Uuid) = sqlx::query_as("SELECT md5('one')::uuid,md5('two')::uuid")
        .fetch_one(&db)
        .await
        .unwrap();
    let plays = async || {
        sqlx::query("SELECT album_plays_fold($1)")
            .bind(a)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query_as::<_, (bool, i64)>(
            "SELECT album_id=md5('album')::uuid,plays FROM account_album_plays WHERE account_id=$1",
        )
        .bind(a)
        .fetch_all(&db)
        .await
        .unwrap()
    };
    for (sql, section, expected) in [
        ("INSERT INTO account_items(account_id,entity_id,position_unit,play_count,hidden,shift_ms)
          VALUES('$A',md5('song')::uuid,'ms',2,'{}',25),
                (md5('two')::uuid,md5('song')::uuid,NULL,NULL,'{}',0)",
            "progress", vec![(true, 2)]),
        ("UPDATE account_items SET shift_ms=shift_ms+1 WHERE shift_ms IS NOT NULL AND entity_id=md5('song')::uuid",
            "", vec![(true, 2)]),
        ("UPDATE account_items SET play_count=play_count+1 WHERE position_unit IS NOT NULL AND account_id='$A'",
            "progress", vec![(true, 3)]),
        ("UPDATE entities SET parent_id=md5('other')::uuid WHERE id=md5('song')::uuid",
            "", vec![(false, 3)]),
        ("UPDATE account_items SET position_unit=NULL WHERE position_unit IS NOT NULL AND shift_ms IS NOT NULL AND account_id='$A'",
            "progress", vec![]),
        ("UPDATE account_items SET position_unit='ms',play_count=4 WHERE account_id='$A' AND shift_ms=26 AND position_unit IS NULL",
            "progress", vec![(false, 4)]),
        ("DELETE FROM account_items WHERE entity_id=md5('song')::uuid AND shift_ms IS NOT NULL",
            "progress", vec![]),
    ] {
        assert_eq!(moved(&db, a, b, sql).await, section, "{sql}");
        assert_eq!(plays().await, expected, "{sql}");
        let other: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM work WHERE queue='plays' AND account_id=$1",
        )
        .bind(b)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(other, 0, "{sql}");
    }
    for (sql, section) in [
        ("INSERT INTO lists(origin,id,account_id,type,name,shuffle,repeat_mode,queue_music_approximate,
            updated_at,tags,unlearned,round,round_rules,until)
          VALUES('saved',md5('list')::uuid,'$A','playlist','One',false,'off',false,now(),'{}',false,1,'rules',now())",
            "playlists"),
        ("UPDATE lists SET until=now()+interval '1 day' WHERE origin='saved' AND id=md5('list')::uuid AND round IS NOT NULL",
            ""),
        ("INSERT INTO list_items(origin,entity_id,list_id,position,id,queue_removed,queue_shuffle_added,
                queue_dj_added,round_list_id,round,round_position)
          VALUES ('saved',md5('song')::uuid,md5('list')::uuid,0,uuidv7(),false,false,false,NULL,NULL,NULL),
                 ('round',md5('song')::uuid,NULL,NULL,NULL,NULL,NULL,NULL,md5('list')::uuid,1,0)",
            "playlists"),
        ("UPDATE list_items SET round_position=1 WHERE origin='round' AND round_list_id=md5('list')::uuid AND round=1",
            ""),
        ("UPDATE list_items SET note='sample' WHERE origin IN ('round','saved') AND entity_id=md5('song')::uuid",
            "playlists"),
        ("DELETE FROM list_items WHERE origin IN ('round','saved') AND entity_id=md5('song')::uuid",
            "playlists"),
    ] {
        assert_eq!(moved(&db, a, b, sql).await, section, "{sql}");
    }
    // The target of a cascading delete is gone when the progress trigger runs.
    sqlx::query(
        "INSERT INTO account_items(account_id,entity_id,position_unit,play_count)
         VALUES($1,md5('song')::uuid,'ms',5)",
    )
    .bind(a)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(plays().await, [(false, 5)]);
    sqlx::query("DELETE FROM entities WHERE id=md5('song')::uuid")
        .execute(&db)
        .await
        .unwrap();
    assert!(plays().await.is_empty());
}

async fn event(response: &mut reqwest::Response, wait: u64) -> Option<Value> {
    let mut seen = String::new();
    tokio::time::timeout(Duration::from_secs(wait), async {
        loop {
            let chunk = response.chunk().await.unwrap().expect("the stream is open");
            seen.push_str(std::str::from_utf8(&chunk).unwrap());
            if let Some(data) = seen.lines().find_map(|line| line.strip_prefix("data: "))
                && seen.ends_with("\n\n")
            {
                return serde_json::from_str(data).unwrap();
            }
        }
    })
    .await
    .ok()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn every_part_of_a_profile_tells_of_its_changes() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let alice = service.create_account("alice", true).await;
    let bob = service.create_account("bob", false).await;
    let id = async |name: &str| -> Uuid {
        sqlx::query_scalar("SELECT id FROM accounts WHERE username=$1")
            .bind(name)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let (a, b) = (id("alice").await, id("bob").await);
    sqlx::raw_sql(
        "WITH l AS (INSERT INTO libraries(name,kind) VALUES('music','music') RETURNING id)
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
         SELECT v.id::uuid,l.id,v.kind,v.kind,v.kind,v.kind,v.kind,v.kind,v.parent::uuid FROM l,(VALUES
           ('00000000-0000-7000-8000-000000000001','track','00000000-0000-7000-8000-000000000002'),
           ('00000000-0000-7000-8000-000000000002','album','00000000-0000-7000-8000-000000000003'),
           ('00000000-0000-7000-8000-000000000003','artist',NULL)) v(id,kind,parent)",
    )
    .execute(&db)
    .await
    .unwrap();

    let list = |kind: &str| {
        format!(
            "INSERT INTO lists(origin,id,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,account_id,type,name) VALUES('saved',uuidv7(),false,'off',false,now(),'{{}}',false,'$A','{kind}','{kind}')"
        )
    };
    for (kind, sections) in [
        ("saved", "saved"),
        ("loved", "loved,loved_albums,loved_artists"),
        ("unlearned", "unlearned"),
        ("liked", "reactions"),
        ("disliked", "reactions"),
        ("playlist", "playlists"),
        ("list", "lists"),
        ("bookmarks", "audio_bookmarks,book_bookmarks"),
        ("queue", "queue"),
    ] {
        assert_eq!(moved(&db, a, b, &list(kind)).await, sections, "{kind}");
    }
    let item = |kind: &str, entity: u8| {
        format!(
            "INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position)
             SELECT 'saved',uuidv7(),false,false,false,id,'00000000-0000-7000-8000-00000000000{entity}',{entity}
             FROM lists WHERE origin='saved' AND account_id='$A' AND type='{kind}'"
        )
    };
    assert_eq!(moved(&db, a, b, &item("loved", 1)).await, "loved");
    assert_eq!(moved(&db, a, b, &item("loved", 2)).await, "loved_albums");
    assert_eq!(moved(&db, a, b, &item("loved", 3)).await, "loved_artists");
    assert_eq!(moved(&db, a, b, &item("queue", 1)).await, "queue");
    assert_eq!(moved(&db, a, b, &item("playlist", 1)).await, "playlists");
    for (sql, sections) in [
        (
            "INSERT INTO config(account_id,key,value) VALUES('$A','accent','blue')",
            "preferences",
        ),
        (
            "UPDATE config SET updated_at=now() WHERE account_id='$A'",
            "",
        ),
        ("UPDATE config SET value='blue' WHERE account_id='$A'", ""),
        (
            "UPDATE config SET value='red' WHERE account_id='$A'",
            "preferences",
        ),
        (
            "INSERT INTO config(account_id,key,value) VALUES(NULL,'server.secret','s')",
            "",
        ),
        (
            "INSERT INTO podcast_state(account_id,feed_key,feed_url,subscribed) VALUES('$A','f','u',true)",
            "subscriptions",
        ),
        (
            "INSERT INTO podcast_state(account_id,feed_key,feed_url,episode_key) VALUES('$A','f','u','e')",
            "podcasts",
        ),
        (
            "INSERT INTO radio_stations(account_id,station_key) VALUES('$A','s')",
            "radio",
        ),
        ("DELETE FROM radio_stations WHERE account_id='$A'", "radio"),
        ("DELETE FROM radio_stations WHERE account_id='$A'", ""),
        (
            "INSERT INTO account_items(account_id,entity_id,position,position_unit) VALUES('$A','00000000-0000-7000-8000-000000000001',1,'ms')",
            "progress",
        ),
        (
            "UPDATE account_items SET updated_at=now() WHERE position_unit IS NOT NULL AND account_id='$A'",
            "",
        ),
        (
            "UPDATE account_items SET position=2 WHERE position_unit IS NOT NULL AND account_id='$A'",
            "progress",
        ),
        (
            "INSERT INTO play_events(account_id,entity_id) VALUES('$A','00000000-0000-7000-8000-000000000001')",
            "history",
        ),
        (
            "UPDATE play_events SET playback_id=uuidv7() WHERE account_id='$A'",
            "",
        ),
        // A song chosen again only stamps the queue.
        (
            "UPDATE lists SET updated_at=clock_timestamp() WHERE origin='saved' AND account_id='$A' AND type='queue'",
            "queue",
        ),
        // A removed item takes its rows along, and every part that held it says so.
        // A loved item that is gone no longer tells its kind: all loved parts count.
        (
            "DELETE FROM entities WHERE id='00000000-0000-7000-8000-000000000001'",
            "history,loved,loved_albums,loved_artists,playlists,progress,queue",
        ),
        (
            "DELETE FROM lists WHERE origin='saved' AND account_id='$A' AND type='playlist'",
            "playlists",
        ),
    ] {
        assert_eq!(moved(&db, a, b, sql).await, sections, "{sql}");
    }
    // A title whose age changes counts for accounts with a limit only: here the
    // second account, which is no administrator.
    for (sql, sections) in [
        ("UPDATE accounts SET max_age=12 WHERE id='$A'", ""),
        (
            "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind)
             SELECT '00000000-0000-7000-8000-000000000009',id,'m','m','m','m','m','movie' FROM libraries LIMIT 1",
            "",
        ),
        (
            "UPDATE entities SET min_age=5 WHERE id='00000000-0000-7000-8000-000000000009'",
            "",
        ),
        (
            "SELECT set_title_ages(ARRAY['00000000-0000-7000-8000-000000000009'::uuid])",
            "audio_bookmarks,book_bookmarks,history,lists,loved,loved_albums,loved_artists,playlists,progress,queue,reactions,saved",
        ),
        // Read again with the same answer: nothing changed.
        (
            "SELECT set_title_ages(ARRAY['00000000-0000-7000-8000-000000000009'::uuid])",
            "",
        ),
    ] {
        assert_eq!(moved(&db, b, a, sql).await, sections, "{sql}");
    }
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM profile_pending")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(pending, 0);

    // An import of many plays beside the reports of a running playback.
    sqlx::raw_sql(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
         SELECT uuidv7(),l.id,'t'||n,'t','t','t','t','track','00000000-0000-7000-8000-000000000002'
         FROM libraries l,generate_series(1,100000) n",
    )
    .execute(&db)
    .await
    .unwrap();
    let playing: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE entity_key='t1'")
        .fetch_one(&db)
        .await
        .unwrap();
    let before = marks(&db, a).await;
    let import = sqlx::query(
        "INSERT INTO play_events(account_id,entity_id)
         SELECT $1,id FROM entities WHERE entity_key LIKE 't%'",
    )
    .bind(a);
    let started = std::time::Instant::now();
    let import = {
        let db = db.clone();
        async move {
            let mut tx = db.begin().await.unwrap();
            import.execute(&mut *tx).await.unwrap();
            // Held open: the reports below must not wait for the commit.
            tokio::time::sleep(Duration::from_secs(3)).await;
            tx.commit().await.unwrap();
        }
    };
    let reports = async {
        let mut longest = Duration::ZERO;
        let mut reports = 0;
        while started.elapsed() < Duration::from_secs(6) {
            let one = std::time::Instant::now();
            sqlx::query(
                "INSERT INTO account_items(account_id,entity_id,position,position_unit) VALUES($1,$2,$3,'ms')
                 ON CONFLICT(account_id,entity_id) DO UPDATE SET position=excluded.position",
            )
            .bind(a)
            .bind(playing)
            .bind(reports)
            .execute(&db)
            .await
            .unwrap();
            longest = longest.max(one.elapsed());
            reports += 1;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        (longest, reports)
    };
    let ((), (longest, sent)) = tokio::join!(import, reports);
    println!(
        "100000 plays in {:?}; {sent} reports beside it, longest {longest:?}",
        started.elapsed()
    );
    assert!(longest < Duration::from_secs(1), "{longest:?}");
    assert_eq!(marks(&db, a).await["history"], before["history"] + 1);

    // The stream names counters to their own account, and nothing else of them.
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &alice).await;
    let other = Api::login(&service, &server, &bob).await;
    let mut events = api.open("/v1/events").await;
    let mut others = other.open("/v1/events").await;
    let first = event(&mut events, 5).await.unwrap();
    assert_eq!(first["sections"], serde_json::json!(marks(&db, a).await));
    assert_eq!(
        event(&mut others, 5).await.unwrap()["sections"],
        serde_json::json!(marks(&db, b).await)
    );
    let feed = api.get("/v1/profile/changes").await;
    let since = format!(
        "/v1/profile/changes?since={}",
        feed["cursor"].as_str().unwrap()
    );
    assert_eq!(api.get(&since).await["sections"], serde_json::json!({}));
    moved(
        &db,
        a,
        b,
        "INSERT INTO radio_stations(account_id,station_key) VALUES('$A','new')",
    )
    .await;
    let next = event(&mut events, 15).await.unwrap();
    assert_eq!(next["sections"]["radio"], marks(&db, a).await["radio"]);
    assert_ne!(next["profile"], first["profile"]);
    assert!(
        event(&mut others, 5).await.is_none(),
        "another account hears nothing"
    );
    let changed = api.get(&since).await;
    assert_ne!(changed["cursor"], feed["cursor"]);
    assert!(!changed["sections"].as_object().unwrap().is_empty());

    // What the sections read besides the profile: a right taken away and a
    // removed library both bring them again for a cursor from before.
    for outside in [
        "DELETE FROM library_access WHERE account_id='$A'",
        "UPDATE libraries SET removed_at=now()",
    ] {
        sqlx::query(
            "INSERT INTO library_access(account_id,library_id) SELECT $1,id FROM libraries
             ON CONFLICT DO NOTHING",
        )
        .bind(a)
        .execute(&db)
        .await
        .unwrap();
        let feed = api.get("/v1/profile/changes").await;
        let since = format!(
            "/v1/profile/changes?since={}",
            feed["cursor"].as_str().unwrap()
        );
        assert_eq!(api.get(&since).await["sections"], serde_json::json!({}));
        moved(&db, a, b, outside).await;
        let changed = api.get(&since).await;
        assert!(
            !changed["sections"].as_object().unwrap().is_empty(),
            "{outside}"
        );
    }
}
