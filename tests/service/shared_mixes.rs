use std::collections::BTreeSet;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

/// Ten artists with an album of six songs each, `song-0` to `song-59`. The last
/// artist is in a second library.
async fn seed(db: &PgPool) {
    sqlx::raw_sql(
        r#"
        INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title,parent_id)
        SELECT md5(x.key)::uuid,l.id,x.key,x.kind,x.key,x.key,x.key,md5(x.parent)::uuid
        FROM (
            SELECT 'artist-'||a AS key,'artist' AS kind,NULL AS parent,a,0 AS n FROM generate_series(0,9) a
            UNION ALL SELECT 'album-'||a,'album','artist-'||a,a,1 FROM generate_series(0,9) a
        ) x JOIN libraries l ON l.name=CASE WHEN x.a=9 THEN 'private' ELSE 'music' END ORDER BY x.n;
        INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title,parent_id,duration_ms,added_at)
        SELECT md5('song-'||n)::uuid,l.id,'song-'||n,'track','song-'||n,'song-'||n,'song-'||n,
            md5('album-'||n/6)::uuid,100000,now()-interval '1 year'
        FROM generate_series(0,59) n
        JOIN libraries l ON l.name=CASE WHEN n/6=9 THEN 'private' ELSE 'music' END;
        INSERT INTO entity_specs(kind,id,disc_number,track_number)
        SELECT 'track',md5('song-'||n)::uuid,1,1+n%6 FROM generate_series(0,59) n ON CONFLICT DO NOTHING;
        INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,content_stamp,duration_ms,probed_at,library_id)
        SELECT e.id,p.id,e.entity_key||'.flac','primary',123,now(),e.entity_key,100000,now(),e.library_id
        FROM entities e JOIN library_paths p ON p.library_id=e.library_id WHERE e.kind='track';
        INSERT INTO file_streams(file_id,kind,codec) SELECT id,'audio','flac' FROM entities WHERE kind='track';
        INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
        SELECT id,id,1,library_id FROM entities WHERE kind='track';
        "#,
    )
    .execute(db)
    .await
    .unwrap();
}

/// The account played these songs `days` days ago.
async fn played(db: &PgPool, name: &str, songs: std::ops::Range<i32>, days: i32) {
    sqlx::query(
        "INSERT INTO account_items(account_id,entity_id,position_unit,position,finished,play_count,updated_at,last_played_at)
         SELECT a.id,md5('song-'||n)::uuid,'ms',0,true,6,now()-make_interval(days => $4),now()-make_interval(days => $4)
         FROM accounts a,generate_series($2,$3-1) n WHERE a.username=$1",
    )
    .bind(name)
    .bind(songs.start)
    .bind(songs.end)
    .bind(days)
    .execute(db)
    .await
    .unwrap();
}

fn songs(page: &Value) -> Vec<Uuid> {
    serde_json::from_value(page["shelves"]["results"].clone()).unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn two_accounts_share_a_mix_while_both_agree() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    for name in ["music", "private"] {
        let root = folder.path().join(name);
        std::fs::create_dir(&root).unwrap();
        let root = root.to_str().unwrap();
        service.cli(&["library", "add", name, "music", root]).await;
    }
    let ada = service.create_account("ada", false).await;
    let ben = service.create_account("ben", false).await;
    let eve = service.create_account("eve", false).await;
    for name in ["ada", "ben", "eve"] {
        service.cli(&["user", "grant", name, "music"]).await;
    }
    service.cli(&["user", "grant", "ben", "private"]).await;
    seed(&db).await;
    played(&db, "ada", 0..24, 2).await;
    played(&db, "ben", 18..60, 2).await;
    played(&db, "eve", 0..4, 2).await;
    let server = service.start("serve").await;
    let ada = Api::login(&service, &server, &ada).await;
    let ben = Api::login(&service, &server, &ben).await;
    let eve = Api::login(&service, &server, &eve).await;
    let route = "/v1/music/blends";
    let id_of = |state: &Value, name: &str| {
        state["people"]
            .as_array()
            .unwrap()
            .iter()
            .find(|person| person["name"] == name)
            .map(|person| person["id"].clone())
    };
    let state = ada.get(route).await;
    assert_eq!(state["blends"], json!([]));
    let asked = json!({"account_id": id_of(&state, "ben").unwrap()});
    let state = ada.request(Method::POST, route, Some(&asked), 200).await;
    assert_eq!(state["blends"][0]["state"], "asked");
    assert!(id_of(&state, "ben").is_none());
    let mix = state["blends"][0]["mix_id"].as_str().unwrap().to_owned();
    let pair = state["blends"][0]["id"].as_str().unwrap().to_owned();
    let page = format!("/v1/music/mixes/{mix}");
    let agree = format!("{route}/{pair}/agree");

    // One yes shows nothing, and only the other one can say the second.
    ada.request(Method::GET, &page, None, 404).await;
    ada.request(Method::POST, &agree, None, 404).await;
    eve.request(Method::POST, &agree, None, 404).await;
    assert_eq!(ben.get(route).await["blends"][0]["state"], "waiting");
    let state = ben.request(Method::POST, &agree, None, 200).await;
    assert_eq!(state["blends"][0]["state"], "agreed");
    eve.request(Method::GET, &page, None, 404).await;

    let hers = ada.get(&page).await;
    assert_eq!(hers["kind"], "blend");
    assert_eq!(hers["title_say"]["values"]["person"], "ben");
    let list = songs(&hers);
    // Three of each artist at most. The private library stays closed to her.
    let number = |id: &Uuid| -> usize {
        hers["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == json!(id))
            .and_then(|item| item["title"].as_str())
            .and_then(|title| title.strip_prefix("song-"))
            .and_then(|n| n.parse().ok())
            .unwrap()
    };
    let numbers: Vec<usize> = list.iter().map(number).collect();
    assert_eq!(numbers.len(), 27, "{numbers:?}");
    assert!(numbers.iter().all(|n| *n < 54));
    for artist in 0..9 {
        assert_eq!(numbers.iter().filter(|n| *n / 6 == artist).count(), 3);
    }
    // It begins with what both play, and each song says whose it is.
    assert!((18..24).contains(&numbers[0]), "{numbers:?}");
    for (id, n) in list.iter().zip(&numbers) {
        let code = match n {
            18..24 => "song_both_play",
            0..18 => "song_you_play",
            _ => "song_from_person",
        };
        assert_eq!(hers["reasons"][id.to_string()]["code"], code, "{n}");
    }
    assert_eq!(songs(&ada.get(&page).await), list);
    // Rights that change count at once: a library that opens to her and closes.
    let private = async || {
        let list = songs(&ada.get(&page).await);
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM entities e JOIN libraries l ON l.id=e.library_id
             WHERE l.name='private' AND e.id=ANY($1)",
        )
        .bind(list)
        .fetch_one(&db)
        .await
        .unwrap()
    };
    service.cli(&["user", "grant", "ada", "private"]).await;
    assert_eq!(private().await, 3);
    service.cli(&["user", "revoke", "ada", "private"]).await;
    assert_eq!(private().await, 0);
    let list = songs(&ada.get(&page).await);
    let queue = ada
        .get(&format!("/v1/music/queue?mix=made&mix_id={mix}"))
        .await;
    assert_eq!(queue, json!(list));
    let listed = ada.get("/v1/music/mixes").await;
    assert!(listed.as_array().unwrap().iter().any(|m| m["id"] == *mix));
    // New mixes leave the shared one as it is.
    ada.request(Method::POST, "/v1/music/mixes/refresh", None, 200)
        .await;
    assert_eq!(songs(&ada.get(&page).await), list);

    // Somebody with too few songs of their own is not shown.
    let state = eve.get(route).await;
    let asked = json!({"account_id": id_of(&state, "ben").unwrap()});
    let state = eve.request(Method::POST, route, Some(&asked), 200).await;
    let few = state["blends"][0].clone();
    // Asking back is a yes as well.
    let eve_id: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE username='eve'")
        .fetch_one(&db)
        .await
        .unwrap();
    ben.request(
        Method::POST,
        route,
        Some(&json!({"account_id": eve_id})),
        200,
    )
    .await;
    let listed = ben.get("/v1/music/mixes").await;
    let listed = listed.as_array().unwrap();
    assert!(listed.iter().any(|m| m["id"] == *mix));
    assert!(!listed.iter().any(|m| m["id"] == few["mix_id"]));

    // Either of the two ends it for both.
    ben.request(Method::DELETE, &format!("{route}/{pair}"), None, 200)
        .await;
    ada.request(Method::GET, &page, None, 404).await;
    let kept: i64 =
        sqlx::query_scalar("SELECT count(*) FROM lists WHERE origin='mix' AND mix_key=$1")
            .bind(&mix)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(kept, 0);
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_refreshing_playlist_keeps_its_songs_until_its_day() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    for name in ["music", "private"] {
        let root = folder.path().join(name);
        std::fs::create_dir(&root).unwrap();
        let root = root.to_str().unwrap();
        service.cli(&["library", "add", name, "music", root]).await;
    }
    let ada = service.create_account("ada", false).await;
    service.cli(&["user", "grant", "ada", "music"]).await;
    seed(&db).await;
    played(&db, "ada", 0..12, 2).await;
    played(&db, "ada", 12..24, 90).await;
    let server = service.start("serve").await;
    let ada = Api::login(&service, &server, &ada).await;
    let change = async |mut op: Value, status: u16| -> Value {
        op["op_id"] = json!(Uuid::now_v7());
        ada.request(Method::POST, "/v1/profile/playlists/ops", Some(&op), status)
            .await
    };
    let rules = |old: u8, new: u8, limit: u32| {
        json!({"limit": limit, "mix": {"days": [1, 2, 3, 4, 5, 6, 7],
            "shares": {"not_heard_lately": old, "never_played": new}}})
    };
    let mut wrong = rules(50, 50, 10);
    wrong["sort"] = json!("title");
    change(json!({"op":"create","name":"Mine","rules":wrong}), 400).await;
    let made = change(
        json!({"op":"create","name":"Mine","rules":rules(40, 60, 10)}),
        200,
    )
    .await;
    let list = made["id"].as_str().unwrap().to_owned();
    let shown = &made["entry"]["rules"]["mix"];
    assert_eq!(shown["shares"]["never_played"], 60, "{made}");
    // An older server on the same database refuses rules that it does not know.
    let beside: bool = sqlx::query_scalar(
        "SELECT NOT rules ? 'mix' AND mix ? 'days' FROM lists WHERE origin='saved' AND name='Mine'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(beside);
    let numbers = |ids: &[Uuid]| {
        let ids = ids.to_vec();
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, i32>(
                "SELECT substr(entity_key,6)::int FROM entities WHERE id=ANY($1) ORDER BY 1",
            )
            .bind(ids)
            .fetch_all(&db)
            .await
            .unwrap()
        }
    };
    let read = async || songs(&ada.get(&format!("/v1/browse?view=smart&list={list}")).await);
    let first = read().await;
    let drawn = numbers(&first).await;
    assert_eq!(drawn.len(), 10);
    assert_eq!(drawn.iter().filter(|n| (12..24).contains(*n)).count(), 4);
    assert_eq!(drawn.iter().filter(|n| (24..54).contains(*n)).count(), 6);
    // The songs stay, also after they were played.
    played(&db, "ada", 24..54, 0).await;
    assert_eq!(read().await, first);

    // On its day others come, and those of the last round rest.
    let turn = async || {
        sqlx::query("UPDATE lists SET until=now() WHERE origin='saved' AND round IS NOT NULL")
            .execute(&db)
            .await
            .unwrap();
    };
    sqlx::query(
        "DELETE FROM account_items WHERE position_unit IS NOT NULL AND entity_id IN
         (SELECT md5('song-'||n)::uuid FROM generate_series(24,53) n)",
    )
    .execute(&db)
    .await
    .unwrap();
    turn().await;
    let second = read().await;
    let set = |ids: &[Uuid]| ids.iter().copied().collect::<BTreeSet<_>>();
    assert_eq!(second.len(), 10);
    assert!(set(&second).is_disjoint(&set(&first)));

    // Other rules count at once. A song of the last round comes back only when
    // nothing else is left.
    change(
        json!({"op":"set_rules","id":list,"rules":rules(100, 0, 12)}),
        200,
    )
    .await;
    let third = read().await;
    let old = numbers(&third).await;
    assert_eq!(old, (12..24).collect::<Vec<_>>());
    server.stop().await;
}
