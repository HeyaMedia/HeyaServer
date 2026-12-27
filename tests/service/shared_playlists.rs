use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

const OPS: &str = "/v1/profile/playlists/ops";

/// One change of a playlist, and the playlist after it.
async fn change(api: &Api<'_>, mut op: Value, status: u16) -> Value {
    op["op_id"] = json!(Uuid::now_v7());
    api.request(Method::POST, OPS, Some(&op), status).await
}

async fn entry(api: &Api<'_>, id: &str) -> Value {
    let page = api.get("/v1/profile/changes").await;
    page["sections"]["playlists"]["entries"][id].clone()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn several_people_have_one_playlist() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    for name in ["music", "other"] {
        let path = root.path().join(name);
        super::play_audio::album(&path).await;
        let path = path.to_str().unwrap();
        service.cli(&["library", "add", name, "music", path]).await;
        service.cli(&["library", "scan", name]).await;
    }
    let songs = async |library: &str| -> Vec<Uuid> {
        sqlx::query_scalar(
            "SELECT e.id FROM entities e JOIN libraries l ON l.id=e.library_id
             WHERE l.name=$1 AND e.kind='track' ORDER BY e.id",
        )
        .bind(library)
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let (music, other) = (songs("music").await, songs("other").await);
    assert!(music.len() > 2 && other.len() > 1);
    let owner = service.create_account("owner", true).await;
    for name in ["music", "other"] {
        service.cli(&["user", "grant", "owner", name]).await;
    }
    let friend = service.account("friend", "music").await;
    let guest = service.account("guest", "music").await;
    let stranger = service.account("stranger", "music").await;
    let running = service.start("serve").await;
    let owner = Api::login(&service, &running, &owner).await;
    let friend = Api::login(&service, &running, &friend).await;
    let guest = Api::login(&service, &running, &guest).await;
    let stranger = Api::login(&service, &running, &stranger).await;

    let made = json!({"op":"create","name":"Party","items":[music[0], other[0]]});
    let made = change(&owner, made, 200).await;
    let id = made["id"].as_str().unwrap().to_owned();
    let people = format!("/v1/playlists/{id}/people");
    assert_eq!(made["entry"].get("shared"), None);
    friend.request(Method::GET, &people, None, 404).await;

    // The owner finds and adds people. Who takes no invitations is not found.
    let off = json!({"invitations":false});
    stranger
        .request(Method::PUT, "/v1/account/rooms", Some(&off), 200)
        .await;
    let found = owner.get(&format!("{people}/found")).await;
    let found = found["people"].as_array().unwrap();
    let names: Vec<_> = found.iter().map(|person| &person["name"]).collect();
    assert_eq!(names, ["friend", "guest"]);
    let of = |at: usize| format!("{people}/{}", found[at]["id"].as_str().unwrap());
    let (friends, guests) = (of(0), of(1));
    let changes = json!({"may_change":true});
    let listens = json!({"may_change":false});
    friend
        .request(Method::PUT, &friends, Some(&changes), 404)
        .await;
    let now = owner
        .request(Method::PUT, &friends, Some(&changes), 200)
        .await;
    assert_eq!(now["people"][0]["may_change"], true);
    owner
        .request(Method::PUT, &guests, Some(&listens), 200)
        .await;
    guest
        .request(Method::PUT, &guests, Some(&changes), 403)
        .await;
    let refused: String =
        sqlx::query_scalar("SELECT id::text FROM accounts WHERE username='stranger'")
            .fetch_one(&db)
            .await
            .unwrap();
    let refused = format!("{people}/{refused}");
    owner
        .request(Method::PUT, &refused, Some(&listens), 404)
        .await;

    // Each sees the songs of the own libraries and how many are missing.
    let seen = entry(&friend, &id).await;
    assert_eq!(seen["tracks"], json!([music[0]]));
    assert_eq!(seen["shared"]["hidden"], 1);
    assert_eq!(seen["shared"]["owner"]["name"], "owner");
    assert_eq!(seen["shared"]["mine"], false);
    assert_eq!(seen["shared"]["people"], 2);
    let page = format!("/v1/browse?view=playlist&group=songs&list={id}");
    assert_eq!(
        guest.get(&page).await["shelves"]["results"],
        json!([music[0]])
    );
    assert_eq!(stranger.get(&page).await["shelves"]["results"], json!([]));
    assert_eq!(entry(&stranger, &id).await, Value::Null);

    // A change reaches everybody, says who made it and keeps the hidden song.
    let before = guest.get("/v1/profile/changes").await["cursor"].clone();
    let add = json!({"op":"add","id":id,"items":[music[1]]});
    change(&guest, add.clone(), 403).await;
    change(&stranger, add.clone(), 404).await;
    change(&friend, add, 200).await;
    assert_ne!(guest.get("/v1/profile/changes").await["cursor"], before);
    let all = entry(&owner, &id).await;
    assert_eq!(all["count"], 3);
    assert_eq!(
        all["shared"]["added"],
        json!({music[1].to_string():"friend"})
    );
    let up = json!({"op":"move","id":id,"item":music[1],"before":music[0]});
    change(&friend, up, 200).await;
    let all = entry(&owner, &id).await;
    assert_eq!(all["tracks"][0], json!(music[1]));
    assert_eq!(all["count"], 3);
    assert_eq!(
        all["shared"]["added"],
        json!({music[1].to_string():"friend"})
    );

    // Two at once: both songs are there afterwards.
    let more = async |api: &Api<'_>, song: Uuid| {
        change(api, json!({"op":"add","id":id,"items":[song]}), 200).await
    };
    tokio::join!(more(&owner, other[1]), more(&friend, music[2]));
    assert_eq!(entry(&owner, &id).await["count"], 5);

    // The name is unique among those of the owner. The place is of each account.
    change(&owner, json!({"op":"create","name":"Quiet"}), 200).await;
    let taken = json!({"op":"rename","id":id,"name":"Quiet"});
    change(&friend, taken, 409).await;
    change(&friend, json!({"op":"rename","id":id,"name":"Dance"}), 200).await;
    change(&guest, json!({"op":"pin","id":id}), 200).await;
    assert_eq!(entry(&guest, &id).await["pinned"], 0);
    let all = entry(&owner, &id).await;
    assert_eq!((&all["name"], all.get("pinned")), (&json!("Dance"), None));

    // To delete it is to leave, except for the owner.
    let gone = async |api: &Api<'_>| {
        let revision = api.get("/v1/profile/playlists").await["revision"].clone();
        let op = json!({"op":"delete","id":id,"expected_revision":revision});
        change(api, op, 200).await
    };
    gone(&guest).await;
    assert_eq!(entry(&guest, &id).await, Value::Null);
    assert_eq!(entry(&owner, &id).await["shared"]["people"], 1);
    friend.request(Method::DELETE, &friends, None, 204).await;
    assert_eq!(guest.get(&page).await["shelves"]["results"], json!([]));
    let alone = entry(&owner, &id).await;
    assert_eq!((&alone["count"], alone.get("shared")), (&json!(5), None));
    owner
        .request(Method::PUT, &guests, Some(&changes), 200)
        .await;
    gone(&owner).await;
    assert_eq!(entry(&guest, &id).await, Value::Null);
}
