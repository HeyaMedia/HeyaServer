use std::collections::{BTreeMap, BTreeSet};

use reqwest::{Method, Url};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, RunningService, Service};

#[path = "../../crates/analysis/src/sonic/projection.rs"]
mod projection;

struct Track {
    item: Uuid,
    file: Uuid,
    artist: Uuid,
    album: Uuid,
}

fn embedding(phase: f64, frequency: f64) -> Vec<f32> {
    (1..=1280)
        .map(|n| (f64::from(n) * frequency + phase).sin() as f32)
        .collect()
}

async fn publish(db: &PgPool, file: Uuid, phase: f64, frequency: f64) {
    let embedding = embedding(phase, frequency);
    let bands = projection::bands(&embedding);
    sqlx::query("INSERT INTO sonic_analysis(file_id,embedding,projection_bands) VALUES($1,$2,$3)")
        .bind(file)
        .bind(embedding)
        .bind(bands)
        .execute(db)
        .await
        .unwrap();
}

async fn library(db: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(
        "WITH inserted AS (INSERT INTO libraries(name,kind) VALUES($1,'music') RETURNING id),
        path AS (INSERT INTO library_paths(library_id,path) SELECT id,$2 FROM inserted)
        SELECT id FROM inserted",
    )
    .bind(name)
    .bind(format!("/synthetic/{name}"))
    .fetch_one(db)
    .await
    .unwrap()
}

async fn item(db: &PgPool, name: &str, kind: &str, library: Uuid, parent: Option<Uuid>) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
        VALUES ($1,$2,$2,$2,$2,$2,$3,$4) RETURNING id",
    )
    .bind(library)
    .bind(name)
    .bind(kind)
    .bind(parent)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn catalog(db: &PgPool) -> (Uuid, BTreeMap<&'static str, Track>) {
    let visible = library(db, "music").await;
    let hidden = library(db, "hidden").await;
    let mut tracks = BTreeMap::new();
    for (name, library, songs) in [
        (
            "A",
            visible,
            &[
                ("seed", Some((0.0, 0.07)), "seed"),
                ("sibling", Some((0.06, 0.07)), "sibling"),
            ][..],
        ),
        ("B", visible, &[("nearest", Some((0.01, 0.07)), "nearest")]),
        ("C", visible, &[("next", Some((0.2, 0.07)), "next")]),
        ("D", visible, &[("veto", Some((0.14, 0.07)), "veto")]),
        (
            "E",
            visible,
            &[("old", Some((0.1, 0.41)), "old"), ("quiet", None, "quiet")],
        ),
        // The same recording is indexed separately in another library.
        ("Secret", hidden, &[("secret", Some((0.0, 0.07)), "seed")]),
    ] {
        let artist = item(db, name, "artist", library, None).await;
        let album = item(db, &format!("{name}-album"), "album", library, Some(artist)).await;
        sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1)")
            .bind(artist)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',$1,$2)")
            .bind(album)
            .bind(artist)
            .execute(db)
            .await
            .unwrap();
        for (name, vector, stamp) in songs {
            let item = item(db, name, "track", library, Some(album)).await;
            sqlx::query("INSERT INTO entity_specs(kind,disc_number,id) VALUES('track',1,$1)")
                .bind(item)
                .execute(db)
                .await
                .unwrap();
            let file = sqlx::query_scalar("WITH inserted AS (
                INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at,inspection_pending,library_id)
                SELECT gen_random_uuid(),id,$2,'primary',1,now(),$3,120000,now(),false,library_id FROM library_paths WHERE library_id=$1 RETURNING id
            ), stream AS (INSERT INTO file_streams(file_id,kind,codec) SELECT id,'audio','flac' FROM inserted)
            SELECT id FROM inserted")
                .bind(library).bind(format!("{name}.flac")).bind(stamp).fetch_one(db).await.unwrap();
            sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,$2,1,library_id FROM entities WHERE id=$1")
                .bind(item)
                .bind(file)
                .execute(db)
                .await
                .unwrap();
            if let Some((phase, frequency)) = vector {
                publish(db, file, *phase, *frequency).await;
            }
            tracks.insert(
                *name,
                Track {
                    item,
                    file,
                    artist,
                    album,
                },
            );
        }
    }
    (visible, tracks)
}

async fn queue_response(
    api: &Api<'_>,
    mix: &str,
    seed: Option<Uuid>,
    limit: Option<u32>,
    status: u16,
) -> Value {
    let mut url = Url::parse("http://localhost/v1/music/queue").unwrap();
    url.query_pairs_mut().append_pair("mix", mix);
    if let Some(seed) = seed {
        url.query_pairs_mut()
            .append_pair("seed_id", &seed.to_string());
    }
    if let Some(limit) = limit {
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
    }
    api.request(
        Method::GET,
        &format!("/v1/music/queue?{}", url.query().unwrap()),
        None,
        status,
    )
    .await
}

async fn queue(api: &Api<'_>, mix: &str, seed: Option<Uuid>) -> Vec<Uuid> {
    serde_json::from_value(queue_response(api, mix, seed, None, 200).await).unwrap()
}

async fn similar(api: &Api<'_>, seed: Uuid) -> Vec<Uuid> {
    let reply = api.get(&format!("/v1/items/{seed}/similar")).await;
    reply
        .as_array()
        .unwrap()
        .iter()
        .map(|row| serde_json::from_value(row["id"].clone()).unwrap())
        .collect()
}

async fn mixes(api: &Api<'_>) -> BTreeMap<String, bool> {
    api.get("/v1/music/mixes")
        .await
        .as_array()
        .unwrap()
        .iter()
        // The made-for-you mixes change with the date and have their own ids.
        .filter(|row| row["mix"] != "made")
        .map(|row| {
            (
                row["id"].as_str().unwrap().into(),
                row["available"].as_bool().unwrap(),
            )
        })
        .collect()
}

/// The IDs of the songs on a mix page.
fn page_songs(page: &Value) -> Vec<Uuid> {
    serde_json::from_value(page["shelves"]["results"].clone()).unwrap()
}

/// A mix's page shows what its queue plays, the same until it is renewed.
async fn mix_pages(
    db: &PgPool,
    viewer: &Api<'_>,
    cold: &Api<'_>,
    tracks: &BTreeMap<&'static str, Track>,
) {
    let page = viewer.get("/v1/music/mixes/daily").await;
    assert_eq!(
        (&page["id"], &page["mix"]),
        (&json!("daily"), &json!("daily"))
    );
    assert_eq!(page["revision"], 1, "{page}");
    assert_eq!(page_songs(&page), queue(viewer, "daily", None).await);
    assert_eq!(page["total"], json!(page_songs(&page).len()));
    assert_eq!(
        viewer.get("/v1/music/mixes/daily").await["made_at"],
        page["made_at"]
    );
    // The whole list plays, whatever limit is asked for.
    assert_eq!(
        queue_response(viewer, "daily", None, Some(1), 200).await,
        json!(page_songs(&page))
    );
    for path in ["/v1/music/mixes/daily", "/v1/music/mixes/nothing"] {
        cold.request(Method::GET, path, None, 404).await;
    }

    // Each song says why it is there: loved, or like one of those.
    let why = |name: &str| page["reasons"][tracks[name].item.to_string()].clone();
    assert_eq!(why("quiet"), json!({"code":"song_loved","values":{}}));
    let near = why("nearest");
    assert_eq!(near["code"], "song_like", "{page}");
    assert!(near["values"]["song"].is_string() && near["values"]["artist"].is_string());

    // A made mix, with a song of a library that the account may not see.
    let songs = ["seed", "secret", "nearest"].map(|name| tracks[name].item);
    sqlx::query(
        "INSERT INTO lists(origin,revision,turn,place,account_id,mix_key,kind,title,mix_description,made_at,expires_at,
                                     renew_at,about,personal,libraries)
         SELECT 'mix',1,0,0,g.account_id,'genre-test','genre','Test','Made for the test',now(),
                now()+interval '1 day',now()+interval '1 day','{Trance}',true,array_agg(g.library_id ORDER BY g.library_id)
         FROM library_access g JOIN accounts a ON a.id=g.account_id
         WHERE a.username='viewer' GROUP BY g.account_id",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO list_items(origin,account_id,mix_key,mix_position,entity_id)
         SELECT 'mix',a.id,'genre-test',u.position,u.id FROM accounts a,
                unnest($1::uuid[]) WITH ORDINALITY u(id,position)
         WHERE a.username='viewer'",
    )
    .bind(songs.to_vec())
    .execute(db)
    .await
    .unwrap();
    let made = viewer.get("/v1/music/mixes/genre-test").await;
    assert_eq!(page_songs(&made), [songs[0], songs[2]], "{made}");
    assert_eq!(made["mix"], "made");
    assert_eq!(made["reasons"], json!({}));
    assert_eq!(
        (&made["title_say"], &made["description_say"]),
        (
            &json!({"code": "genre_mix", "values": {"genre": "Trance"}}),
            &json!({"code": "genre_you_play", "values": {"genre": "Trance"}})
        )
    );
    // The page is what resolving its songs gives, with albums and artists.
    let resolved = viewer
        .request(
            Method::POST,
            "/v1/browse/resolve",
            Some(&json!({"ids":[songs[0], songs[2]]})),
            200,
        )
        .await;
    assert_eq!(made["items"], resolved["items"]);
    assert_eq!(made["shelves"], resolved["shelves"]);
    let kinds: Vec<_> = made["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["kind"])
        .collect();
    for kind in ["track", "album", "artist"] {
        assert!(kinds.contains(&&json!(kind)), "{kinds:?}");
    }
    assert_eq!(made["total"], 2);
    let secret = tracks["secret"].item.to_string();
    assert!(!made.to_string().contains(&secret));
    assert_eq!(
        viewer
            .get("/v1/music/queue?mix=made&mix_id=genre-test")
            .await,
        json!([songs[0], songs[2]])
    );
    cold.request(Method::GET, "/v1/music/mixes/genre-test", None, 404)
        .await;

    // New mixes drop the old made ones and draw the ranked ones anew.
    viewer
        .request(Method::POST, "/v1/music/mixes/refresh", None, 200)
        .await;
    // The set is drawn after the answer.
    for _ in 0..100 {
        let listed = viewer.get("/v1/music/mixes").await;
        if listed[0]["drawing"] == false {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    viewer
        .request(Method::GET, "/v1/music/mixes/genre-test", None, 404)
        .await;
    let renewed = viewer.get("/v1/music/mixes/daily").await;
    assert_eq!(renewed["revision"], 2, "{renewed}");
}

/// The artist that each mix names for its cover.
async fn mix_artists(
    db: &PgPool,
    service: &Service,
    server: &RunningService,
    tracks: &BTreeMap<&'static str, Track>,
) {
    // A has a portrait, E a backdrop alone, B no picture. Secret has one, in a
    // library that this account may not see.
    let [a, b, e, secret] = ["seed", "nearest", "old", "secret"].map(|name| &tracks[name]);
    for (artist, key) in [
        (a.artist, "artwork_portrait"),
        (e.artist, "artwork_backdrop"),
        (secret.artist, "artwork_portrait"),
    ] {
        sqlx::query("INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value) VALUES('detail',0,$1,$2,'/a.jpg')")
            .bind(artist)
            .bind(key)
            .execute(db)
            .await
            .unwrap();
    }
    // B is played most, but its portrait is a thumbnail.
    sqlx::query(
        "INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value)
         VALUES('detail',0,$1,'artwork_portrait','https://i.discogs.com/a/rs:fit/h:150/w:150/a.jpeg')",
    )
    .bind(b.artist)
    .execute(db)
    .await
    .unwrap();
    let credentials = service.account("pictures", "music").await;
    for (track, plays) in [(a, 3), (b, 9), (e, 2), (secret, 9)] {
        sqlx::query(
            "INSERT INTO account_items(account_id,entity_id,position,position_unit,play_count,
                                         last_played_at)
             SELECT id,$1,0,'ms',$2,now()-interval '40 days' FROM accounts
             WHERE username='pictures'",
        )
        .bind(track.item)
        .bind(plays)
        .execute(db)
        .await
        .unwrap();
    }
    let api = Api::login(service, server, &credentials).await;
    let answer = api.get("/v1/music/mixes").await;
    let artist = |mix: &str| {
        let rows = answer.as_array().unwrap().iter();
        rows.filter(|row| row["id"] == mix)
            .map(|row| row["artist"].clone())
            .next()
            .unwrap()
    };
    let (daily, rediscover) = (artist("daily"), artist("rediscover"));
    let pictured = |found: &Value| {
        let id: Uuid = found["item_id"].as_str().unwrap().parse().unwrap();
        assert!(id == a.artist || id == e.artist, "{answer}");
        let role = if id == a.artist {
            "portrait"
        } else {
            "backdrop"
        };
        assert_eq!(found["role"], role, "{answer}");
        id
    };
    assert_ne!(pictured(&daily), pictured(&rediscover), "{answer}");
    assert!(artist("favorites").is_null(), "{answer}");
}

async fn patch(api: &Api<'_>, section: &str, set: Value) {
    let path = format!("/v1/profile/{section}");
    let prior = api.get(&path).await;
    api.request(
        Method::PATCH,
        &path,
        Some(&json!({"revision":prior["revision"],"set":set})),
        200,
    )
    .await;
}

async fn progress(api: &Api<'_>, item: Uuid, position: u64, finished: bool) {
    api.request(
        Method::PUT,
        &format!("/v1/items/{item}/progress"),
        Some(&json!({"position":position,"unit":"ms","finished":finished})),
        204,
    )
    .await;
}

async fn distractors(db: &PgPool, visible: Uuid, count: i64) {
    let artist = item(db, "scale-artist", "artist", visible, None).await;
    let album = item(db, "scale-album", "album", visible, Some(artist)).await;
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1)")
        .bind(artist)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',$1,$2)")
        .bind(album)
        .bind(artist)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,parent_id)
        SELECT md5('scale-'||n)::uuid,$1,'scale-'||n,'Scale '||n,'scale '||n,'Scale '||n,'scale '||n,'track',$2
        FROM generate_series(1,$3::bigint) n")
        .bind(visible).bind(album).bind(count).execute(db).await.unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,disc_number,id) SELECT 'track',1,id FROM entities WHERE parent_id=$1")
        .bind(album)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at,inspection_pending,library_id)
        SELECT e.id,r.id,e.entity_key||'.flac','primary',1,now(),e.entity_key,120000,now(),false,e.library_id
        FROM entities e JOIN library_paths r ON r.library_id=e.library_id WHERE e.parent_id=$1")
        .bind(album).execute(db).await.unwrap();
    sqlx::query("INSERT INTO file_streams(file_id,kind,codec) SELECT id,'audio','flac' FROM entities WHERE parent_id=$1")
        .bind(album).execute(db).await.unwrap();
    sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,id,1,library_id FROM entities WHERE parent_id=$1")
        .bind(album).execute(db).await.unwrap();

    // Give each playable distractor one projected match and a compressible,
    // distant vector. The real close matches should outrank these collisions.
    let probes = projection::probes(&projection::bands(&embedding(0.0, 0.07)));
    let count_inserted = sqlx::query(
        "INSERT INTO sonic_analysis(file_id,embedding,projection_bands)
        SELECT id,array_fill(1::real,ARRAY[1280]),
               ARRAY[($2::integer[])[1 + (substr(entity_key,7)::bigint % cardinality($2))::int]]
        FROM entities WHERE parent_id=$1",
    )
    .bind(album)
    .bind(probes)
    .execute(db)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(count_inserted, count as u64);
    sqlx::raw_sql("ANALYZE sonic_analysis; ANALYZE entities; ANALYZE library_files; ANALYZE entity_files; ANALYZE file_streams")
        .execute(db).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn ranked_music_queues_and_grants() {
    run(Postgres::start().await, 640).await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL; populates 400,000 synthetic analyzed tracks"]
async fn ranked_music_scale() {
    run(Postgres::with_storage("3g").await, 400_000).await;
}

/// A genre that comes back at this time of the day gets a mix of its own.
async fn this_time(db: &PgPool, viewer: &Api<'_>, visible: Uuid, secret: Uuid) {
    let moment = async || {
        let listed = viewer.get("/v1/music/mixes?utc_offset=0").await;
        let first = listed[0].clone();
        (first["kind"] == "moment").then_some(first)
    };
    // Ten artists with songs of one genre.
    for n in 0..10 {
        let artist = item(db, &format!("time-artist-{n}"), "artist", visible, None).await;
        let album = item(
            db,
            &format!("time-album-{n}"),
            "album",
            visible,
            Some(artist),
        )
        .await;
        sqlx::query(
            "WITH artist AS (INSERT INTO entity_specs(kind,id) VALUES('artist',$1)),
                  album AS (INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',$2,$1)),
                  songs AS (
                      UPDATE entities SET parent_id=$2
                      WHERE entity_key ~ ('^scale-[1-9]' || $3::int || '$') RETURNING id
                  )
             INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             SELECT 'detail',id,'genre',0,'ambient' FROM songs",
        )
        .bind(artist)
        .bind(album)
        .bind(n)
        .execute(db)
        .await
        .unwrap();
    }
    let play = async |days: i32| {
        sqlx::query(
            "INSERT INTO play_events(account_id,entity_id,started_at,last_at,played_ms,kind,source,completed)
             SELECT p.id,e.id,now()-$1*interval '1 day',now()-$1*interval '1 day',
                 120000,'track','heya',true
             FROM (SELECT id FROM accounts WHERE username='viewer') p,
                  (SELECT d.entity_id AS id FROM entity_fields d
                   WHERE d.field_type='detail' AND d.key='genre' AND d.value='ambient' ORDER BY 1 LIMIT 3) e",
        )
        .bind(days)
        .execute(db)
        .await
        .unwrap();
    };
    for days in 1..=3 {
        play(days).await;
    }
    assert!(moment().await.is_none(), "three days are no habit");
    play(4).await;
    let mix = moment().await.expect("a mix for this time");
    assert_eq!(mix["id"], "moment");
    assert_eq!(mix["title_say"]["values"], json!({"genre":"Ambient"}));
    let page = viewer.get("/v1/music/mixes/moment").await;
    let songs = page_songs(&page);
    assert!(songs.len() >= 15 && !songs.contains(&secret), "{page}");
    let codes: Vec<&str> = songs
        .iter()
        .filter_map(|id| page["reasons"][id.to_string()]["code"].as_str())
        .collect();
    assert!(codes.contains(&"song_this_time") && codes.contains(&"song_genre"));
    // The same list while this time lasts, and none without a clock.
    moment().await.unwrap();
    let again = viewer.get("/v1/music/mixes/moment").await;
    assert_eq!(page_songs(&again), songs);
    assert_ne!(viewer.get("/v1/music/mixes").await[0]["id"], "moment");
    viewer
        .request(Method::GET, "/v1/music/mixes?utc_offset=2000", None, 400)
        .await;
}

async fn run(pg: Postgres, count: i64) {
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let (visible, tracks) = catalog(&db).await;
    let credentials = service.account("viewer", "music").await;
    let cold_credentials = service.account("cold", "music").await;
    let outsider_credentials = service.account("outsider", "hidden").await;
    let server = service.start("serve").await;
    let viewer = Api::login(&service, &server, &credentials).await;
    let cold = Api::login(&service, &server, &cold_credentials).await;
    let outsider = Api::login(&service, &server, &outsider_credentials).await;
    let guest = Api::public(&service, &server);
    let seed = &tracks["seed"];
    let nearest = &tracks["nearest"];
    let quiet = tracks["quiet"].item;
    let secret = tracks["secret"].item;
    guest
        .request(Method::GET, "/v1/music/mixes", None, 401)
        .await;
    for (api, mix, item, limit, code) in [
        (&guest, "radio", Some(seed.item), None, 401),
        (&viewer, "radio", None, None, 400),
        (&viewer, "daily", Some(seed.item), None, 400),
        (&viewer, "discovery", None, Some(101), 400),
        (&viewer, "bad", None, None, 400),
        (&viewer, "radio", Some(secret), None, 404),
        (&outsider, "radio", Some(seed.item), None, 404),
    ] {
        queue_response(api, mix, item, limit, code).await;
    }
    // Several seeds share one radio, which leaves the seeds themselves out.
    let shared = |ids: String| format!("/v1/music/queue?mix=radio&seed_ids={ids}");
    let both = [seed.item, nearest.item];
    let radio = viewer
        .request(
            Method::GET,
            &shared(format!("{},{}", both[0], both[1])),
            None,
            200,
        )
        .await;
    let radio: Vec<Uuid> = serde_json::from_value(radio).unwrap();
    assert!(!radio.is_empty() && radio.iter().all(|id| !both.contains(id)));
    for (ids, code) in [
        (format!("{},{secret}", seed.item), 404),
        ("not-an-id".into(), 400),
        (vec![seed.item.to_string(); 9].join(","), 400),
    ] {
        viewer.request(Method::GET, &shared(ids), None, code).await;
    }
    // The other song of its album stands in for a song without analysis.
    let old = tracks["old"].item;
    assert_eq!(queue(&viewer, "radio", Some(quiet)).await[0], old);
    assert_eq!(similar(&viewer, quiet).await[0], old);
    assert_eq!(
        mixes(&cold).await,
        BTreeMap::from([
            ("daily".into(), false),
            ("favorites".into(), false),
            ("rediscover".into(), false),
            ("discovery".into(), false)
        ])
    );
    for mix in mixes(&cold).await.keys() {
        assert!(queue(&cold, mix, None).await.is_empty());
    }
    for (lead, expected) in [
        (seed.item, nearest.item),
        (seed.album, nearest.album),
        (seed.artist, nearest.artist),
    ] {
        assert_eq!(similar(&viewer, lead).await[0], expected);
    }
    assert!(!similar(&viewer, seed.item).await.contains(&secret));
    assert!(similar(&outsider, secret).await.is_empty());
    guest_djs(&db, &viewer, &outsider, &tracks).await;
    mixes_and_feedback(&db, &viewer, &cold, &tracks).await;
    mix_pages(&db, &viewer, &cold, &tracks).await;
    let shown = viewer.get("/v1/music/mixes/daily").await;
    mix_artists(&db, &service, &server, &tracks).await;
    sqlx::query("UPDATE account_items SET last_played_at=now(),play_count=1 WHERE position_unit IS NOT NULL AND entity_id=$1")
        .bind(seed.item)
        .execute(&db)
        .await
        .unwrap();
    smart_lists(&viewer, &cold, &tracks).await;
    membership(&db, &service, &viewer, &tracks).await;
    unheard(&db, &viewer, visible, &tracks).await;
    collection(&db, &viewer, &outsider, &tracks).await;
    one_song_once(&db, &viewer, visible, &tracks).await;
    distractors(&db, visible, count).await;
    let radio = queue(&viewer, "radio", Some(seed.item)).await;
    assert!(radio.contains(&nearest.item) && radio.contains(&tracks["next"].item));
    assert_eq!(similar(&viewer, seed.item).await[0], nearest.item);
    assert_eq!(similar(&viewer, seed.artist).await[0], nearest.artist);
    assert!(!radio.contains(&secret));
    this_time(&db, &viewer, visible, secret).await;
    server.stop().await;

    // After a restart, and with new songs in the library, the list is the same.
    let server = service.start("serve").await;
    let viewer = Api::login(&service, &server, &credentials).await;
    let later = viewer.get("/v1/music/mixes/daily").await;
    assert_eq!(later["made_at"], shown["made_at"]);
    assert_eq!(page_songs(&later), page_songs(&shown));
    server.stop().await;
}

async fn dj(api: &Api<'_>, mode: Option<&str>) {
    api.request(Method::PUT, "/v1/queue/dj", Some(&json!({"dj":mode})), 200)
        .await;
}

async fn active_queue(api: &Api<'_>) -> Value {
    api.get("/v1/profile/queue?format=operations").await["entries"]["active"].clone()
}

async fn queue_op(api: &Api<'_>, mut op: Value) {
    let revision = api.get("/v1/profile/queue").await["revision"].clone();
    op["op_id"] = json!(Uuid::now_v7());
    op["expected_revision"] = revision;
    api.request(Method::POST, "/v1/profile/queue/ops", Some(&op), 200)
        .await;
}

/// The songs a smart view picks, by an automatic list's name or by rules.
async fn smart(api: &Api<'_>, name: Option<&str>, rules: Value) -> Vec<Uuid> {
    let pick = name.map_or_else(
        || ("rules", rules.to_string()),
        |name| ("list", name.to_owned()),
    );
    let url = reqwest::Url::parse_with_params("http://heya/", [pick]).unwrap();
    let page = api
        .get(&format!(
            "/v1/browse?view=smart&limit=100&{}",
            url.query().unwrap()
        ))
        .await;
    let songs: Vec<Uuid> = serde_json::from_value(page["shelves"]["results"].clone()).unwrap();
    assert_eq!(page["total"], json!(songs.len()));
    assert!(page["smart"].is_object());
    songs
}

async fn smart_lists(viewer: &Api<'_>, cold: &Api<'_>, tracks: &BTreeMap<&'static str, Track>) {
    let id = |name: &str| tracks[name].item;
    let set = |ids: Vec<Uuid>| ids.into_iter().collect::<BTreeSet<_>>();
    // Loved or liked, not heard this month, and never a disliked song.
    assert_eq!(
        set(smart(viewer, Some("fresh"), Value::Null).await),
        BTreeSet::from([id("sibling"), id("quiet")])
    );
    assert!(smart(cold, Some("fresh"), Value::Null).await.is_empty());
    let played = smart(viewer, Some("recently_played"), Value::Null).await;
    assert_eq!(played.first(), Some(&id("seed")));
    assert_eq!(played.last(), Some(&id("old")));
    let added = smart(viewer, Some("recently_added"), Value::Null).await;
    assert!(added.contains(&id("nearest")));
    assert!(!added.contains(&id("veto")) && !added.contains(&id("secret")));

    // Sound rules rank by closeness and combine with the others.
    let similar = json!({"field":"similar","id":id("seed")});
    let close = smart(viewer, None, json!({"rules":[similar]})).await;
    assert_eq!(close[0], id("seed"));
    assert!(close.contains(&id("nearest")) && !close.contains(&id("secret")));
    let unloved = smart(
        viewer,
        None,
        json!({"rules":[similar,{"field":"loved","not":true}]}),
    )
    .await;
    assert!(!unloved.contains(&id("seed")) && unloved.contains(&id("nearest")));
    let either = smart(
        viewer,
        None,
        json!({"match":"any","rules":[{"field":"loved"},{"field":"liked"}]}),
    )
    .await;
    assert_eq!(
        set(either),
        BTreeSet::from([id("seed"), id("quiet"), id("sibling")])
    );
    viewer
        .request(Method::GET, "/v1/browse?view=smart&list=nothing", None, 400)
        .await;
    viewer
        .request(Method::GET, "/v1/browse?view=smart", None, 400)
        .await;
}

/// A series of five albums: its second volume in two editions, and a special.
async fn collection(
    db: &PgPool,
    viewer: &Api<'_>,
    outsider: &Api<'_>,
    tracks: &BTreeMap<&'static str, Track>,
) {
    let id = |name: &str| tracks[name].item;
    let series = Uuid::now_v7();
    sqlx::query("INSERT INTO collection_orders(category,id,title,artist_key,title_key) VALUES('series',$1,'Series','','series')")
        .bind(series)
        .execute(db)
        .await
        .unwrap();
    for (place, special, name, year) in [
        (1, false, "seed", 1997),
        (2, false, "nearest", 2000),
        (2, false, "next", 2010),
        (3, false, "old", 2005),
        (4, true, "veto", 2005),
    ] {
        let album = tracks[name].album;
        for sql in [
            "INSERT INTO collection_slots(category,collection_id,place,special) SELECT 'series',$1,$2,$3
             WHERE $4::uuid IS NOT NULL AND $5::integer IS NOT NULL ON CONFLICT DO NOTHING",
            "INSERT INTO music_collection_albums(collection_id,place,album_id) SELECT $1,$2,$4
             WHERE $3::boolean IS NOT NULL AND $5::integer IS NOT NULL",
            "UPDATE entities SET year=$5 WHERE id=$4 AND $1::uuid IS NOT NULL
             AND $2::integer IS NOT NULL AND $3::boolean IS NOT NULL",
        ] {
            sqlx::query(sql)
                .bind(series)
                .bind(place)
                .bind(special)
                .bind(album)
                .bind(year)
                .execute(db)
                .await
                .unwrap();
        }
    }
    let ask = async |api: &Api<'_>, extra: Value, limit: Value, code: u16| -> Value {
        let mut seed = json!({"kind":"collection","id":series});
        seed.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let mut body = json!({"seed":seed});
        if !limit.is_null() {
            body["limit"] = limit;
        }
        api.request(Method::POST, "/v1/music/mix", Some(&body), code)
            .await
    };
    let songs = async |extra: Value, limit: Value| -> Vec<Uuid> {
        serde_json::from_value(ask(viewer, extra, limit, 200).await).unwrap()
    };
    let is = |song: Uuid, names: &[&str]| names.iter().any(|name| id(name) == song);

    // The radio takes from all volumes, also the song without analysis, and
    // never what the listener dislikes.
    let radio = songs(json!({}), Value::Null).await;
    let all = ["seed", "sibling", "nearest", "next", "old", "quiet"];
    assert_eq!(radio.len(), all.len());
    assert!(radio.iter().all(|song| is(*song, &all)));

    // One song of each volume in order, whichever edition it comes from.
    let trip = songs(json!({"order":"trip"}), Value::Null).await;
    assert_eq!(trip.len(), 3);
    assert!(is(trip[0], &["seed", "sibling"]));
    assert!(is(trip[1], &["nearest", "next"]));
    assert!(is(trip[2], &["old", "quiet"]));
    let ends = songs(json!({"order":"trip"}), json!(2)).await;
    assert_eq!(ends.len(), 2);
    assert!(is(ends[0], &["seed", "sibling"]) && is(ends[1], &["old", "quiet"]));

    // Whole volumes, without the second edition and the special.
    let whole = songs(json!({"order":"series"}), json!(500)).await;
    assert_eq!(whole.len(), 5);
    assert!(is(whole[0], &["seed", "sibling"]) && is(whole[1], &["seed", "sibling"]));
    assert_eq!(whole[2], id("nearest"));
    assert_eq!(songs(json!({"order":"series"}), json!(3)).await, whole[..3]);

    let span = songs(json!({"from_year":2004,"to_year":2006}), Value::Null).await;
    assert_eq!(span.len(), 2);
    assert!(span.iter().all(|song| is(*song, &["old", "quiet"])));
    assert!(
        songs(json!({"from_year":2020}), Value::Null)
            .await
            .is_empty()
    );
    ask(
        viewer,
        json!({"from_year":2006,"to_year":2004}),
        Value::Null,
        400,
    )
    .await;
    ask(viewer, json!({}), json!(501), 400).await;
    ask(viewer, json!({"id":Uuid::now_v7()}), Value::Null, 404).await;
    ask(outsider, json!({}), Value::Null, 404).await;
}

/// A compilation has a copy of one song and another mix of a second. A radio
/// plays each song once, whatever album it is on.
async fn one_song_once(
    db: &PgPool,
    viewer: &Api<'_>,
    library: Uuid,
    tracks: &BTreeMap<&'static str, Track>,
) {
    let nobody = item(db, "Various Artists", "artist", library, None).await;
    let album = item(db, "Compilation", "album", library, Some(nobody)).await;
    let mut added = Vec::new();
    for (key, title, performer, phase) in [
        ("copy of next", "Next", Some("c"), 0.2),
        ("mix of nearest", "nearest (Extended Mix)", Some("b"), 0.011),
        // Its title is all that is known.
        ("no performer", "Nearest - Radio Edit", None, 0.012),
        // Somebody else's song of the same name.
        ("cover", "Next (Live)", Some("somebody else"), 0.21),
        ("by its record", "Nearest", None, 0.013),
    ] {
        let song = item(db, key, "track", library, Some(album)).await;
        sqlx::query("UPDATE entities SET title=$2,duration_ms=240000 WHERE id=$1")
            .bind(song)
            .bind(title)
            .execute(db)
            .await
            .unwrap();
        let file: Uuid = sqlx::query_scalar(
            "WITH inserted AS (
                INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at,inspection_pending,library_id)
                SELECT gen_random_uuid(),id,$2||'.flac','primary',1,now(),$2,240000,now(),false,library_id FROM library_paths WHERE library_id=$1 RETURNING id
            ), stream AS (INSERT INTO file_streams(file_id,kind,codec) SELECT id,'audio','flac' FROM inserted)
            SELECT id FROM inserted",
        )
        .bind(library)
        .bind(key)
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO entity_files(entity_id,file_id,part_number,library_id) VALUES($1,$2,1,$3)",
        )
        .bind(song)
        .bind(file)
        .bind(library)
        .execute(db)
        .await
        .unwrap();
        publish(db, file, phase, 0.07).await;
        if let Some(name) = performer {
            sqlx::query(
                "INSERT INTO credit_entries(entry_type,entity_id,n,album_id,library_id,role,name,folded)
                 VALUES('person',$1,1,$2,$3,'performer',$4,$4)",
            )
            .bind(song)
            .bind(album)
            .bind(library)
            .bind(name)
            .execute(db)
            .await
            .unwrap();
        }
        added.push((song, file));
    }
    // A performer whom only the record of the song names.
    let singer = item(db, "Third", "artist", library, None).await;
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1)")
        .bind(singer)
        .execute(db)
        .await
        .unwrap();
    let by_record = added[4].0;
    sqlx::query(
        "INSERT INTO item_credits(credit_type,entity_id,artist_id,role,record,position)
         VALUES('artist',$1,$2,'performer',gen_random_uuid(),0)",
    )
    .bind(by_record)
    .bind(singer)
    .execute(db)
    .await
    .unwrap();
    // An artist's album can hold the song of somebody without any ID.
    sqlx::query(
        "INSERT INTO credit_entries(entry_type,entity_id,n,album_id,library_id,role,name,folded)
         VALUES('person',$1,1,$2,$3,'performer','Guest','guest')",
    )
    .bind(tracks["old"].item)
    .bind(tracks["old"].album)
    .bind(library)
    .execute(db)
    .await
    .unwrap();
    // The own album has only an excerpt of this one.
    let next = tracks["next"].item;
    let length = async |ms: Option<i64>| {
        sqlx::query("UPDATE entities SET duration_ms=$2 WHERE id=$1")
            .bind(next)
            .bind(ms)
            .execute(db)
            .await
            .unwrap();
    };
    length(Some(30_000)).await;
    let [copy, mix, unknown, cover] = [0, 1, 2, 3].map(|n: usize| added[n].0);
    let nearest = tracks["nearest"].item;
    let radio = queue(viewer, "radio", Some(tracks["seed"].item)).await;
    let count = |of: &[Uuid]| radio.iter().filter(|id| of.contains(id)).count();
    assert_eq!(
        count(&[nearest, mix, unknown]),
        1,
        "one song in three mixes"
    );
    assert!(
        radio.contains(&copy) && !radio.contains(&next),
        "the whole song"
    );
    assert!(radio.contains(&cover), "a cover is another song");
    assert_eq!(
        count(&[by_record]),
        count(&[nearest, mix]),
        "another performer"
    );
    // The seed itself does not come back from another album either.
    let radio = queue(viewer, "radio", Some(mix)).await;
    assert!(!radio.is_empty() && !radio.contains(&nearest) && !radio.contains(&unknown));

    let radio = queue(viewer, "radio", Some(tracks["quiet"].item)).await;
    assert!(radio.contains(&tracks["old"].item), "a guest on an album");

    length(None).await;
    for (song, file) in added {
        for (sql, id) in [
            ("DELETE FROM entities WHERE id=$1", song),
            ("DELETE FROM library_files WHERE id=$1", file),
        ] {
            sqlx::query(sql).bind(id).execute(db).await.unwrap();
        }
    }
    for id in [album, nobody, singer] {
        sqlx::query("DELETE FROM entities WHERE id=$1")
            .bind(id)
            .execute(db)
            .await
            .unwrap();
    }
}

/// Songs whose artist has no analysis at all, and the queues of a label.
async fn unheard(
    db: &PgPool,
    viewer: &Api<'_>,
    visible: Uuid,
    tracks: &BTreeMap<&'static str, Track>,
) {
    let id = |name: &str| tracks[name].item;
    let artist = item(db, "F", "artist", visible, None).await;
    let album = item(db, "F-album", "album", visible, Some(artist)).await;
    let song = item(db, "unheard", "track", visible, Some(album)).await;
    // No other query reads these rows, so one statement can write them all.
    sqlx::query(
        "WITH artist AS (INSERT INTO entity_specs(kind,id) VALUES('artist',$1)),
              album AS (INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',$2,$1)),
              song AS (INSERT INTO entity_specs(kind,disc_number,id) VALUES('track',1,$3)),
              file AS (
                  INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,
                      content_stamp,duration_ms,probed_at,inspection_pending,library_id)
                  SELECT gen_random_uuid(),id,'unheard.flac','primary',1,now(),'unheard',120000,
                      now(),false,library_id FROM library_paths WHERE library_id=$4 RETURNING id
              ), stream AS (
                  INSERT INTO file_streams(file_id,kind,codec) SELECT id,'audio','flac' FROM file
              )
         INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
         SELECT $3,id,1,$4 FROM file",
    )
    .bind(artist)
    .bind(album)
    .bind(song)
    .bind(visible)
    .execute(db)
    .await
    .unwrap();
    let known = [
        "seed", "sibling", "nearest", "next", "veto", "old", "quiet", "secret",
    ];
    let checked = async |what: &str, songs: Vec<Uuid>| {
        assert!(!songs.is_empty(), "{what} is empty");
        assert!(
            songs
                .iter()
                .all(|pick| *pick != song && *pick != id("secret")),
            "{what}"
        );
        assert!(
            songs
                .iter()
                .all(|pick| known.iter().any(|name| id(name) == *pick)),
            "{what}"
        );
        songs
    };
    let djs = async || {
        for mode in ["echo", "flow", "voyage"] {
            dj(viewer, None).await;
            queue_op(
                viewer,
                json!({"op":"replace","items":[song,id("quiet")],"index":0}),
            )
            .await;
            dj(viewer, Some(mode)).await;
            let state = active_queue(viewer).await;
            let songs = serde_json::from_value(state["dj_songs"].clone()).unwrap_or_default();
            checked(mode, songs).await;
        }
        dj(viewer, None).await;
    };
    // Nothing is known of it: any songs will do, and none sound like it.
    checked("any song", queue(viewer, "radio", Some(song)).await).await;
    djs().await;
    assert!(similar(viewer, song).await.is_empty());

    // With a genre, songs of that genre and what sounds like them.
    for name in [song, id("next")] {
        sqlx::query("INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value) VALUES('detail',$1,'genre',0,'trance')")
            .bind(name)
            .execute(db)
            .await
            .unwrap();
    }
    let radio = checked("genre radio", queue(viewer, "radio", Some(song)).await).await;
    // What the listener loves may come before it.
    assert!(radio.contains(&id("next")));
    assert!(!similar(viewer, song).await.is_empty());
    djs().await;
    // An analyzed song of a compilation says nothing about another compilation.
    sqlx::query("UPDATE entities SET title='Various Artists' WHERE id=$1")
        .bind(artist)
        .execute(db)
        .await
        .unwrap();
    let other = item(db, "F-other", "album", visible, Some(artist)).await;
    sqlx::query("UPDATE entities SET parent_id=$2 WHERE id=$1")
        .bind(id("old"))
        .bind(other)
        .execute(db)
        .await
        .unwrap();
    assert_ne!(similar(viewer, song).await.first(), Some(&id("old")));
    sqlx::query("UPDATE entities SET parent_id=$2 WHERE id=$1")
        .bind(id("old"))
        .bind(tracks["old"].album)
        .execute(db)
        .await
        .unwrap();
    let mix = async |seed: Value| -> Vec<Uuid> {
        let body = json!({"seed":seed,"limit":20});
        let reply = viewer
            .request(Method::POST, "/v1/music/mix", Some(&body), 200)
            .await;
        serde_json::from_value(reply).unwrap()
    };
    let songs = mix(json!({"kind":"track","id":song})).await;
    assert!(checked("genre mix", songs).await.contains(&id("next")));

    // A mood and a style come from the analysis, under either name of a style.
    sqlx::query(
        "UPDATE sonic_analysis SET styles='{Electronic---Trance}',style_scores='{0.4}',
             tags='{mood_happy,mood_sad}',tag_scores='{0.9,0.1}' WHERE file_id=$1",
    )
    .bind(tracks["next"].file)
    .execute(db)
    .await
    .unwrap();
    for (kind, value) in [
        ("style", "Electronic---Trance"),
        ("style", "electronic / trance"),
        ("mood", "Happy"),
        ("genre", "Trance"),
    ] {
        let songs = mix(json!({"kind":kind,"value":value})).await;
        assert!(songs.contains(&id("next")), "{kind} {value}");
    }
    assert!(mix(json!({"kind":"mood","value":"sad"})).await.is_empty());
    let named = viewer.get("/v1/music/seeds?kind=style&q=trance").await;
    assert_eq!(named, json!(["Electronic / Trance"]));

    // Time travel takes the decade that has the songs: the one of three, not of one.
    for station in ["library", "deep_cuts", "random_album", "time_travel"] {
        let reply = viewer
            .get(&format!(
                "/v1/music/stations/queue?station={station}&limit=20"
            ))
            .await;
        let songs: Vec<Uuid> = serde_json::from_value(reply).unwrap();
        assert!(
            !songs.is_empty() && !songs.contains(&id("secret")),
            "{station}"
        );
        if station == "time_travel" {
            assert!(!songs.contains(&id("next")) && songs.len() > 1, "{songs:?}");
        }
    }
}

async fn guest_djs(
    db: &PgPool,
    viewer: &Api<'_>,
    outsider: &Api<'_>,
    tracks: &BTreeMap<&'static str, Track>,
) {
    let id = |name: &str| tracks[name].item;
    viewer
        .request(
            Method::PUT,
            "/v1/queue/dj",
            Some(&json!({"dj":"chaos"})),
            400,
        )
        .await;
    // A DJ can be on before there is a queue.
    dj(outsider, Some("echo")).await;
    assert_eq!(active_queue(outsider).await["dj"], "echo");
    // The songs a DJ adds when `names[index]` plays.
    let picks = async |mode: &str, names: &[&str], index: usize| -> Vec<Uuid> {
        dj(viewer, None).await;
        let items: Vec<_> = names.iter().map(|name| id(name)).collect();
        queue_op(viewer, json!({"op":"replace","items":items,"index":index})).await;
        dj(viewer, Some(mode)).await;
        let state = active_queue(viewer).await;
        let songs: Vec<Uuid> =
            serde_json::from_value(state["dj_songs"].clone()).unwrap_or_default();
        let after: Vec<Uuid> = serde_json::from_value(state["items"].clone()).unwrap();
        assert_eq!(
            after[index + 1..][..songs.len()],
            songs,
            "{mode} adds its songs next"
        );
        assert_eq!(after.len(), items.len() + songs.len());
        songs
    };
    // Echo leaves the artist, Encore and Spotlight stay with them.
    let echo = picks("echo", &["seed", "next"], 0).await;
    assert_eq!(echo.len(), 2);
    assert!(
        echo.iter()
            .all(|pick| [id("nearest"), id("veto")].contains(pick))
    );
    // The DJ stays on for the next queue. Its song becomes the listener's once queued by hand.
    queue_op(
        viewer,
        json!({"op":"insert_next","items":[echo[1]],"expected_current":id("seed")}),
    )
    .await;
    let state = active_queue(viewer).await;
    assert_eq!(state["items"][1], json!(echo[1]));
    assert!(
        !state["dj_songs"]
            .as_array()
            .unwrap()
            .contains(&json!(echo[1]))
    );
    dj(viewer, None).await;
    let state = active_queue(viewer).await;
    assert_eq!(state["items"], json!([id("seed"), echo[1], id("next")]));
    assert!(state.get("dj").is_none() && state.get("dj_songs").is_none());

    for mode in ["encore", "spotlight"] {
        assert_eq!(picks(mode, &["seed"], 0).await, [id("sibling")]);
        assert!(picks(mode, &["sibling", "seed"], 1).await.is_empty());
    }
    assert!(picks("flow", &["seed"], 0).await.contains(&id("nearest")));
    let voyage = picks("voyage", &["seed", "next"], 0).await;
    assert!(!voyage.is_empty() && !voyage.contains(&id("next")));
    // Without a release year Timewarp follows the sound. With one it keeps to the era.
    assert!(!picks("timewarp", &["seed"], 0).await.is_empty());
    for (name, year) in [("seed", 1984), ("quiet", 1986), ("next", 1999)] {
        sqlx::query("UPDATE entities SET year=$2 WHERE id=$1")
            .bind(tracks[name].album)
            .bind(year)
            .execute(db)
            .await
            .unwrap();
    }
    let era = picks("timewarp", &["seed"], 0).await;
    assert_eq!(era.len(), 2);
    assert!(
        era.iter()
            .all(|pick| [id("sibling"), id("old"), id("quiet")].contains(pick))
    );
    // A short skit never interrupts a run.
    sqlx::query("UPDATE entities SET duration_ms=20000 WHERE id=$1")
        .bind(id("sibling"))
        .execute(db)
        .await
        .unwrap();
    assert!(picks("encore", &["seed"], 0).await.is_empty());
    sqlx::query("UPDATE entities SET duration_ms=NULL WHERE id=$1")
        .bind(id("sibling"))
        .execute(db)
        .await
        .unwrap();
    dj(viewer, None).await;
    dj(outsider, None).await;
}

async fn mixes_and_feedback(
    db: &PgPool,
    viewer: &Api<'_>,
    cold: &Api<'_>,
    tracks: &BTreeMap<&str, Track>,
) {
    let seed = &tracks["seed"];
    let sibling = tracks["sibling"].item;
    let nearest = tracks["nearest"].item;
    let next = tracks["next"].item;
    let veto = tracks["veto"].item;
    let old = tracks["old"].item;
    let quiet = tracks["quiet"].item;
    let secret = tracks["secret"].item;
    patch(
        viewer,
        "loved",
        json!({(seed.item.to_string()):true,(quiet.to_string()):true,(veto.to_string()):true}),
    )
    .await;
    patch(
        viewer,
        "reactions",
        json!({(sibling.to_string()):1,(veto.to_string()):-1}),
    )
    .await;
    progress(viewer, seed.item, 800, false).await;
    progress(viewer, old, 800, true).await;
    progress(viewer, next, 0, false).await;
    sqlx::query(
        "UPDATE account_items SET updated_at=now()-interval '45 days',last_played_at=now()-interval '45 days' WHERE position_unit IS NOT NULL AND entity_id=$1",
    )
    .bind(old)
    .execute(db)
    .await
    .unwrap();
    let state = mixes(viewer).await;
    assert!(state.values().all(|available| *available), "{state:?}");
    let set = |ids: Vec<Uuid>| ids.into_iter().collect::<BTreeSet<_>>();
    assert_eq!(
        set(queue(viewer, "favorites", None).await),
        BTreeSet::from([seed.item, sibling, quiet])
    );
    assert_eq!(queue(viewer, "rediscover", None).await, [old]);
    // Not to be learned from, alone or with its playlist. The play stays.
    let change = async |section: &str, mut op: Value| -> Value {
        op["op_id"] = json!(Uuid::now_v7());
        let path = format!("/v1/profile/{section}/ops");
        viewer.request(Method::POST, &path, Some(&op), 200).await
    };
    // A mix keeps its songs for the day. The mark counts at the next drawing.
    let rediscover = async || {
        sqlx::query("UPDATE lists SET renew_at=now() WHERE origin='mix' AND mix_key='rediscover'")
            .execute(db)
            .await
            .unwrap();
        queue(viewer, "rediscover", None).await
    };
    change("unlearned", json!({"op":"add","items":[old]})).await;
    assert_eq!(queue(viewer, "rediscover", None).await, [old]);
    assert!(rediscover().await.is_empty());
    let marks = viewer.get("/v1/profile/unlearned").await;
    assert_eq!(marks["entries"], json!({(old.to_string()):true}));
    change("unlearned", json!({"op":"remove","item":old})).await;
    assert_eq!(rediscover().await, [old]);
    let playlists = async |op: Value| change("playlists", op).await;
    let made = playlists(json!({"op":"create","name":"Sleep","items":[old]})).await;
    let list = &made["id"];
    let changed = playlists(json!({"op":"learn","id":list,"learn":false})).await;
    assert_eq!(changed["entry"]["unlearned"], true, "{changed}");
    assert!(rediscover().await.is_empty());
    let albums: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM accounts a, unlearned_albums(a.id) WHERE a.username='viewer'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(albums, 1);
    playlists(json!({"op":"learn","id":list,"learn":true})).await;
    assert_eq!(rediscover().await, [old]);
    assert_eq!(
        set(queue(viewer, "discovery", None).await),
        BTreeSet::from([nearest, next])
    );
    let daily = queue(viewer, "daily", None).await;
    assert!(
        [seed.item, sibling, old, quiet, nearest, next]
            .iter()
            .all(|id| daily.contains(id))
    );
    assert!(!daily.contains(&veto));
    let resolved = viewer
        .request(
            Method::POST,
            "/v1/browse/resolve",
            Some(&json!({"ids":daily})),
            200,
        )
        .await;
    assert_eq!(resolved["shelves"]["results"], json!(daily));
    let items = resolved["items"].as_array().unwrap();
    assert!(
        daily
            .iter()
            .all(|id| items.iter().any(|item| item["id"] == json!(id)))
    );
    let artists: BTreeMap<_, _> = tracks
        .values()
        .map(|track| (track.item, track.artist))
        .collect();
    assert!(
        daily
            .windows(2)
            .all(|pair| artists[&pair[0]] != artists[&pair[1]])
    );
    for mix in mixes(cold).await.keys() {
        assert!(queue(cold, mix, None).await.is_empty());
    }
    for lead in [seed.item, seed.album, seed.artist] {
        let radio = queue(viewer, "radio", Some(lead)).await;
        assert!(radio.contains(&nearest) && radio.contains(&next));
        assert!(
            [secret, veto, quiet, old]
                .iter()
                .all(|id| !radio.contains(id))
        );
        assert_eq!(radio.len(), radio.iter().collect::<BTreeSet<_>>().len());
    }
    let radio = queue(viewer, "radio", Some(seed.item)).await;
    assert!(!radio.contains(&seed.item));
    assert_eq!(
        queue_response(viewer, "radio", Some(seed.item), Some(1), 200)
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(queue(viewer, "radio", Some(seed.item)).await, radio);
    let cold_radio = queue(cold, "radio", Some(seed.item)).await;
    assert!(cold_radio.contains(&nearest) && cold_radio.contains(&veto));
}

async fn membership(
    db: &PgPool,
    service: &Service,
    viewer: &Api<'_>,
    tracks: &BTreeMap<&str, Track>,
) {
    let nearest = &tracks["nearest"];
    let seed = &tracks["seed"];
    let secret = tracks["secret"].item;
    let set_status = |status| {
        sqlx::query("UPDATE library_files SET status=$1 WHERE id=$2")
            .bind(status)
            .bind(nearest.file)
            .execute(db)
    };
    set_status("missing").await.unwrap();
    assert!(
        !queue(viewer, "radio", Some(seed.item))
            .await
            .contains(&nearest.item)
    );
    assert!(!similar(viewer, seed.artist).await.contains(&nearest.artist));
    set_status("ok").await.unwrap();
    assert!(
        queue(viewer, "radio", Some(seed.item))
            .await
            .contains(&nearest.item)
    );
    let mut tx = db.begin().await.unwrap();
    sqlx::query("UPDATE library_files SET content_stamp='replacement' WHERE id=$1")
        .bind(nearest.file)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DELETE FROM sonic_analysis WHERE file_id=$1")
        .bind(nearest.file)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(
        !queue(viewer, "radio", Some(seed.item))
            .await
            .contains(&nearest.item)
    );
    publish(db, nearest.file, 0.01, 0.07).await;
    assert!(
        queue(viewer, "radio", Some(seed.item))
            .await
            .contains(&nearest.item)
    );
    let route = format!("/v1/items/{secret}/similar");
    viewer.request(Method::GET, &route, None, 404).await;
    let indexed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sonic_analysis WHERE file_id=$1 AND cardinality(projection_bands)>0",
    )
    .bind(tracks["secret"].file)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(indexed, 1);
    service.cli(&["user", "grant", "viewer", "hidden"]).await;
    assert!(similar(viewer, secret).await.contains(&nearest.item));
    // The identical recording may be used as a seed after granting access.
    // Similar results still suppress duplicates of the seed.
    assert!(!similar(viewer, seed.item).await.contains(&secret));
    service.cli(&["user", "revoke", "viewer", "hidden"]).await;
    viewer.request(Method::GET, &route, None, 404).await;
}
