use std::fs;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::support::{Api, Postgres, Service};

const BACH: &str = "11111111-1111-1111-1111-111111111111";
const WILLIAMS: &str = "22222222-2222-2222-2222-222222222222";
const DOC: &str = "3f1c9a52-6b7d-4e08-9c41-d2a85e7b6f13";
const OTHER_WILLIAMS: &str = "33333333-3333-3333-3333-333333333333";
const WORK: &str = "44444444-4444-4444-4444-444444444444";

fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect::<String>()
}

async fn entity(db: &PgPool, library: &str, name: &str, kind: &str, parent: Option<&str>) {
    sqlx::query(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,release_date)
         SELECT md5($1)::uuid,id,$1,$1,lower($1),$1,$2,md5($3)::uuid,
            CASE $1 WHEN 'First' THEN date '2001-01-01' WHEN 'Second' THEN date '2002-01-01' END
         FROM libraries WHERE name=$4",
    )
    .bind(name)
    .bind(kind)
    .bind(parent)
    .bind(library)
    .execute(db)
    .await
    .unwrap();
}

async fn credit(db: &PgPool, on: &str, role: &str, name: &str, mbid: Option<&str>) {
    sqlx::query(
        "INSERT INTO music_contributors(entity_id,source,ordinal,role,label,name,musicbrainz_key)
         SELECT md5($1)::uuid,'local',count(*),$2,$2,$3,$4::uuid
         FROM music_contributors WHERE entity_id=md5($1)::uuid",
    )
    .bind(on)
    .bind(role)
    .bind(name)
    .bind(mbid)
    .execute(db)
    .await
    .unwrap();
}

async fn part(db: &PgPool, track: &str, mbid: Option<&str>, title: &str, number: Option<i32>) {
    sqlx::query(
        "INSERT INTO music_works(entity_id,source,ordinal,musicbrainz_key,title,movement,movement_number)
         VALUES(md5($1)::uuid,'local',0,$2::uuid,$3,'Part '||$4::int,$4)",
    )
    .bind(track)
    .bind(mbid)
    .bind(title)
    .bind(number)
    .execute(db)
    .await
    .unwrap();
}

async fn id(db: &PgPool, name: &str) -> Value {
    let id: uuid::Uuid = sqlx::query_scalar("SELECT md5($1)::uuid")
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap();
    json!(id)
}

fn names(list: &Value) -> Vec<&str> {
    let list = list.as_array().unwrap();
    list.iter().map(|p| p["name"].as_str().unwrap()).collect()
}

/// "Music" is shared with the viewer and "hidden" is not.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn music_people_and_works_follow_identity_and_grants() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    for name in ["Music", "hidden"] {
        let folder = data.path().join(name);
        fs::create_dir_all(&folder).unwrap();
        service
            .json(&["library", "add", name, "music", folder.to_str().unwrap()])
            .await;
    }
    for (library, artist, albums) in [
        (
            "Music",
            "Band",
            &[("First", &["a", "b", "c"][..]), ("Second", &["d", "e"][..])][..],
        ),
        ("hidden", "Ghost", &[("Secret", &["s"][..])][..]),
    ] {
        entity(&db, library, artist, "artist", None).await;
        sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',md5($1)::uuid)")
            .bind(artist)
            .execute(&db)
            .await
            .unwrap();
        for (album, tracks) in albums {
            entity(&db, library, album, "album", Some(artist)).await;
            sqlx::query(
                "INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',md5($1)::uuid,md5($2)::uuid)",
            )
            .bind(album)
            .bind(artist)
            .execute(&db)
            .await
            .unwrap();
            for (number, track) in tracks.iter().enumerate() {
                entity(&db, library, track, "track", Some(album)).await;
                sqlx::query("INSERT INTO entity_specs(kind,disc_number,id,track_number) VALUES('track',1,md5($1)::uuid,$2)")
                    .bind(track)
                    .bind(number as i32 + 1)
                    .execute(&db)
                    .await
                    .unwrap();
            }
        }
    }
    // One spelling with an ID, the same name without one, and a printed-only name.
    for track in ["a", "b"] {
        credit(&db, track, "composer", "J. S. Bach", Some(BACH)).await;
    }
    credit(&db, "d", "composer", "j. s. bach ", None).await;
    credit(&db, "c", "composer", "Anna / Nameless", None).await;
    // Two IDs share a name, so the name alone stays separate.
    credit(&db, "a", "performer", "John Williams", Some(WILLIAMS)).await;
    credit(&db, "b", "performer", "John Williams", Some(OTHER_WILLIAMS)).await;
    credit(&db, "c", "performer", "John Williams", None).await;
    credit(&db, "First", "conductor", "Band", None).await;
    // Neither a hidden ID nor a hidden credit can change what the viewer sees.
    credit(&db, "s", "composer", "Anna / Nameless", Some(WILLIAMS)).await;
    credit(&db, "s", "composer", "Secret Writer", None).await;
    sqlx::query(
        "UPDATE music_contributors SET artist_id=md5(CASE entity_id WHEN md5('s')::uuid
             THEN 'Ghost' ELSE 'Band' END)::uuid
         WHERE name IN ('Band','J. S. Bach')",
    )
    .execute(&db)
    .await
    .unwrap();

    // Movements arrive out of track order. The second album has no work ID.
    for (track, number) in [("a", 2), ("b", 1)] {
        part(&db, track, Some(WORK), "Suite", Some(number)).await;
    }
    part(&db, "d", None, "suite ", Some(3)).await;
    part(&db, "c", None, "Suite", None).await;
    part(&db, "s", None, "Hidden Suite", None).await;

    let viewer = service.account("viewer", "Music").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &viewer).await;
    let bach = format!("mbid:{BACH}");

    // A song with a match has a public address, one without has none, and
    // nobody hears of a song in a library that is not theirs.
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,kind,match_state,provider_entity_key)
         VALUES(md5('a')::uuid,'track','ready',$1::uuid)
         ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',provider_entity_key=$1::uuid",
    )
    .bind(WORK)
    .execute(&db)
    .await
    .unwrap();
    let share = |id: Value| format!("/v1/items/{}/share", id.as_str().unwrap());
    let shared = api.get(&share(id(&db, "a").await)).await;
    assert_eq!(shared["url"], format!("https://heya.media/share/{WORK}"));
    // It names what the song belongs to, also what has no page.
    assert_eq!(
        shared["links"],
        json!([
            {"kind": "track", "title": "a", "url": shared["url"]},
            {"kind": "album", "title": "First", "url": null},
            {"kind": "artist", "title": "Band", "url": null}
        ])
    );
    // The record knows each artist of the song.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO artist_credit_reads(record,entity_id) VALUES('{WORK}',md5('a')::uuid);
         INSERT INTO artist_credits(record,position,artist_record,name,featured)
           VALUES('{WORK}',0,'{BACH}','Band',false),('{WORK}',1,'{WILLIAMS}','Guest',true)"
    )))
    .execute(&db)
    .await
    .unwrap();
    let shared = api.get(&share(id(&db, "a").await)).await;
    assert_eq!(
        shared["links"][3],
        json!({"kind": "artist", "title": "Guest", "url": format!("https://heya.media/share/{WILLIAMS}")})
    );
    let alone = api.get(&share(id(&db, "b").await)).await;
    assert_eq!(alone["url"], Value::Null);
    // So has a film.
    entity(&db, "Music", "Film", "movie", None).await;
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,kind,match_state,provider_entity_key)
         VALUES(md5('Film')::uuid,'movie','ready',$1::uuid)
         ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',provider_entity_key=$1::uuid",
    )
    .bind(OTHER_WILLIAMS)
    .execute(&db)
    .await
    .unwrap();
    let film = api.get(&share(id(&db, "Film").await)).await;
    assert_eq!(
        film["url"],
        format!("https://heya.media/share/{OTHER_WILLIAMS}")
    );
    assert_eq!(film["links"].as_array().unwrap().len(), 1);
    let hidden = share(id(&db, "s").await);
    assert_eq!(api.answer(Method::GET, &hidden).await.0, 404);
    let anna = "name:anna / nameless";

    // Wait for the worker to list the people of the Credits page.
    let worker = service.start("worker").await;
    for _ in 0..600 {
        if api.get("/v1/music/credits").await["works"] == 2
            && api.get("/v1/music/people?role=composer").await["total"] == 2
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    worker.stop().await;
    let composers = api.get("/v1/music/people?role=composer").await;
    assert_eq!(
        names(&composers["people"]),
        ["Anna / Nameless", "J. S. Bach"]
    );
    assert_eq!(composers["total"], 2);
    assert_eq!(composers["next"], Value::Null);
    assert_eq!(composers["people"][0]["key"], anna);
    assert_eq!(composers["people"][0]["artist_id"], Value::Null);
    assert_eq!(composers["people"][1]["key"], bach);
    assert_eq!(composers["people"][1]["tracks"], 3);
    assert_eq!(composers["people"][1]["albums"], 2);
    assert_eq!(composers["people"][1]["artist_id"], id(&db, "Band").await);

    assert_eq!(
        api.get("/v1/music/credits").await,
        json!({"works": 2, "roles": [
            {"role": "composer", "people": 2},
            {"role": "conductor", "people": 1},
            {"role": "performer", "people": 3}
        ]})
    );

    let first = api
        .get("/v1/music/people?role=composer&sort=tracks&limit=1")
        .await;
    assert_eq!(names(&first["people"]), ["J. S. Bach"]);
    assert_eq!((&first["total"], &first["next"]), (&json!(2), &json!(1)));
    let past = api.get("/v1/music/people?role=composer&offset=9").await;
    assert_eq!((&past["total"], &past["people"]), (&json!(2), &json!([])));
    let found = api.get("/v1/music/people?role=composer&q=NAMEL").await;
    assert_eq!(names(&found["people"]), ["Anna / Nameless"]);

    let performers = api.get("/v1/music/people?role=performer").await;
    let mut keys: Vec<_> = performers["people"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["key"].as_str().unwrap().to_owned())
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            format!("mbid:{WILLIAMS}"),
            format!("mbid:{OTHER_WILLIAMS}"),
            "name:john williams".to_owned()
        ]
    );
    let conductors = api.get("/v1/music/people?role=conductor").await;
    assert_eq!(conductors["people"][0]["albums"], 1);
    assert_eq!(conductors["people"][0]["tracks"], 0);

    let person = api
        .get(&format!("/v1/music/person?key={}&limit=2", encode(&bach)))
        .await;
    assert_eq!(person["name"], "J. S. Bach");
    assert_eq!(person["mbid"], BACH);
    assert_eq!(
        person["roles"],
        json!([{"role": "composer", "tracks": 3, "albums": 2}])
    );
    assert_eq!(
        person["album_ids"],
        json!([id(&db, "Second").await, id(&db, "First").await])
    );
    assert_eq!(
        person["track_ids"],
        json!([id(&db, "d").await, id(&db, "a").await])
    );
    assert_eq!(person["next"], 2);
    let rest = api
        .get(&format!(
            "/v1/music/person?key={}&limit=2&offset=2",
            encode(&bach)
        ))
        .await;
    assert_eq!(rest["track_ids"], json!([id(&db, "b").await]));
    assert_eq!(rest["next"], Value::Null);
    let none = api
        .get(&format!(
            "/v1/music/person?key={}&role=mixer",
            encode(&bach)
        ))
        .await;
    assert_eq!(none["track_ids"], json!([]));
    assert_eq!(none["roles"].as_array().unwrap().len(), 1);
    let nameless = api
        .get(&format!("/v1/music/person?key={}", encode(anna)))
        .await;
    assert_eq!(nameless["track_ids"], json!([id(&db, "c").await]));

    let merged = api
        .get(&format!(
            "/v1/music/person?key={}",
            encode("name:j. s. bach")
        ))
        .await;
    assert_eq!(merged["key"], bach);
    assert_eq!(merged["mbid"], BACH);
    assert_eq!(merged["roles"], person["roles"]);

    let works = api.get("/v1/music/works").await;
    assert_eq!(works["total"], 2, "{works}");
    let suites = works["works"].as_array().unwrap();
    let suite = suites
        .iter()
        .find(|w| w["mbid"] == WORK)
        .expect("work with an ID");
    assert_eq!(suite["title"], "Suite");
    assert_eq!(suite["composers"], json!(["J. S. Bach"]));
    assert_eq!(suite["recordings"], 2);
    assert_eq!(suite["movements"], 3);
    let other = suites.iter().find(|w| w["mbid"] == Value::Null).unwrap();
    assert_eq!(other["composers"], json!(["Anna / Nameless"]));
    for (query, total) in [
        (format!("composer={}", encode(&bach)), 1),
        // A name from one credit stands for the only ID it has.
        (format!("composer={}", encode("name:J. S. Bach")), 1),
        (format!("composer={}", encode(anna)), 1),
        ("composer=name%3Anobody".to_owned(), 0),
        ("q=uit".to_owned(), 2),
        ("q=hidden".to_owned(), 0),
    ] {
        let answer = api.get(&format!("/v1/music/works?{query}")).await;
        assert_eq!(answer["total"], total, "{query}");
    }

    let detail = api.get(&format!("/v1/music/work?key=mbid%3A{WORK}")).await;
    assert_eq!(
        detail["composers"],
        json!([{"key": bach, "name": "J. S. Bach"}])
    );
    let recordings = &detail["recordings"];
    assert_eq!(recordings[0]["album_id"], id(&db, "Second").await);
    assert_eq!(recordings[1]["album_id"], id(&db, "First").await);
    assert_eq!(recordings[1]["tracks"][0]["id"], id(&db, "b").await);
    assert_eq!(recordings[1]["tracks"][0]["number"], 1);
    assert_eq!(recordings[1]["tracks"][1]["movement"], "Part 2");
    let named = api
        .get(&format!(
            "/v1/music/work?key={}",
            encode(other["key"].as_str().unwrap())
        ))
        .await;
    assert_eq!(named["title"], "Suite");
    assert_eq!(
        named["recordings"][0]["tracks"][0]["id"],
        id(&db, "c").await
    );

    // So does a work's name key, with its composer named the same way.
    let counted = api
        .get(&format!(
            "/v1/music/work?key={}",
            encode(r#"name:["SUITE","name:J. S. Bach"]"#)
        ))
        .await;
    assert_eq!(counted, detail);

    for (path, status) in [
        ("people", 400),
        ("people?role=singer", 400),
        ("person?key=bach", 400),
        ("person?key=mbid%3Anope", 400),
        ("person?key=name%3A", 400),
        ("person?key=name%3Asecret%20writer", 404),
        ("works?composer=nope", 400),
        ("work?key=name%3Asuite", 400),
        ("work?key=name%3A%5B%22hidden%20suite%22%5D", 404),
        ("work?key=mbid%3A99999999-9999-9999-9999-999999999999", 404),
    ] {
        api.exchange(
            Method::GET,
            &format!("/v1/music/{path}"),
            None,
            None,
            status,
        )
        .await;
    }
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_name_without_an_id_follows_the_credits_of_its_album_artist() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_TEST_FAST_PASSES", "1");
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    for name in ["Music", "hidden"] {
        let folder = data.path().join(name);
        fs::create_dir_all(&folder).unwrap();
        service
            .json(&["library", "add", name, "music", folder.to_str().unwrap()])
            .await;
    }
    for (library, artist, album, tracks) in [
        ("Music", "Band", "First", &["a", "b"][..]),
        ("Music", "Band", "Second", &["c"][..]),
        ("hidden", "Ghost", "Secret", &["s"][..]),
    ] {
        if album != "Second" {
            entity(&db, library, artist, "artist", None).await;
        }
        entity(&db, library, album, "album", Some(artist)).await;
        for track in tracks {
            entity(&db, library, track, "track", Some(album)).await;
        }
    }
    credit(&db, "a", "composer", "Jo Writer", Some(WILLIAMS)).await;
    credit(&db, "c", "composer", "Jo Writer", None).await;
    // The same name elsewhere proves nothing.
    credit(&db, "s", "composer", "Jo Writer", None).await;

    let viewer = service.account("viewer", "Music").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &viewer).await;
    let rows = async || -> Vec<(uuid::Uuid, String)> {
        sqlx::query_as("SELECT scope_id,mbid::text FROM music_name_people WHERE folded='jo writer'")
            .fetch_all(&db)
            .await
            .unwrap()
    };
    let tracks = async |mbid: &str| -> Value {
        let key = encode(&format!("mbid:{mbid}"));
        api.get(&format!("/v1/music/person?key={key}")).await["track_ids"].clone()
    };
    let worker = service.start("worker").await;
    for _ in 0..900 {
        if !rows().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let band: uuid::Uuid = sqlx::query_scalar("SELECT md5('Band')::uuid")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(rows().await, [(band, WILLIAMS.to_owned())]);
    assert_eq!(tracks(WILLIAMS).await.as_array().unwrap().len(), 2);

    // A second person of that name: the credit with its own ID keeps it, and
    // the one without becomes nameless again.
    credit(&db, "b", "composer", "Jo Writer", Some(OTHER_WILLIAMS)).await;
    // The change wakes a pass over its name, long before one over everything.
    for _ in 0..900 {
        if rows().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert!(rows().await.is_empty());
    assert_eq!(tracks(WILLIAMS).await, json!([id(&db, "a").await]));
    assert_eq!(tracks(OTHER_WILLIAMS).await, json!([id(&db, "b").await]));

    // The song with the other person goes, and its credit with it: the name is
    // one person's again.
    sqlx::query("DELETE FROM entities WHERE id=md5('b')::uuid")
        .execute(&db)
        .await
        .unwrap();
    for _ in 0..900 {
        if !rows().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(rows().await, [(band, WILLIAMS.to_owned())]);

    // A spelling that no file gives an ID, only the linked artist does. The
    // person keeps its songs when a song under either spelling comes.
    entity(&db, "Music", "Doc", "artist", None).await;
    sqlx::query(
        "INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value) VALUES('detail',0,md5('Doc')::uuid,'musicbrainz',$1)",
    )
    .bind(DOC)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',md5('Doc')::uuid) ON CONFLICT DO NOTHING")
        .execute(&db)
        .await
        .unwrap();
    entity(&db, "Music", "Third", "album", Some("Doc")).await;
    for track in ["d", "e", "f", "g"] {
        entity(&db, "Music", track, "track", Some("Third")).await;
    }
    credit(&db, "d", "composer", "Doc. Rough", Some(DOC)).await;
    credit(&db, "e", "performer", "Doc Rough", None).await;
    sqlx::query(
        "UPDATE music_contributors SET artist_id=md5('Doc')::uuid WHERE entity_id=md5('e')::uuid",
    )
    .execute(&db)
    .await
    .unwrap();
    credit(&db, "e", "composer", "Doc Rough", None).await;
    let composed = async |wanted: i32| {
        let mut last = None;
        for _ in 0..900 {
            last = sqlx::query_scalar::<_, i32>(
                "SELECT tracks FROM credit_totals WHERE entry_type='person' AND role='composer' AND key='mbid:'||$1",
            )
            .bind(DOC)
            .fetch_optional(&db)
            .await
            .unwrap();
            if last == Some(wanted) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        panic!("{last:?} songs in place of {wanted}");
    };
    composed(2).await;
    credit(&db, "f", "composer", "Doc. Rough", Some(DOC)).await;
    composed(3).await;
    credit(&db, "g", "composer", "Doc Rough", None).await;
    composed(4).await;
    worker.stop().await;
    server.stop().await;
}
