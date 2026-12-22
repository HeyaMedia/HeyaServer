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
         tracks AS (INSERT INTO music_tracks (id) SELECT id FROM new),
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
    server.stop().await;
}
