//! A shuffled playlist fills the queue with every one of its songs.

use std::collections::BTreeSet;

use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Api, Postgres, Profile, Service, catalog, endpoint, grant, rows, text};

async fn operation(alice: &Profile<'_>, section: &str, op: &str, mut fields: Value) -> Value {
    fields["op"] = json!(op);
    fields["op_id"] = json!(Uuid::now_v7());
    if section == "queue" {
        let state = alice.query("queue", &[("format", "operations")], 200).await;
        fields["expected_revision"] = state["revision"].clone();
    }
    let path = endpoint(&format!("{section}/ops"), &[]);
    alice
        .api
        .request(Method::POST, &path, Some(&fields), 200)
        .await
}

const OWNER: &str = "shuffle-owner";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "starts a PostgreSQL container"]
async fn a_shuffled_playlist_fills_the_queue() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let ids = catalog(&db, root.path()).await;
    let owner = service.account(OWNER, "music").await;
    grant(&service, OWNER, "second", true).await;
    let track = ids.id("music_track");
    sqlx::query(
        "WITH new AS (INSERT INTO entities (library_id,entity_key,parent_id,kind,title,sort_title,display_title)
             SELECT library_id,'shuffle-'||n,parent_id,kind,'Song '||n,'song '||n,'Song '||n
             FROM entities, generate_series(1,250) n WHERE id=$1 RETURNING id),
         tracks AS (INSERT INTO entity_specs(kind,disc_number,id) SELECT 'track',1,id FROM new),
         files AS (INSERT INTO library_files
                 (id,library_path_id,path,size_bytes,modified_at,class,content_stamp,library_id)
             SELECT uuidv7(),p.id,'song-'||n,100,now(),'primary','song-'||n,p.library_id
             FROM library_paths p JOIN entities e USING (library_id), generate_series(1,250) n
             WHERE e.id=$1 RETURNING id,library_id)
         INSERT INTO entity_files (entity_id,file_id,library_id)
             SELECT new.id,files.id,files.library_id
             FROM (SELECT id,row_number() OVER () n FROM new) new
             JOIN (SELECT *,row_number() OVER () n FROM files) files USING (n)",
    )
    .bind(track)
    .execute(&db)
    .await
    .unwrap();
    let songs: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM entities WHERE title LIKE 'Song %' ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(songs.len(), 250);
    let server = service.start("serve").await;
    let alice = Profile {
        api: Api::login(&service, &server, &owner).await,
    };
    let playlist = operation(&alice, "playlists", "create", json!({"items":songs})).await;
    let key = text(&playlist["id"]);

    let shuffled = |seed: u32, offset: u32| {
        format!(
            "/v1/browse?view=playlist&list={key}&sort=shuffle&seed={seed}&limit=100&offset={offset}"
        )
    };
    let first = alice.api.get(&shuffled(7, 0)).await;
    assert_eq!(first["next_offset"], 100);
    assert_eq!(
        first["shelves"],
        alice.api.get(&shuffled(7, 0)).await["shelves"]
    );
    assert_ne!(
        first["shelves"],
        alice.api.get(&shuffled(8, 0)).await["shelves"]
    );

    let start = &first["shelves"]["results"];
    operation(
            &alice,
            "queue",
            "replace",
            json!({"items":start,"index":0,"song_page":{
                "view":"playlist","group":"songs","list":key,"sort":"shuffle:7","limit":100,"offset":100}}),
        )
        .await;
    for size in [200, 250] {
        operation(
            &alice,
            "queue",
            "continue_queue",
            json!({"expected_current":start[0]}),
        )
        .await;
        let queue = alice.read("queue").await;
        assert_eq!(rows(&queue["entries"]["active"]["items"]).len(), size);
    }
    let queue = alice.read("queue").await;
    let active = &queue["entries"]["active"];
    assert_ne!(active["has_more_songs"], true);
    let queued: BTreeSet<Uuid> = serde_json::from_value(active["items"].clone()).unwrap();
    assert_eq!(queued, songs.into_iter().collect());
    smart_playlist(&alice).await;
    server.stop().await;
}

/// A smart playlist keeps its rules, and its songs follow the library.
async fn smart_playlist(alice: &Profile<'_>) {
    let rules =
        |to: u32| json!({"rules":[{"field":"plays","from":0,"to":to}],"sort":"title","limit":120});
    let made = operation(
        alice,
        "playlists",
        "create",
        json!({"name":"Unheard","rules":rules(0)}),
    )
    .await;
    let id = text(&made["id"]).to_owned();
    let songs = format!("/v1/browse?view=smart&list={id}&limit=100");
    let page = alice.api.get(&songs).await;
    assert_eq!(page["total"], 120);
    assert_eq!(page["next_offset"], 100);
    let entry = async || alice.read("playlists").await["entries"][&id].clone();
    assert_eq!(entry().await["rules"]["rules"], rules(0)["rules"]);

    // A rename keeps the rules, and new rules keep the name.
    operation(
        alice,
        "playlists",
        "rename",
        json!({"id":id,"name":"Fresh"}),
    )
    .await;
    let mut shorter = rules(3);
    shorter["limit"] = json!(5);
    operation(
        alice,
        "playlists",
        "set_rules",
        json!({"id":id,"rules":shorter}),
    )
    .await;
    let saved = entry().await;
    assert_eq!(saved["name"], "Fresh");
    assert_eq!(saved["rules"]["limit"], 5);
    assert_eq!(alice.api.get(&songs).await["total"], 5);

    let song = &page["shelves"]["results"][0];
    for fields in [
        json!({"op":"add","id":id,"items":[song]}),
        json!({"op":"create","name":"Both","items":[song],"rules":rules(0)}),
        json!({"op":"set_rules","id":id,"rules":{"rules":[{"field":"played"}]}}),
    ] {
        let mut fields = fields;
        fields["op_id"] = json!(Uuid::now_v7());
        let path = endpoint("playlists/ops", &[]);
        alice
            .api
            .request(Method::POST, &path, Some(&fields), 400)
            .await;
    }

    // The song that a rule names can leave the library.
    let gone = json!({"match":"any","rules":[{"field":"similar","id":Uuid::now_v7()}]});
    operation(
        alice,
        "playlists",
        "set_rules",
        json!({"id":id,"rules":gone}),
    )
    .await;
    assert_eq!(alice.api.get(&songs).await["total"], 0);
    let unknown = format!("/v1/browse?view=smart&list=playlist-{}", Uuid::now_v7());
    alice.api.request(Method::GET, &unknown, None, 404).await;
}
