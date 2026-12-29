//! Two files of one song that a scan makes two of, and their join.

use std::{fs, path::Path, time::Duration};

use axum::{Router, http::StatusCode, routing};
use reqwest::Method;
use serde_json::json;
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

use crate::{
    play_audio::native,
    play_tracks::ffmpeg,
    support::{Api, Postgres, Service},
};

const RECORDING: &str = "55555555-5555-5555-5555-555555555555";

/// A metadata service that has nothing to say.
async fn catalogue() -> String {
    let app = Router::new().fallback(routing::any(|| async { StatusCode::NOT_FOUND }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

async fn song(folder: &Path, file: &str, title: &str, track: &str) {
    fs::create_dir_all(folder).unwrap();
    let title = format!("title={title}");
    let track = format!("track={track}");
    let args = [
        "-f",
        "lavfi",
        "-i",
        "sine",
        "-t",
        "1",
        "-metadata",
        "artist=Night Band",
        "-metadata",
        "album=First",
        "-metadata",
        &title,
        "-metadata",
        &track,
    ];
    ffmpeg(&args, &folder.join(file)).await;
}

/// Title, id and number of files of every song.
async fn songs(db: &PgPool) -> Vec<(String, Uuid, i64)> {
    sqlx::query_as(
        "SELECT t.title,t.id,count(f.file_id) FROM entities t
         LEFT JOIN entity_files f ON f.entity_id=t.id
         WHERE t.kind='track' GROUP BY t.id ORDER BY t.title,t.id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Play counts of an account, by song.
async fn plays(db: &PgPool, account: Uuid) -> Vec<(Uuid, i32)> {
    sqlx::query_as(
        "SELECT entity_id,play_count FROM account_items WHERE position_unit IS NOT NULL AND account_id=$1 ORDER BY entity_id",
    )
    .bind(account)
    .fetch_all(db)
    .await
    .unwrap()
}

/// The songs of the lists of a kind, in order.
async fn listed(db: &PgPool, kind: &str) -> Vec<Uuid> {
    sqlx::query_scalar(
        "SELECT i.entity_id FROM list_items i JOIN lists l ON i.origin='saved' AND l.origin='saved' AND l.id=i.list_id
         WHERE l.type=$1 ORDER BY i.position",
    )
    .bind(kind)
    .fetch_all(db)
    .await
    .unwrap()
}

/// The kept codecs are those of the files. Returns those of the songs.
async fn codecs(db: &PgPool) -> Vec<(String, String)> {
    let (kept, counted): (String, String) = sqlx::query_as(
        "WITH songs AS (
             SELECT DISTINCT e.id,e.parent_id,e.available,s.codec FROM entities e
             JOIN entity_files x ON x.entity_id=e.id
             JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
             JOIN file_streams s ON s.file_id=f.id AND s.kind='audio' WHERE e.kind='track'
         ), found AS (
             SELECT id,codec FROM songs
             UNION SELECT parent_id,codec FROM songs WHERE available
             UNION SELECT a.parent_id,s.codec FROM songs s JOIN entities a ON a.id=s.parent_id
                 WHERE s.available AND a.available
             UNION SELECT c.artist_id,s.codec FROM songs s JOIN item_credits c ON c.credit_type='artist' AND c.entity_id=s.id
                 WHERE s.available
         )
         SELECT (SELECT coalesce(string_agg(entity_id||codec,' ' ORDER BY entity_id,codec),'')
                 FROM entity_facets WHERE facet='codec'),
                (SELECT coalesce(string_agg(id||codec,' ' ORDER BY id,codec),'') FROM found)",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(kept, counted);
    sqlx::query_as(
        "SELECT e.title,x.codec FROM entity_facets x JOIN entities e ON x.facet='codec' AND e.id=x.entity_id
         WHERE e.kind='track' ORDER BY 1,2",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(title, codec)| ((*title).to_owned(), (*codec).to_owned()))
        .collect()
}

async fn list(db: &PgPool, account: Uuid, kind: &str, items: &[Uuid]) {
    let list: Uuid = sqlx::query_scalar(
        "INSERT INTO lists(origin,id,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,account_id,type,name) VALUES('saved',uuidv7(),false,'off',false,now(),ARRAY[]::text[],false,$1,$2,'x') RETURNING id",
    )
    .bind(account)
    .bind(kind)
    .fetch_one(db)
    .await
    .unwrap();
    for (position, item) in items.iter().enumerate() {
        sqlx::query("INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position) VALUES('saved',uuidv7(),false,false,false,$1,$2,$3)")
            .bind(list)
            .bind(item)
            .bind(position as i32)
            .execute(db)
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn two_rows_of_one_song_become_one_and_can_be_taken_apart() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let music = data.path().join("music");
    let album = music.join("Night Band").join("First");
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.setting("HEYA_METADATA_URL", &catalogue().await);
    service.cli(&["migrate"]).await;
    song(&album, "01 Tide.mp3", "Tide", "1").await;
    song(&album, "01 Tide Song.flac", "Tide Song", "1").await;
    song(&album, "02 Other.mp3", "Other", "2").await;
    service
        .json(&["library", "add", "Music", "music", music.to_str().unwrap()])
        .await;
    service.cli(&["library", "scan", "Music"]).await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "Music"]).await;
    let stranger = service.create_account("stranger", false).await;

    let before = songs(&db).await;
    let names: Vec<&str> = before.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["Other", "Tide", "Tide Song"]);
    let (gone, kept) = (before[1].1, before[2].1);
    assert_eq!(
        codecs(&db).await,
        pairs(&[("Other", "mp3"), ("Tide", "mp3"), ("Tide Song", "flac")])
    );
    // As matching would: both are one recording.
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,kind,match_state,provider_entity_key,refreshed_at)
         SELECT id,'track','ready',$1,now() FROM entities WHERE id=ANY($2)
         ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
             provider_entity_key=excluded.provider_entity_key,refreshed_at=now()",
    )
    .bind(Uuid::parse_str(RECORDING).unwrap())
    .bind([gone, kept])
    .execute(&db)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE username='owner'")
        .fetch_one(&db)
        .await
        .unwrap();
    for (item, count) in [(gone, 1), (kept, 3)] {
        sqlx::query(
            "INSERT INTO account_items(position,finished,continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,account_id,entity_id,position_unit,play_count)
             VALUES(0,false,false,now(),now(),false,false,$1,$2,'ms',$3)",
        )
        .bind(account)
        .bind(item)
        .bind(count)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO play_events(account_id,entity_id) VALUES($1,$2)")
            .bind(account)
            .bind(item)
            .execute(&db)
            .await
            .unwrap();
    }
    list(&db, account, "playlist", &[gone, kept]).await;
    list(&db, account, "queue", &[gone]).await;
    let had = plays(&db, account).await;
    // Two guests, whose marks are older than the files of these songs.
    for (guest, song) in [("Guest of both", kept), ("Guest of one", gone)] {
        sqlx::query(
            "WITH guest AS (
                 INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,available)
                 SELECT library_id,$1,'artist',$1,$1,$1,true FROM entities WHERE id=$2 RETURNING id
             ), artist AS (INSERT INTO entity_specs(kind,id) SELECT 'artist',id FROM guest RETURNING id)
             INSERT INTO item_credits(credit_type,entity_id,artist_id,role) SELECT 'artist',$2,id,'performer' FROM artist",
        )
        .bind(guest)
        .bind(song)
        .execute(&db)
        .await
        .unwrap();
    }

    // Only the song that goes is marked as explicit.
    sqlx::query("SELECT set_explicit($1,$1,'name')")
        .bind([gone])
        .execute(&db)
        .await
        .unwrap();

    let worker = service.start("worker").await;
    for _ in 0..300 {
        if songs(&db).await.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    worker.stop().await;
    let age: i16 = sqlx::query_scalar("SELECT min_age FROM entities WHERE id=$1")
        .bind(kept)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(age, 18);
    let joined = [(before[0].1, 1), (kept, 2)];
    let now =
        async || -> Vec<(Uuid, i64)> { songs(&db).await.into_iter().map(|s| (s.1, s.2)).collect() };
    assert_eq!(now().await, joined);
    assert_eq!(
        codecs(&db).await,
        pairs(&[
            ("Other", "mp3"),
            ("Tide Song", "flac"),
            ("Tide Song", "mp3")
        ])
    );
    let guests: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT title,available,lossless FROM entities WHERE title LIKE 'Guest%' ORDER BY title",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        guests,
        [
            ("Guest of both".into(), true, true),
            ("Guest of one".into(), false, false)
        ]
    );
    assert_eq!(plays(&db, account).await, [(kept, 4)]);
    assert_eq!(listed(&db, "playlist").await, [kept]);
    assert_eq!(listed(&db, "queue").await, [kept]);
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM play_events WHERE entity_id=$1")
        .bind(kept)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(events, 2);

    // A rescan splits nothing, and a new copy named like the song that went
    // lands on the one that stayed.
    service.cli(&["library", "scan", "Music"]).await;
    assert_eq!(now().await, joined);
    song(&album, "01 Tide again.mp3", "Tide", "1").await;
    service.cli(&["library", "scan", "Music"]).await;
    assert_eq!(now().await, [(before[0].1, 1), (kept, 3)]);

    // The old ID leads to the song that stayed, for who may see it.
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    let other = Api::login(&service, &server, &stranger).await;
    let kept_text = kept.to_string();
    let mut detail = json!(null);
    for _ in 0..50 {
        if api
            .send_status(Method::GET, &format!("/v1/items/{gone}"), None)
            .await
            == 200
        {
            detail = api.get(&format!("/v1/items/{gone}")).await;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(detail["item"]["id"].as_str(), Some(kept_text.as_str()));
    let short = api.get(&format!("/v1/items/{}", gone.simple())).await;
    assert_eq!(short["item"]["id"].as_str(), Some(kept_text.as_str()));
    let body = json!({"item":gone,"intent":"start","profile":native()});
    api.request(Method::POST, "/v1/play/audio", Some(&body), 201)
        .await;
    other
        .request(Method::GET, &format!("/v1/items/{gone}"), None, 404)
        .await;
    server.stop().await;

    // Without the file it was named by, the song lives on from the others.
    fs::remove_file(album.join("01 Tide Song.flac")).unwrap();
    service.cli(&["library", "scan", "Music"]).await;
    let alive: bool = sqlx::query_scalar("SELECT available FROM entities WHERE id=$1")
        .bind(kept)
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(alive);
    assert_eq!(songs(&db).await.len(), 2);
    assert_eq!(
        codecs(&db).await,
        pairs(&[("Other", "mp3"), ("Tide Song", "mp3")])
    );
    // Another codec under the same name.
    song(data.path(), "other.flac", "Other", "2").await;
    fs::rename(data.path().join("other.flac"), album.join("02 Other.mp3")).unwrap();
    service.cli(&["library", "scan", "Music"]).await;
    assert_eq!(
        codecs(&db).await,
        pairs(&[("Other", "flac"), ("Tide Song", "mp3")])
    );

    // The way back.
    let album_id: Uuid = sqlx::query_scalar("SELECT album_id FROM song_joins")
        .fetch_one(&db)
        .await
        .unwrap();
    let back = format!(
        "BEGIN; SET LOCAL heya.album='{album_id}'; {} COMMIT;",
        include_str!("song_join_back.sql")
    );
    sqlx::raw_sql(AssertSqlSafe(back))
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(songs(&db).await.len(), 3);
    assert_eq!(plays(&db, account).await, had);
    assert_eq!(listed(&db, "playlist").await, [gone, kept]);
    assert_eq!(listed(&db, "queue").await, [gone]);
    service.cli(&["library", "scan", "Music"]).await;
    let apart: Vec<Uuid> = songs(&db).await.into_iter().map(|s| s.1).collect();
    assert!(apart.contains(&gone) && apart.contains(&kept), "{apart:?}");
}

/// Keys to an entry whose rows go with a joined song: they are derived from
/// its files and matches and built again, or tell what was done with it. A new
/// table that refers to songs belongs here or in the moves of the join.
const GOES: &[&str] = &[
    // Current measurements, provider facts and derived totals follow the song.
    "account_album_plays.album_id",
    "album_editions.album_id",
    "artist_credit_reads.entity_id",
    "artist_releases.artist_id",
    "credit_entries.album_id",
    "credit_entries.entity_id",
    "entities.parent_id,library_id,parent_kind",
    "entity_copies.entity_id",
    "entity_facets.entity_id",
    "entity_metadata.entity_id",
    "entity_specs.id,kind",
    "entity_specs.id,primary_artist_id",
    "entity_specs.primary_artist_id",
    "face_examples.entity_id",
    "face_examples.series_id",
    "file_operations.entity_id",
    "item_credits.artist_id",
    "item_credits.entity_id",
    "metadata_undo.entity_id",
    "metadata_undo.root_id",
    "music_collection_albums.album_id",
    "music_contributors.artist_id",
    "music_contributors.entity_id",
    "music_cover_choices.entity_id",
    "music_covers.track_id",
    "music_labels.album_id",
    "music_name_people.scope_id",
    "music_places.entity_id",
    "music_works.entity_id",
    // The combined play count invalidates the import and progress undo records.
    "account_items.undo_root_id",
    "play_import_items.entity_id",
    "review_fix_items.entity_id",
    "season_counts.season_id",
    "steps.entity_id",
    "video_embeddings.entity_id",
    "work.entity_id",
];

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn every_key_to_a_song_is_moved_or_goes_with_it() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    Service::new(url).cli(&["migrate"]).await;
    let keys: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.conrelid::regclass::text,string_agg(a.attname::text,',' ORDER BY k.n)
         FROM pg_constraint c
         CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY k(attnum,n)
         JOIN pg_attribute a ON a.attrelid=c.conrelid AND a.attnum=k.attnum
         WHERE c.contype='f'
           AND c.confrelid IN ('entities'::regclass,'entity_specs'::regclass)
         GROUP BY c.oid,c.conrelid",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let source = include_str!("../../src/library/catalog/song_join.rs");
    let moves = &source[source.find("const MOVES").unwrap()..];
    let moves = &moves[..moves.find("];").unwrap()];
    let forgotten: Vec<String> = keys
        .iter()
        .filter(|(table, column)| {
            let moved = moves.contains(&format!("UPDATE {table} "))
                && column
                    .split(',')
                    .any(|one| moves.contains(&format!("{one}=$1")));
            !moved && !GOES.contains(&format!("{table}.{column}").as_str())
        })
        .map(|(table, column)| format!("{table}.{column}"))
        .collect();
    assert!(forgotten.is_empty(), "{forgotten:?}");
}
