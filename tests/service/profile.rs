use std::collections::BTreeMap;
use std::path::Path;

use reqwest::{Method, Url};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

#[path = "profile_edges.rs"]
mod edges;
#[path = "profile_live.rs"]
mod live;
#[path = "profile_ops.rs"]
pub(super) mod ops;
#[path = "profile_shuffle.rs"]
mod shuffle;
#[path = "profile_visibility.rs"]
mod visibility;

const BASE: &str = "/v1/profile";
const ALICE: &str = "alice-profile";

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}
fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

struct Media {
    ids: BTreeMap<&'static str, Uuid>,
}

impl Media {
    fn id(&self, key: &str) -> Uuid {
        self.ids[key]
    }
    fn song(&self, library: &str) -> String {
        let item = |kind| self.id(&format!("{library}_{kind}"));
        format!("{}/{}/{}", item("artist"), item("album"), item("track"))
    }
}

async fn catalog(db: &PgPool, workspace: &Path) -> Media {
    let mut ids = BTreeMap::new();
    let mut roots = BTreeMap::new();
    for (name, kind) in [
        ("video", "tv"),
        ("music", "music"),
        ("second", "music"),
        ("reading", "books"),
        ("spoken", "audiobooks"),
    ] {
        let id: Uuid =
            sqlx::query_scalar("INSERT INTO libraries(name,kind) VALUES($1,$2) RETURNING id")
                .bind(name)
                .bind(kind)
                .fetch_one(db)
                .await
                .unwrap();
        let root = workspace.join(name);
        std::fs::create_dir(&root).unwrap();
        let path: Uuid = sqlx::query_scalar(
            "INSERT INTO library_paths(library_id,path) VALUES($1,$2) RETURNING id",
        )
        .bind(id)
        .bind(root.to_str().unwrap())
        .fetch_one(db)
        .await
        .unwrap();
        ids.insert(name, id);
        roots.insert(name, path);
    }
    for (name, library, kind, parent) in [
        ("music_artist", "music", "artist", None),
        ("music_album", "music", "album", Some("music_artist")),
        ("music_track", "music", "track", Some("music_album")),
        ("second_artist", "second", "artist", None),
        ("second_album", "second", "album", Some("second_artist")),
        ("second_track", "second", "track", Some("second_album")),
        ("series", "video", "series", None),
        ("season", "video", "season", Some("series")),
        ("episode", "video", "episode", Some("season")),
        ("movie", "video", "movie", None),
        ("book", "reading", "book", None),
        ("audiobook", "spoken", "audiobook", None),
        ("other_book", "spoken", "audiobook", None),
    ] {
        let parent = parent.map(|key| ids[key]);
        let id: Uuid = sqlx::query_scalar("INSERT INTO entities(library_id,entity_key,kind,parent_id,title,sort_title,display_title) VALUES($1,$2,$3,$4,$2,$2,$2) RETURNING id")
            .bind(ids[library]).bind(name).bind(kind).bind(parent).fetch_one(db).await.unwrap();
        match kind {
            "series" => {
                sqlx::query("INSERT INTO entity_specs(kind,anime,id) VALUES('series',false,$1)")
                    .bind(id)
                    .execute(db)
                    .await
                    .unwrap()
            }
            "season" => {
                sqlx::query("INSERT INTO entity_specs(kind,id,season_number) VALUES('season',$1,1)")
                    .bind(id)
                    .execute(db)
                    .await
                    .unwrap()
            }
            "episode" => sqlx::query(
                "INSERT INTO entity_specs(kind,id,episode_number) VALUES('episode',$1,1)",
            )
            .bind(id)
            .execute(db)
            .await
            .unwrap(),
            "artist" => sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',$1)")
                .bind(id)
                .execute(db)
                .await
                .unwrap(),
            "album" => sqlx::query(
                "INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',$1,$2)",
            )
            .bind(id)
            .bind(parent)
            .execute(db)
            .await
            .unwrap(),
            "track" => sqlx::query(
                "INSERT INTO entity_specs(kind,disc_number,id,track_number) VALUES('track',1,$1,1)",
            )
            .bind(id)
            .execute(db)
            .await
            .unwrap(),
            _ => {
                ids.insert(name, id);
                continue;
            }
        };
        ids.insert(name, id);
    }
    let chapter = Uuid::new_v4();
    sqlx::query("INSERT INTO library_files(id,library_path_id,path,size_bytes,modified_at,class,content_stamp,library_id,status,probed_at,duration_ms) SELECT $1,id,'chapter.mp3',100,now(),'primary','synthetic',library_id,'ok',now(),60000 FROM library_paths WHERE id=$2")
        .bind(chapter).bind(roots["spoken"]).execute(db).await.unwrap();
    sqlx::query("INSERT INTO entity_files(entity_id,file_id,part_number,library_id) SELECT id,$2,1,library_id FROM entities WHERE id=$1")
        .bind(ids["audiobook"])
        .bind(chapter)
        .execute(db)
        .await
        .unwrap();
    let segment: Uuid = sqlx::query_scalar("INSERT INTO segments(owner,id,ordinal,source,file_id,kind,title,start_ms,end_ms) VALUES('file',uuidv7(),0,'local',$1,'audiobook_chapter','Chapter one',0,60000) RETURNING id")
        .bind(chapter).fetch_one(db).await.unwrap();
    ids.insert("chapter_file", chapter);
    ids.insert("chapter", segment);
    Media { ids }
}

fn endpoint(section: &str, query: &[(&str, &str)]) -> String {
    let url = Url::parse_with_params(&format!("http://127.0.0.1{BASE}/{section}"), query).unwrap();
    let mut path = url.path().to_owned();
    if let Some(q) = url.query().filter(|q| !q.is_empty()) {
        path.push('?');
        path.push_str(q);
    }
    path
}

struct Profile<'a> {
    api: Api<'a>,
}

impl Profile<'_> {
    async fn read(&self, section: &str) -> Value {
        self.query(section, &[], 200).await
    }
    async fn query(&self, section: &str, query: &[(&str, &str)], code: u16) -> Value {
        self.api
            .request(Method::GET, &endpoint(section, query), None, code)
            .await
    }
    async fn entries(&self, section: &str) -> Value {
        self.read(section).await["entries"].take()
    }
    async fn patch(
        &self,
        section: &str,
        revision: &str,
        set: Value,
        remove: &[&str],
        code: u16,
    ) -> Value {
        self.api
            .request(
                Method::PATCH,
                &endpoint(section, &[]),
                Some(&json!({"revision":revision,"set":set,"remove":remove})),
                code,
            )
            .await
    }
    async fn change(&self, section: &str, revision: &str, set: Value, code: u16) -> Value {
        self.patch(section, revision, set, &[], code).await
    }
    async fn revision(&self) -> String {
        text(&self.read("preferences").await["revision"]).to_owned()
    }
    async fn create(&self, section: &str, set: Value) {
        let initial = self.read(section).await;
        assert_eq!(initial["entries"], json!({}));
        let revision = text(&initial["revision"]);
        assert_eq!(
            self.change(section, revision, set.clone(), 200).await,
            json!({"revision":(revision.parse::<i64>().unwrap() + 1).to_string()})
        );
        // The server adds the place in the queue's song.
        let mut expected = set;
        if section == "queue" {
            expected["active"]["position_ms"] = json!(0);
        }
        assert_eq!(self.entries(section).await, expected);
    }
    async fn progress(&self, item: Uuid, ms: i64, finished: bool) {
        self.api
            .request(
                Method::PUT,
                &format!("/v1/items/{item}/progress"),
                Some(&json!({"position":ms,"unit":"ms","finished":finished})),
                204,
            )
            .await;
    }
}

async fn grant(service: &Service, user: &str, library: &str, visible: bool) {
    service
        .cli(&[
            "user",
            if visible { "grant" } else { "revoke" },
            user,
            library,
        ])
        .await;
}

async fn preferences(alice: &Profile<'_>, device: &Profile<'_>, bob: &Profile<'_>) {
    assert_eq!(
        alice.read("preferences").await,
        json!({"revision":"0","entries":{},"next":null})
    );
    alice.create("preferences", json!({"ambient":false,"homeRows":[{"id":"movies","shown":true}],"accent":"blue","surface":"midnight","reduceTransparency":true,"corners":"square","motion":"reduced"})).await;
    device
        .change("preferences", "1", json!({"surface":"unknown"}), 400)
        .await;
    assert_eq!(
        device.entries("preferences").await,
        alice.entries("preferences").await
    );
    assert_eq!(bob.entries("preferences").await, json!({}));
    assert_eq!(
        device
            .change("preferences", "0", json!({"ambient":true}), 409)
            .await,
        json!({"code":"conflict"})
    );
    device
        .change("preferences", "1", json!({"token":"synthetic-token"}), 400)
        .await;
    device
        .change(
            "preferences",
            "1",
            json!({"homeRows":[{"id":"movies","shown":true,"extra":true}]}),
            400,
        )
        .await;
    let first = json!({"revision":"1","set":{"textScale":1.15}});
    let second = json!({"revision":"1","set":{"compactGrid":true}});
    // Each writer starts from the same revision. Look at the status before decoding.
    let url = "/v1/profile/preferences";
    let (a, b) = tokio::join!(
        alice.api.send_status(Method::PATCH, url, Some(&first)),
        device.api.send_status(Method::PATCH, url, Some(&second))
    );
    let mut status = [a, b];
    status.sort_unstable();
    assert_eq!(status, [200, 409]);
    assert_eq!(alice.read("preferences").await["revision"], "2");
    assert_eq!(
        alice
            .change("preferences", "2", json!({"ambient":false}), 200)
            .await,
        json!({"revision":"2"})
    );
    assert_eq!(
        alice
            .patch("preferences", "2", json!({}), &["ambient"], 200)
            .await,
        json!({"revision":"3"})
    );
    assert!(device.entries("preferences").await.get("ambient").is_none());
    bob.create("preferences", json!({"ambient":true})).await;
}

async fn saved(alice: &Profile<'_>, device: &Profile<'_>, bob: &Profile<'_>, media: &Media) {
    let movie = media.id("movie").to_string();
    let book = media.id("book").to_string();
    let saved = json!({movie.clone():true,book:true});
    alice.create("saved", saved.clone()).await;
    bob.change(
        "saved",
        &bob.revision().await,
        json!({movie.clone():true}),
        404,
    )
    .await;
    alice
        .change("saved", "1", json!({"fixture-movie":true}), 400)
        .await;
    let mut page = alice.query("saved", &[("limit", "1")], 200).await;
    assert_eq!(page["entries"].as_object().unwrap().len(), 1);
    let next = text(&page["next"]).to_owned();
    assert!(!media.ids.values().any(|id| id.to_string() == next));
    let revision = text(&page["revision"]).to_owned();
    let mut tail = device
        .query(
            "saved",
            &[("after", &next), ("revision", &revision), ("limit", "1")],
            200,
        )
        .await;
    assert!(tail["next"].is_null());
    page["entries"]
        .as_object_mut()
        .unwrap()
        .append(tail["entries"].as_object_mut().unwrap());
    assert_eq!(page["entries"], saved);
    alice
        .patch("saved", &revision, json!({}), &[&movie], 200)
        .await;
    device
        .query("saved", &[("after", &next), ("revision", &revision)], 409)
        .await;
    device.query("saved", &[("after", &next)], 400).await;
}

const WEEKEND: &str = "list-96cb8c0f-f9cc-47c6-8554-01e164e06524";

async fn named_lists(
    service: &Service,
    alice: &Profile<'_>,
    device: &Profile<'_>,
    bob: &Profile<'_>,
    ids: &Media,
) {
    let [movie, book, audio] = ["movie", "book", "audiobook"].map(|key| ids.id(key));
    let key = WEEKEND;
    let temporary = format!("list-{}", Uuid::new_v4());
    let weekend = json!({key:{"name":"Weekend","items":[movie,book,audio]}});
    let base = text(&alice.read("saved").await["revision"])
        .parse::<u64>()
        .unwrap();
    let revision = |step: u64| (base + step).to_string();
    assert_eq!(
        alice.read("lists").await,
        json!({"revision":revision(0),"entries":{},"next":null})
    );
    alice.create("lists", weekend.clone()).await;
    assert_eq!(device.entries("lists").await, weekend);
    assert_eq!(bob.entries("lists").await, json!({}));
    bob.change("lists", &bob.revision().await, weekend.clone(), 404)
        .await;
    bob.create(
        "lists",
        json!({format!("list-{}", Uuid::new_v4()):{"name":"Artists","items":[ids.id("music_artist")]}}),
    )
    .await;
    for invalid in [
        json!({"bad key":weekend[key]}),
        json!({key:{"name":"","items":[]}}),
        json!({key:{"name":"Too many","items":vec![movie;501]}}),
        json!({key:{"name":"Composite","items":[ids.song("music")]}}),
    ] {
        alice.change("lists", &revision(1), invalid, 400).await;
    }
    alice
        .change(
            "lists",
            &revision(1),
            json!({key:{"name":"Song","items":[ids.id("music_track")]}}),
            404,
        )
        .await;
    assert_eq!(alice.entries("lists").await, weekend);
    grant(service, ALICE, "reading", false).await;
    assert_eq!(
        device.entries("lists").await,
        json!({key:{"name":"Weekend","items":[movie,audio]}})
    );
    let changed = json!({key:{"name":"Next weekend","items":[audio,movie]}});
    assert_eq!(
        device
            .change("lists", &revision(1), changed.clone(), 200)
            .await,
        json!({"revision":revision(2)})
    );
    alice.change("lists", &revision(1), weekend, 409).await;
    assert_eq!(alice.entries("lists").await, changed);
    grant(service, ALICE, "reading", true).await;
    assert_eq!(
        device.entries("lists").await,
        json!({key:{"name":"Next weekend","items":[audio,book,movie]}})
    );
    assert_eq!(
        alice
            .change(
                "lists",
                &revision(2),
                json!({(&temporary):{"name":"Temporary","items":[]}}),
                200
            )
            .await,
        json!({"revision":revision(3)})
    );
    assert_eq!(
        alice
            .patch("lists", &revision(3), json!({}), &[&temporary], 200)
            .await,
        json!({"revision":revision(4)})
    );
}

async fn reading_and_music(
    service: &Service,
    db: &PgPool,
    alice: &Profile<'_>,
    device: &Profile<'_>,
    bob: &Profile<'_>,
    ids: &Media,
) {
    let song = ids.id("music_track").to_string();
    let outside = ids.id("second_track").to_string();
    let mix = format!("playlist-{}", Uuid::new_v4());
    let revision = alice.revision().await;
    let forged = format!(
        "{}/{}/{}",
        ids.id("music_artist"),
        ids.id("music_album"),
        ids.id("second_track")
    );
    alice
        .change(
            "loved",
            &revision,
            json!({ids.song("music"):true,forged.clone():true}),
            404,
        )
        .await;
    assert_eq!(alice.read("loved").await["revision"], revision);
    assert_eq!(alice.entries("loved").await, json!({}));
    alice.create("loved", json!({song.clone():true})).await;
    alice.create("reactions", json!({song.clone():-1})).await;
    alice
        .change("reactions", "1", json!({song.clone():0}), 400)
        .await;
    assert_eq!(bob.entries("loved").await, json!({}));
    assert_eq!(bob.entries("reactions").await, json!({}));
    alice
        .change(
            "playlists",
            &alice.revision().await,
            json!({(&mix):{"name":"Mix","tracks":[outside]}}),
            404,
        )
        .await;
    let chapter = ids.id("chapter");
    let audiobook = ids.id("audiobook");
    let book = ids.id("book").to_string();
    let episode = ids.id("episode");
    let key = format!("{chapter}@12");
    let mut bookmark =
        json!({"parent":ids.id("other_book"),"item":chapter,"title":"Chapter one","at":12});
    alice
        .change(
            "audio_bookmarks",
            &alice.revision().await,
            json!({key.clone():bookmark}),
            404,
        )
        .await;
    bookmark["parent"] = json!(audiobook);
    alice.create("audio_bookmarks", json!({key:bookmark})).await;
    alice
        .create(
            "book_bookmarks",
            json!({book:[{"at":3.25,"label":"Chapter 4"}]}),
        )
        .await;

    grant(service, ALICE, "second", true).await;
    let revision = alice.revision().await;
    alice
        .change("loved", &revision, json!({forged:true}), 404)
        .await;
    alice
        .change("loved", &revision, json!({outside.clone():true}), 200)
        .await;
    alice
        .create(
            "playlists",
            json!({(&mix):{"name":"Mix","tracks":[song,outside]}}),
        )
        .await;
    alice
        .create(
            "queue",
            json!({"active":{"items":[outside,song,episode,chapter],"index":1}}),
        )
        .await;
    alice
        .change(
            "queue",
            &alice.revision().await,
            json!({"active":{"items":[song],"index":1}}),
            400,
        )
        .await;
    let invalid = format!("{}/{}", ids.id("movie"), ids.id("episode"));
    alice
        .change(
            "queue",
            &alice.revision().await,
            json!({"active":{"items":[invalid],"index":0}}),
            404,
        )
        .await;
    for (key, ms, finished) in [
        ("music_track", 2500, false),
        ("second_track", 1000, true),
        ("movie", 2500, false),
        ("audiobook", 0, false),
    ] {
        alice.progress(ids.id(key), ms, finished).await;
    }
    // A track cursor alone is not a counted listen. Give the synthetic
    // tracks the playback timestamps a delivered stream would have earned.
    let head = device.read("history").await;
    assert_eq!(rows(&head["entries"]).len(), 1);
    assert_eq!(head["entries"][0]["id"], audiobook.to_string());
    assert_eq!(head["entries"][0]["position"], 0);
    for key in ["music_track", "second_track"] {
        sqlx::query("UPDATE account_items SET play_count=1,last_played_at=clock_timestamp() WHERE position_unit IS NOT NULL AND entity_id=$1")
            .bind(ids.id(key)).execute(db).await.unwrap();
    }
    let recent = device.query("history", &[("limit", "1")], 200).await;
    assert_eq!(
        recent["entries"][0]["id"],
        ids.id("second_track").to_string()
    );
    assert_eq!(recent["entries"][0]["finished"], true);
    let history = device
        .query(
            "history",
            &[("before", text(&recent["next"])), ("limit", "2")],
            200,
        )
        .await;
    assert!(history["next"].is_null());
    assert_eq!(history["entries"][1]["id"], audiobook.to_string());
    assert_eq!(
        history["entries"][0]["id"],
        ids.id("music_track").to_string()
    );
    assert!(rows(&bob.read("history").await["entries"]).is_empty());
    grant(service, ALICE, "second", false).await;
    assert_eq!(device.entries("loved").await, json!({song.clone():true}));
    assert_eq!(
        device.entries("playlists").await,
        json!({(&mix):{"name":"Mix","tracks":[song]}})
    );
    assert_eq!(
        device.entries("queue").await,
        json!({"active":{"items":[song,episode,chapter],"index":0,"position_ms":0}})
    );
    let history = device.read("history").await;
    assert_eq!(
        rows(&history["entries"])
            .iter()
            .map(|row| row["id"].clone())
            .collect::<Vec<_>>(),
        [json!(ids.id("music_track")), json!(audiobook)]
    );
    device
        .change(
            "playlists",
            &device.revision().await,
            json!({(&mix):{"name":"Renamed","tracks":[song]}}),
            200,
        )
        .await;
    grant(service, ALICE, "second", true).await;
    assert_eq!(
        alice.entries("playlists").await,
        json!({(&mix):{"name":"Renamed","tracks":[song,outside]}})
    );
    grant(service, ALICE, "spoken", false).await;
    assert_eq!(device.entries("audio_bookmarks").await, json!({}));
    assert!(
        !device
            .entries("queue")
            .await
            .to_string()
            .contains(&chapter.to_string())
    );
    grant(service, ALICE, "spoken", true).await;
    sqlx::query("UPDATE library_files SET status='missing' WHERE id=$1")
        .bind(ids.id("chapter_file"))
        .execute(db)
        .await
        .unwrap();
    assert_eq!(device.entries("audio_bookmarks").await, json!({}));
    assert!(
        !device
            .entries("queue")
            .await
            .to_string()
            .contains(&chapter.to_string())
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn profile_sections_revisions_and_device_visibility() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let workspace = tempfile::tempdir().unwrap();
    let ids = catalog(&db, workspace.path()).await;
    let credentials = service.account(ALICE, "video").await;
    let other = service.account("bob-profile", "music").await;
    for library in ["music", "reading", "spoken"] {
        grant(&service, ALICE, library, true).await;
    }
    let server = service.start("serve").await;
    let guest = Profile {
        api: Api::public(&service, &server),
    };
    guest.query("saved", &[], 401).await;
    guest.query("history", &[], 401).await;
    let alice = Profile {
        api: Api::login(&service, &server, &credentials).await,
    };
    let mut named = credentials.clone();
    named["client_name"] = json!("A device with an arbitrary name");
    let device = Profile {
        api: Api::login(&service, &server, &named).await,
    };
    let bob = Profile {
        api: Api::login(&service, &server, &other).await,
    };
    preferences(&alice, &device, &bob).await;
    saved(&alice, &device, &bob, &ids).await;
    named_lists(&service, &alice, &device, &bob, &ids).await;
    reading_and_music(&service, &db, &alice, &device, &bob, &ids).await;
    alice
        .api
        .request(Method::DELETE, "/v1/sessions/current", None, 204)
        .await;
    alice.query("preferences", &[], 401).await;
    assert_eq!(
        device.entries("reactions").await,
        json!({ids.id("music_track").to_string():-1})
    );
    server.stop().await;
    let server = service.start("serve").await;
    let updated = Profile {
        api: Api::login(&service, &server, &credentials).await,
    };
    assert_eq!(
        updated.entries("reactions").await,
        json!({ids.id("music_track").to_string():-1})
    );
    assert_eq!(
        updated.entries("book_bookmarks").await,
        json!({ids.id("book").to_string():[{"at":3.25,"label":"Chapter 4"}]})
    );
    assert_eq!(
        updated.entries("lists").await,
        json!({WEEKEND:{"name":"Next weekend","items":[ids.id("audiobook"),ids.id("book"),ids.id("movie")]}})
    );
    server.stop().await;
}
