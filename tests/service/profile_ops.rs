use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::collections::BTreeSet;

use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Api, Media, Postgres, Profile, Service, catalog, endpoint, grant, rows, text};

const OWNER: &str = "operation-owner";

fn without_clock(mut body: Value) -> Value {
    let time = body
        .as_object_mut()
        .unwrap()
        .remove("server_time")
        .expect("server time");
    chrono::DateTime::parse_from_rfc3339(text(&time)).expect("time with timezone");
    body
}

fn operation(op: &str, mut fields: Value) -> Value {
    fields["op"] = json!(op);
    fields["op_id"] = json!(Uuid::now_v7());
    fields
}

impl Profile<'_> {
    async fn operation(&self, section: &str, op: &str, fields: Value, code: u16) -> Value {
        self.send_op(section, &operation(op, fields), code).await
    }

    async fn send_op(&self, section: &str, body: &Value, code: u16) -> Value {
        without_clock(
            self.api
                .request(
                    Method::POST,
                    &endpoint(&format!("{section}/ops"), &[]),
                    Some(body),
                    code,
                )
                .await,
        )
    }

    pub(super) async fn feed(&self, cursor: Option<&Value>, code: u16) -> Value {
        let query = cursor.map(|cursor| [("since", text(cursor))]);
        without_clock(
            self.query(
                "changes",
                query.as_ref().map(|query| &query[..]).unwrap_or_default(),
                code,
            )
            .await,
        )
    }

    async fn ops(&self, section: &str) -> Value {
        self.query(section, &[("format", "operations")], 200).await
    }

    async fn queue(&self, op: &str, fields: Value, code: u16) -> Value {
        self.operation("queue", op, fields, code).await
    }

    pub(super) async fn replace(
        &self,
        items: &[Uuid],
        index: usize,
        purpose: Option<&str>,
    ) -> Value {
        let revision = self.ops("queue").await["revision"].take();
        let mut fields = json!({"items":items,"index":index,"expected_revision":revision});
        if let Some(purpose) = purpose {
            fields["purpose"] = json!(purpose);
        }
        self.queue("replace", fields, 200).await
    }
}

fn active(state: &Value) -> &Value {
    &state["state"]["entries"]["active"]
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

async fn lists(
    service: &Service,
    alice: &Profile<'_>,
    device: &Profile<'_>,
    bob: &Profile<'_>,
    ids: &Media,
    cursor: &Value,
) -> String {
    let [movie, book, series] = ["movie", "book", "series"].map(|key| ids.id(key));
    let input = operation(
        "create",
        json!({"name":"  Weekend  ","items":[movie,movie]}),
    );
    alice
        .api
        .request(Method::POST, "/v1/profile/lists/ops", Some(&input), 200)
        .await;
    let result = device.send_op("lists", &input, 200).await;
    let key = text(&result["id"]).to_owned();
    assert_eq!(result["applied_revision"], "1");
    assert_eq!(
        result["entry"],
        json!({"name":"Weekend","items":[movie],"count":1})
    );
    assert_eq!(
        result["state"]["entries"],
        json!({key.clone():result["entry"]})
    );
    let mut changed = input.clone();
    changed["name"] = json!("Other");
    let repeated = device.send_op("lists", &changed, 200).await;
    assert_eq!(repeated["id"], key);
    assert_eq!(repeated["entry"], result["entry"]);
    assert_eq!(repeated["unchanged"], true);
    assert!(
        bob.feed(Some(cursor), 200).await["sections"]["lists"]["entries"]
            .get(&key)
            .is_none()
    );
    // The operation ID is also the list's globally unique ID. Reusing an
    // ID owned by a different account must not reveal or overwrite its list.
    bob.send_op("lists", &changed, 404).await;
    assert!(bob.ops("lists").await["entries"].get(&key).is_none());
    let other = bob
        .operation(
            "lists",
            "create",
            json!({"name":"Other","items":[movie]}),
            200,
        )
        .await;
    assert_ne!(other["id"], key);
    assert_eq!(other["entry"]["name"], "Other");
    assert_eq!(alice.ops("lists").await["entries"][&key]["name"], "Weekend");
    let oversize = "x".repeat(81);
    for name in [" My LiSt ", &oversize, "a\x01b", "  "] {
        assert_eq!(
            alice
                .operation("lists", "create", json!({"name":name}), 400)
                .await["code"],
            "invalid_name"
        );
    }
    assert_eq!(
        device
            .operation("lists", "create", json!({"name":"WEEKEND"}), 409)
            .await["code"],
        "name_taken"
    );
    let (a, b) = tokio::join!(
        alice.operation("lists", "add", json!({"id":key,"items":[book]}), 200),
        device.operation("lists", "add", json!({"id":key,"items":[series]}), 200)
    );
    assert_eq!(
        BTreeSet::from([text(&a["applied_revision"]), text(&b["applied_revision"])]),
        BTreeSet::from(["2", "3"])
    );
    let changed = alice.feed(Some(cursor), 200).await;
    assert_ne!(&changed["cursor"], cursor);
    assert_eq!(changed["sections"]["lists"]["entries"][&key]["count"], 3);
    assert_eq!(
        rows(&changed["sections"]["lists"]["entries"][&key]["items"])
            .iter()
            .map(text)
            .collect::<BTreeSet<_>>(),
        [movie, book, series]
            .iter()
            .map(Uuid::to_string)
            .collect::<Vec<_>>()
            .iter()
            .map(String::as_str)
            .collect()
    );
    assert_eq!(changed["sections"]["lists"]["revision"], "3");
    let removed = device
        .operation("lists", "remove", json!({"id":key,"items":[series]}), 200)
        .await;
    assert_eq!(removed["unchanged"], false);
    assert_eq!(
        alice
            .operation("lists", "remove", json!({"id":key,"item":series}), 200)
            .await["unchanged"],
        true
    );
    let conflict = alice
        .operation(
            "lists",
            "move",
            json!({"id":key,"item":movie,"before":series}),
            409,
        )
        .await;
    assert_eq!(conflict["reason"], "target_changed");
    assert_eq!(conflict["entry"]["items"], json!([movie, book]));
    assert_eq!(conflict["state"]["revision"], "4");
    let strict = alice
        .operation(
            "lists",
            "delete",
            json!({"id":key,"expected_revision":"3"}),
            409,
        )
        .await;
    assert_eq!(strict["reason"], "revision_changed");
    assert_eq!(strict["entry"], conflict["entry"]);
    assert_eq!(
        alice
            .operation("lists", "delete", json!({"id":key}), 400)
            .await["code"],
        "invalid_input"
    );
    let reorder = alice
        .operation(
            "lists",
            "move",
            json!({"id":key,"item":book,"before":movie}),
            200,
        )
        .await;
    assert_eq!(reorder["entry"]["items"], json!([book, movie]));
    grant(service, OWNER, "reading", false).await;
    let filtered = device.feed(Some(&changed["cursor"]), 200).await;
    assert_eq!(
        filtered["sections"]["lists"]["entries"][&key]["items"],
        json!([movie])
    );
    assert_eq!(
        device.ops("lists").await["entries"][&key],
        json!({"name":"Weekend","items":[movie],"count":1})
    );
    grant(service, OWNER, "reading", true).await;
    assert_eq!(
        device.ops("lists").await["entries"][&key]["items"],
        json!([book, movie])
    );
    key
}

async fn playlists(alice: &Profile<'_>, device: &Profile<'_>, ids: &Media) -> String {
    let track = ids.id("music_track");
    let outside = ids.id("second_track");
    let song = ids.song("music");
    assert_eq!(
        alice
            .operation("playlists", "create", json!({"name":" Loved Songs "}), 400)
            .await["code"],
        "invalid_name"
    );
    let playlist = alice
        .operation(
            "playlists",
            "create",
            json!({"items":[song,track,outside]}),
            200,
        )
        .await;
    assert_eq!(
        playlist["entry"],
        json!({"name":"New playlist 1","tracks":[track,outside],"count":2})
    );
    let key = text(&playlist["id"]).to_owned();
    // The page opens with the ID the profile gave, prefix included.
    assert!(key.starts_with("playlist-"));
    assert_eq!(
        alice
            .api
            .get(&format!("/v1/browse?view=playlist&list={key}"))
            .await["shelves"]["results"],
        json!([track, outside])
    );
    assert_eq!(
        alice
            .operation(
                "playlists",
                "rename",
                json!({"id":key,"name":" Evening "}),
                200
            )
            .await["entry"]["name"],
        "Evening"
    );
    let legacy_id = format!("playlist-{}", Uuid::new_v4());
    let legacy = json!({(&legacy_id):{"name":"Legacy aliases","tracks":[song,outside,track]}});
    let before = device.ops("playlists").await;
    let changed = device
        .change("playlists", text(&before["revision"]), legacy, 200)
        .await;
    assert_ne!(changed["revision"], before["revision"]);
    assert_eq!(
        alice
            .api
            .get(&format!("/v1/browse?view=playlist&list={legacy_id}"))
            .await["shelves"]["results"],
        json!([track, outside])
    );
    let deleted = device
        .operation(
            "playlists",
            "delete",
            json!({"id":legacy_id,"expected_revision":changed["revision"]}),
            200,
        )
        .await;
    assert!(deleted["entry"].is_null() && deleted["state"]["entries"].get(&legacy_id).is_none());
    let loved_change = alice
        .change(
            "loved",
            text(&deleted["applied_revision"]),
            json!({song.clone():true,track.to_string():true,outside.to_string():true}),
            200,
        )
        .await;
    assert_ne!(loved_change["revision"], deleted["applied_revision"]);
    // Composite aliases and bare track IDs collapse to one canonical entry.
    assert_eq!(
        device.entries("loved").await,
        json!({track.to_string():true,outside.to_string():true})
    );
    let loved = alice
        .query("loved", &[("format", "operations"), ("limit", "1")], 200)
        .await;
    assert_eq!(loved["count"], 2);
    assert_eq!(rows(&loved["order"]).len(), 1);
    let tail = device
        .query(
            "loved",
            &[
                ("format", "operations"),
                ("after", text(&loved["next"])),
                ("revision", text(&loved["revision"])),
                ("limit", "1"),
            ],
            200,
        )
        .await;
    assert!(tail["next"].is_null());
    let order: Vec<_> = rows(&loved["order"])
        .iter()
        .chain(rows(&tail["order"]))
        .cloned()
        .collect();
    assert_eq!(
        order.iter().map(text).collect::<BTreeSet<_>>(),
        BTreeSet::from([track.to_string(), outside.to_string()])
            .iter()
            .map(String::as_str)
            .collect()
    );
    assert_eq!(
        alice.api.get("/v1/browse?view=playlist&list=loved").await["shelves"]["results"],
        json!(order)
    );
    let loved = alice
        .operation("loved", "remove", json!({"item":track}), 200)
        .await;
    assert_eq!(loved["state"]["entries"], json!({outside.to_string():true}));
    assert_eq!(loved["state"]["count"], 1);
    assert_eq!(
        alice
            .operation("loved", "add", json!({"items":[track,song]}), 200)
            .await["state"]["count"],
        2
    );
    // Several at once. One that is not in the list is passed over.
    let absent = Uuid::now_v7();
    let loved = alice
        .operation("loved", "remove", json!({"items":[track,absent]}), 200)
        .await;
    assert_eq!(loved["state"]["entries"], json!({outside.to_string():true}));
    assert_eq!(
        alice
            .operation("loved", "remove", json!({"items":[track,absent]}), 200)
            .await["unchanged"],
        true
    );
    for (section, fields) in [
        ("loved", json!({})),
        ("loved", json!({"items":[]})),
        ("loved", json!({"item":track,"items":[track]})),
        ("queue", json!({"items":[track]})),
    ] {
        alice.operation(section, "remove", fields, 400).await;
    }
    alice
        .operation("loved", "add", json!({"items":[track,song]}), 200)
        .await;
    key
}

async fn editing_queue(alice: &Profile<'_>, device: &Profile<'_>, ids: &Media) {
    let [track, outside, movie, episode] =
        ["music_track", "second_track", "movie", "episode"].map(|key| ids.id(key));
    let first = alice
        .queue(
            "insert_next",
            json!({"items":[track],"expected_current":null}),
            200,
        )
        .await;
    assert_eq!(active(&first)["index"], 0);
    let appended = device
        .queue("append", json!({"items":[outside,track,movie]}), 200)
        .await;
    assert_eq!(active(&appended)["items"], json!([track, outside, movie]));
    let moved = alice
        .queue("move", json!({"item":movie,"before":outside}), 200)
        .await;
    assert_eq!(active(&moved)["items"], json!([track, movie, outside]));
    let next = alice
        .queue(
            "insert_next",
            json!({"items":[outside,episode],"expected_current":track}),
            200,
        )
        .await;
    assert_eq!(
        active(&next)["items"],
        json!([track, outside, episode, movie])
    );
    let select = operation("select", json!({"item":outside}));
    let first = alice.send_op("queue", &select, 200).await;
    let replay = device.send_op("queue", &select, 200).await;
    assert_eq!(replay["applied_revision"], first["applied_revision"]);
    assert_eq!(replay["unchanged"], true);
    let selected = device.queue("select", json!({"item":episode}), 200).await;
    assert_eq!(active(&selected)["index"], 2);
    for (op, fields) in [
        ("clear_upcoming", json!({"expected_current":track})),
        ("shuffle_upcoming", json!({"expected_current":track})),
        ("move", json!({"item":track})),
        ("move", json!({"item":movie,"before":episode})),
        ("remove", json!({"item":episode})),
    ] {
        assert_eq!(
            alice.queue(op, fields, 409).await["reason"],
            "target_changed"
        );
    }
    let cleared = alice
        .queue("clear_upcoming", json!({"expected_current":episode}), 200)
        .await;
    assert_eq!(active(&cleared)["items"], json!([track, outside, episode]));
    assert_eq!(
        active(&device.queue("remove", json!({"item":outside}), 200).await)["index"],
        1
    );
    assert_eq!(
        alice
            .queue("replace", json!({"items":[],"index":0}), 400)
            .await["code"],
        "invalid_input"
    );
    assert_eq!(
        alice
            .queue(
                "replace",
                json!({"items":[],"index":0,"expected_revision":"0"}),
                409
            )
            .await["reason"],
        "revision_changed"
    );
    let dedup = alice
        .replace(&[track, track, outside, movie, episode], 1, None)
        .await;
    assert_eq!(active(&dedup)["index"], 0);
    let shuffle = operation(
        "shuffle_upcoming",
        json!({"expected_current":track,"seed":3}),
    );
    let shuffled = alice.send_op("queue", &shuffle, 200).await;
    let items = rows(&active(&shuffled)["items"]);
    assert_eq!(items[0], track.to_string());
    assert_eq!(
        items[1..].iter().map(text).collect::<BTreeSet<_>>(),
        [outside, movie, episode]
            .iter()
            .map(Uuid::to_string)
            .collect::<Vec<_>>()
            .iter()
            .map(String::as_str)
            .collect()
    );
    let moved = device
        .queue(
            "move",
            json!({"item":items.last().unwrap(),"before":items[1]}),
            200,
        )
        .await;
    assert_eq!(
        &alice.ops("queue").await["entries"]["active"],
        active(&moved)
    );
    let replace = device
        .replace(&[track, outside, movie, episode], 0, None)
        .await;
    assert_eq!(active(&replace)["count"], 4);
    alice.progress(track, 1200, false).await;
    assert_eq!(
        device.ops("queue").await["revision"],
        replace["applied_revision"]
    );
}

async fn visibility(
    service: &Service,
    alice: &Profile<'_>,
    device: &Profile<'_>,
    ids: &Media,
    playlist: &str,
) {
    let [track, outside, movie, episode] =
        ["music_track", "second_track", "movie", "episode"].map(|key| ids.id(key));
    let cursor = alice.feed(None, 200).await["cursor"].take();
    let pending = operation("select", json!({"item":outside}));
    let selected = alice.send_op("queue", &pending, 200).await;
    let index = active(&selected)["index"].as_u64().unwrap() as usize;
    assert_eq!(active(&selected)["items"][index], outside.to_string());
    grant(service, OWNER, "second", false).await;
    let current = device.feed(Some(&cursor), 200).await;
    assert_ne!(current["cursor"], cursor);
    assert!(!current.to_string().contains(&outside.to_string()));
    assert_eq!(
        current["sections"]["queue"]["entries"]["active"],
        json!({"items":[track,movie,episode],"index":1,"count":3,"position_ms":0})
    );
    assert_eq!(
        current["sections"]["playlists"]["entries"][playlist]["count"],
        1
    );
    assert_eq!(current["sections"]["loved"]["count"], 1);
    let replay = device.send_op("queue", &pending, 409).await;
    assert_eq!(replay["reason"], "target_changed");
    assert!(!replay.to_string().contains(&outside.to_string()));
    let conflict = device
        .operation(
            "playlists",
            "move",
            json!({"id":playlist,"item":outside}),
            409,
        )
        .await;
    assert_eq!(conflict["reason"], "target_changed");
    assert!(!conflict.to_string().contains(&outside.to_string()));
    // Hidden and absent entries receive the same response.
    let hidden = device.queue("select", json!({"item":outside}), 409).await;
    assert_eq!(
        hidden,
        device
            .queue("select", json!({"item":Uuid::new_v4()}), 409)
            .await
    );
    let conflict = device
        .queue(
            "insert_next",
            json!({"items":[movie],"expected_current":outside}),
            409,
        )
        .await;
    assert_eq!(conflict["reason"], "target_changed");
    assert!(!conflict.to_string().contains(&outside.to_string()));
    grant(service, OWNER, "second", true).await;
    let current = device.feed(Some(&current["cursor"]), 200).await;
    assert_eq!(
        current["sections"]["playlists"]["entries"][playlist]["count"],
        2
    );
    let cursor = &current["cursor"];
    assert_eq!(alice.feed(Some(cursor), 200).await["sections"], json!({}));
    let revision = text(&current["sections"]["preferences"]["revision"]);
    let changed = device
        .change("preferences", revision, json!({"ambient":true}), 200)
        .await;
    assert_eq!(
        alice.feed(Some(cursor), 200).await["sections"]["preferences"],
        json!({"revision":changed["revision"],"entries":{"ambient":true},"next":null})
    );
}

async fn restore_order(service: &Service, alice: &Profile<'_>, device: &Profile<'_>, ids: &Media) {
    let [current, movie, track, episode, outside, other, chapter] = [
        "audiobook",
        "movie",
        "music_track",
        "episode",
        "second_track",
        "other_book",
        "chapter",
    ]
    .map(|key| ids.id(key));
    let original = [current, movie, track, episode];
    grant(service, OWNER, "spoken", true).await;
    let replaced = alice.replace(&original, 0, Some("album_playback")).await;
    let untouched = device
        .queue(
            "unshuffle_upcoming",
            json!({"expected_current":current}),
            200,
        )
        .await;
    assert_eq!(untouched["unchanged"], true);
    assert_eq!(untouched["applied_revision"], replaced["applied_revision"]);
    let shuffled = alice
        .queue(
            "shuffle_upcoming",
            json!({"expected_current":current,"seed":3}),
            200,
        )
        .await;
    for api in [alice, device] {
        assert_eq!(
            &api.ops("queue").await["entries"]["active"],
            active(&shuffled)
        );
    }
    let cursor = alice.feed(None, 200).await["cursor"].clone();
    device
        .queue("append", json!({"items":[outside,other]}), 200)
        .await;
    // A book is readable. Its audiobook counterpart has playable chapters.
    alice
        .queue(
            "insert_next",
            json!({"expected_current":current,"items":[ids.id("book")]}),
            404,
        )
        .await;
    alice
        .queue(
            "insert_next",
            json!({"expected_current":current,"items":[chapter,track]}),
            200,
        )
        .await;
    device
        .queue("move", json!({"item":other,"before":outside}), 200)
        .await;
    alice.queue("remove", json!({"item":episode}), 200).await;
    assert_eq!(
        device
            .queue("unshuffle_upcoming", json!({"expected_current":movie}), 409)
            .await["reason"],
        "target_changed"
    );
    let request = operation("unshuffle_upcoming", json!({"expected_current":current}));
    let restored = device.send_op("queue", &request, 200).await;
    assert_eq!(
        active(&restored),
        &json!({"items":[current,movie,track,outside,other,chapter],"index":0,"count":6,"purpose":"album_playback","position_ms":0})
    );
    assert_eq!(
        alice.feed(Some(&cursor), 200).await["sections"]["queue"],
        restored["state"]
    );
    let moved = alice
        .queue("move", json!({"item":chapter,"before":movie}), 200)
        .await;
    let replay = device.send_op("queue", &request, 200).await;
    assert_eq!(replay["unchanged"], true);
    assert_eq!(active(&replay), active(&moved));

    alice.replace(&original, 0, Some("album_playback")).await;
    let shuffled = alice
        .queue(
            "shuffle_upcoming",
            json!({"expected_current":current,"seed":3}),
            200,
        )
        .await;
    let playing: Uuid = serde_json::from_value(active(&shuffled)["items"][1].clone()).unwrap();
    device.queue("select", json!({"item":playing}), 200).await;
    let after_playback = device
        .queue(
            "unshuffle_upcoming",
            json!({"expected_current":playing}),
            200,
        )
        .await;
    let expected: Vec<_> = [current, playing]
        .into_iter()
        .chain(original.into_iter().skip(1).filter(|id| *id != playing))
        .collect();
    assert_eq!(active(&after_playback)["items"], json!(expected));
    assert_eq!(active(&after_playback)["index"], 1);

    alice
        .replace(
            &[current, movie, outside, track, episode],
            0,
            Some("album_playback"),
        )
        .await;
    grant(service, OWNER, "second", false).await;
    let shuffled = alice
        .queue(
            "shuffle_upcoming",
            json!({"expected_current":current,"seed":3}),
            200,
        )
        .await;
    assert!(!shuffled.to_string().contains(&outside.to_string()));
    device.queue("remove", json!({"item":movie}), 200).await;
    let restored = device
        .queue(
            "unshuffle_upcoming",
            json!({"expected_current":current}),
            200,
        )
        .await;
    assert_eq!(active(&restored)["items"], json!([current, track, episode]));
    grant(service, OWNER, "second", true).await;
    assert_eq!(
        device.ops("queue").await["entries"]["active"]["items"],
        json!([current, outside, track, episode])
    );

    let shuffle = |seed| async move {
        alice
            .queue(
                "shuffle_upcoming",
                json!({"expected_current":current,"seed":seed}),
                200,
            )
            .await
    };
    let first = shuffle(3).await;
    assert_eq!(active(&first)["shuffled"], true);
    shuffle(4).await;
    // Undo restores the previous order and clears the active shuffle flag.
    let mut previous = active(&first).clone();
    previous.as_object_mut().unwrap().remove("shuffled");
    assert_eq!(
        active(
            &device
                .queue(
                    "unshuffle_upcoming",
                    json!({"expected_current":current}),
                    200
                )
                .await
        ),
        &previous
    );
    shuffle(3).await;
    alice
        .replace(&[current, episode, movie], 0, Some("album_playback"))
        .await;
    assert_eq!(
        alice
            .queue(
                "unshuffle_upcoming",
                json!({"expected_current":current}),
                200
            )
            .await["unchanged"],
        true
    );
    shuffle(3).await;
    device
        .queue("clear_upcoming", json!({"expected_current":current}), 200)
        .await;
    device.queue("append", json!({"items":[movie]}), 200).await;
    alice
        .queue(
            "insert_next",
            json!({"expected_current":current,"items":[episode]}),
            200,
        )
        .await;
    let cleared = device
        .queue(
            "unshuffle_upcoming",
            json!({"expected_current":current}),
            200,
        )
        .await;
    assert_eq!(cleared["unchanged"], true);
    assert_eq!(active(&cleared)["items"], json!([current, episode, movie]));
}

async fn visible_limit(service: &Service, db: &sqlx::PgPool, api: &Profile<'_>, ids: &Media) {
    let tracks: Vec<Uuid> = sqlx::query_scalar("WITH inserted AS (
        INSERT INTO entities(library_id,entity_key,kind,parent_id,title,sort_title,display_title)
        SELECT $1,'extra-'||n,'track',$2,'Extra '||n,'extra '||n,'Extra '||n FROM generate_series(1,501) n RETURNING id
      ), details AS (INSERT INTO entity_specs(kind,disc_number,id) SELECT 'track',1,id FROM inserted)
      SELECT id FROM inserted ORDER BY id").bind(ids.id("music")).bind(ids.id("music_album")).fetch_all(db).await.unwrap();
    let batch = [tracks[2], tracks[0], tracks[1]];
    let changes = api
        .operation("loved", "add", json!({"items":batch}), 200)
        .await;
    assert_eq!(
        &rows(&changes["state"]["order"])[..3],
        &json!(batch).as_array().unwrap()[..]
    );
    let first = api
        .query("loved", &[("format", "operations"), ("limit", "1")], 200)
        .await;
    let next = api
        .query(
            "loved",
            &[
                ("format", "operations"),
                ("limit", "2"),
                ("after", text(&first["next"])),
                ("revision", text(&first["revision"])),
            ],
            200,
        )
        .await;
    assert_eq!(
        [rows(&first["order"]), rows(&next["order"])].concat(),
        rows(&json!(batch))
    );
    let outside = ids.id("second_track");
    let initial: Vec<_> = std::iter::once(outside)
        .chain(tracks[..499].iter().copied())
        .collect();
    let created = api
        .operation(
            "playlists",
            "create",
            json!({"name":"Visible limit","items":initial}),
            200,
        )
        .await;
    let key = created["id"].clone();
    grant(service, OWNER, "second", false).await;
    let added = api
        .operation(
            "playlists",
            "add",
            json!({"id":key,"items":[tracks[499]]}),
            200,
        )
        .await;
    assert_eq!(added["entry"]["count"], 500);
    grant(service, OWNER, "second", true).await;
    let expected: Vec<_> = initial.into_iter().chain([tracks[499]]).collect();
    assert_eq!(
        api.ops("playlists").await["entries"][text(&key)]["tracks"],
        json!(expected)
    );
    api.operation(
        "playlists",
        "add",
        json!({"id":key,"items":[tracks[500]]}),
        400,
    )
    .await;
    assert_eq!(
        api.operation(
            "playlists",
            "remove",
            json!({"id":key,"item":tracks[499]}),
            200
        )
        .await["entry"]["count"],
        500
    );
}

async fn operation_clock(alice: &Profile<'_>, device: &Profile<'_>, ids: &Media) {
    let before = alice.ops("queue").await;
    let stamp = |seconds| {
        let unix = chrono::Utc::now().timestamp().saturating_add(seconds);
        Uuid::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, unix as u64, 0))
    };
    for (id, reason) in [
        (Uuid::new_v4(), "legacy_id"),
        (stamp(-8 * 86_400), "too_old"),
        (stamp(900), "too_far_in_future"),
    ] {
        let body = json!({"op":"append","op_id":id,"items":[ids.id("second_track")]});
        assert_eq!(
            device.send_op("queue", &body, 410).await,
            json!({"code":"operation_expired","reason":reason})
        );
    }
    let oversized = json!({"op":"append","op_id":Uuid::now_v7(),"items":["x".repeat(512*1024)]});
    assert_eq!(
        alice.send_op("queue", &oversized, 413).await["code"],
        "payload_too_large"
    );
    assert_eq!(device.ops("queue").await, before);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn profile_operations_queue_and_change_feed() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let ids = catalog(&db, root.path()).await;
    let owner = service.account(OWNER, "video").await;
    let other = service.account("operation-other", "video").await;
    for library in ["music", "second", "reading"] {
        grant(&service, OWNER, library, true).await;
    }
    let server = service.start("serve").await;
    let alice = Profile {
        api: Api::login(&service, &server, &owner).await,
    };
    let device = Profile {
        api: Api::login(&service, &server, &owner).await,
    };
    let bob = Profile {
        api: Api::login(&service, &server, &other).await,
    };
    let (initial, parallel) = tokio::join!(alice.feed(None, 200), alice.feed(None, 200));
    assert_eq!(initial["sections"], parallel["sections"]);
    assert_eq!(
        initial["cursor"], parallel["cursor"],
        "nothing changed between them"
    );
    assert_eq!(
        keys(&initial["sections"]),
        BTreeSet::from([
            "preferences",
            "saved",
            "loved",
            "loved_albums",
            "loved_artists",
            "unlearned",
            "reactions",
            "playlists",
            "lists",
            "book_bookmarks",
            "audio_bookmarks",
            "subscriptions",
            "queue"
        ])
    );
    let cursor = &initial["cursor"];
    // Nothing to read while nothing changed.
    assert_eq!(device.feed(Some(cursor), 200).await["sections"], json!({}));
    lists(&service, &alice, &device, &bob, &ids, cursor).await;
    let playlist = playlists(&alice, &device, &ids).await;
    editing_queue(&alice, &device, &ids).await;
    visibility(&service, &alice, &device, &ids, &playlist).await;
    restore_order(&service, &alice, &device, &ids).await;
    visible_limit(&service, &db, &alice, &ids).await;
    operation_clock(&alice, &device, &ids).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn loved_albums_and_artists_are_paged_and_private() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let ids = catalog(&db, root.path()).await;
    let owner = service.account(OWNER, "music").await;
    let other = service.account("operation-other", "music").await;
    grant(&service, OWNER, "second", true).await;
    let server = service.start("serve").await;
    let alice = Profile {
        api: Api::login(&service, &server, &owner).await,
    };
    let bob = Profile {
        api: Api::login(&service, &server, &other).await,
    };
    let track = ids.id("music_track");
    alice
        .operation("loved", "add", json!({"items": [track]}), 200)
        .await;

    for (section, first, second) in [
        (
            "loved_albums",
            ids.id("music_album"),
            ids.id("second_album"),
        ),
        (
            "loved_artists",
            ids.id("music_artist"),
            ids.id("second_artist"),
        ),
    ] {
        alice
            .operation(section, "add", json!({"items": [first]}), 200)
            .await;
        let answer = alice
            .operation(
                section,
                "add",
                json!({"items": [first, second, second]}),
                200,
            )
            .await;
        assert_eq!(answer["section"], section);
        assert_eq!(answer["state"]["order"], json!([second, first]));
        assert!(answer["id"].is_null() && answer["entry"].is_null());
        alice
            .operation(section, "add", json!({"items": [track]}), 404)
            .await;

        let head = alice.query(section, &[("limit", "1")], 200).await;
        assert_eq!(head["entries"], json!({second.to_string(): true}));
        assert_eq!(head["order"], json!([second]));
        assert_eq!(head["count"], 2);
        assert_eq!(head["next"], json!(second));
        let tail = alice
            .query(
                section,
                &[
                    ("after", text(&head["next"])),
                    ("revision", text(&head["revision"])),
                ],
                200,
            )
            .await;
        assert_eq!(tail["order"], json!([first]));
        assert!(tail["next"].is_null());
        assert_eq!(bob.read(section).await["order"], json!([]));
        assert_eq!(alice.feed(None, 200).await["sections"][section]["count"], 2);

        // A change that begins first and is saved last carries an older time
        // than one that the client has read in between.
        const CHANGE: &str = "UPDATE entities SET changed_at=clock_timestamp() WHERE id=$1";
        let before = alice.feed(None, 200).await["cursor"].clone();
        let mut slow = db.begin().await.unwrap();
        sqlx::query(CHANGE)
            .bind(first)
            .execute(&mut *slow)
            .await
            .unwrap();
        sqlx::query(CHANGE).bind(second).execute(&db).await.unwrap();
        let between = alice.feed(None, 200).await["cursor"].clone();
        assert_ne!(between, before);
        slow.commit().await.unwrap();
        assert_ne!(alice.feed(None, 200).await["cursor"], between);

        sqlx::query("UPDATE entities SET available=false WHERE id=$1")
            .bind(first)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(alice.read(section).await["order"], json!([second]));
        sqlx::query("UPDATE entities SET available=true WHERE id=$1")
            .bind(first)
            .execute(&db)
            .await
            .unwrap();

        grant(&service, OWNER, "second", false).await;
        assert_eq!(alice.read(section).await["order"], json!([first]));
        grant(&service, OWNER, "second", true).await;
        let removed = alice
            .operation(section, "remove", json!({"item": second}), 200)
            .await;
        assert_eq!(removed["state"]["order"], json!([first]));
    }

    let songs = alice.read("loved").await;
    assert_eq!(songs["entries"], json!({track.to_string(): true}));
    assert!(songs.get("order").is_none());
    assert!(songs.get("count").is_none());
    assert_eq!(alice.ops("loved").await["order"], json!([track]));
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn players_follow_and_control_each_other() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let ids = catalog(&db, root.path()).await;
    let owner = service.account(OWNER, "video").await;
    let other = service.account("operation-other", "video").await;
    grant(&service, OWNER, "music", true).await;
    grant(&service, OWNER, "second", true).await;
    let server = service.start("serve").await;
    let [alice, device, bob] = [
        Profile {
            api: Api::login(&service, &server, &owner).await,
        },
        Profile {
            api: Api::login(&service, &server, &owner).await,
        },
        Profile {
            api: Api::login(&service, &server, &other).await,
        },
    ];
    players(&alice, &device, &bob, ids.id("music_track")).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn playlist_pages_give_their_length_and_search() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let ids = catalog(&db, root.path()).await;
    let owner = service.account(OWNER, "music").await;
    grant(&service, OWNER, "second", true).await;
    let server = service.start("serve").await;
    let alice = Profile {
        api: Api::login(&service, &server, &owner).await,
    };
    let [track, outside] = ["music_track", "second_track"].map(|key| ids.id(key));
    let playlist = alice
        .operation("playlists", "create", json!({"items":[track,outside]}), 200)
        .await;
    let key = text(&playlist["id"]);
    // The whole playlist's length, and a search in it.
    sqlx::query("UPDATE entities SET duration_ms=90000 WHERE id=ANY($1)")
        .bind([track, outside])
        .execute(&db)
        .await
        .unwrap();
    let page = alice
        .api
        .get(&format!("/v1/browse?view=playlist&list={key}&limit=1"))
        .await;
    assert_eq!(page["duration_ms"], 180_000);
    let page = alice
        .api
        .get(&format!(
            "/v1/browse?view=playlist&list={key}&q=nothing-like-this"
        ))
        .await;
    assert_eq!(page["shelves"]["results"], json!([]));
    sqlx::query("UPDATE entities SET search_terms='night drive' WHERE id=$1")
        .bind(outside)
        .execute(&db)
        .await
        .unwrap();
    let page = alice
        .api
        .get(&format!("/v1/browse?view=playlist&list={key}&q=night"))
        .await;
    assert_eq!(page["shelves"]["results"], json!([outside]));
    server.stop().await;
}

/// The next event of `kind` on an open event stream.
pub(crate) async fn event(socket: &mut reqwest::Upgraded, kind: &str) -> Value {
    use tokio::io::AsyncReadExt;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let head = socket.read_u16().await.unwrap();
            let size = match head & 0x7f {
                126 => socket.read_u16().await.unwrap() as usize,
                127 => socket.read_u64().await.unwrap() as usize,
                size => size as usize,
            };
            let mut frame = vec![0; size];
            socket.read_exact(&mut frame).await.unwrap();
            if head >> 8 == 0x81 {
                let event: Value = serde_json::from_slice(&frame).unwrap();
                if event["type"] == kind {
                    return event;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind} event"))
}

/// The event stream of a signed-in client.
pub(crate) async fn socket(api: &Api<'_>) -> reqwest::Upgraded {
    let response = reqwest::Client::new()
        .get(api.url("/v1/events/ws"))
        .bearer_auth(api.session_token())
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", STANDARD.encode(b"the sample nonce"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 101);
    response.upgrade().await.unwrap()
}

/// One device follows and controls another of the same account.
async fn players(alice: &Profile<'_>, device: &Profile<'_>, bob: &Profile<'_>, song: Uuid) {
    let report = |paused: bool| {
        json!({
            "item": song, "position_ms": 30_000, "duration_ms": 200_000, "paused": paused, "volume": 0.5,
        })
    };
    let put = |api, body: Value| async move {
        Api::request(api, Method::PUT, "/v1/players/current", Some(&body), 204).await
    };
    put(&alice.api, report(false)).await;
    put(&device.api, json!({"volume": 1.0})).await;
    let list = device.api.get("/v1/players").await["players"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(list.len(), 2);
    let playing = list.iter().find(|player| player["this"] == false).unwrap();
    assert_eq!(playing["item"], json!(song));
    assert!(playing["position_ms"].as_u64().unwrap() >= 30_000);
    assert_eq!(bob.api.get("/v1/players").await["players"], json!([]));

    let path = format!("/v1/players/{}/commands", text(&playing["id"]));
    let send = |api, body: Value, code: u16| {
        let path = path.clone();
        async move { Api::request(api, Method::POST, &path, Some(&body), code).await }
    };
    send(&bob.api, json!({"command":"pause"}), 404).await;
    send(&device.api, json!({"command":"volume","level":2.0}), 400).await;
    let mut socket = socket(&alice.api).await;
    assert_eq!(
        event(&mut socket, "players").await["players"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let profile = event(&mut socket, "profile").await;
    assert!(profile["sections"].is_object() && profile["edit_revision"].is_string());
    send(
        &device.api,
        json!({"command":"seek","position_ms":60_000}),
        202,
    )
    .await;
    let command = event(&mut socket, "command").await;
    assert_eq!(
        command,
        json!({"type":"command","command":"seek","position_ms":60_000})
    );

    // Playback that starts on one device pauses the others.
    let own = list.iter().find(|player| player["this"] == true).unwrap();
    assert_ne!(own["id"], playing["id"]);
    put(&device.api, report(false)).await;
    assert_eq!(event(&mut socket, "command").await["command"], "pause");
    put(&alice.api, report(true)).await;
    loop {
        let seen = event(&mut socket, "players").await;
        let own = seen["players"]
            .as_array()
            .unwrap()
            .iter()
            .find(|player| player["this"] == true)
            .unwrap()
            .clone();
        if own["paused"] == true {
            assert_eq!(own["position_ms"], 30_000);
            break;
        }
    }
    // An edit of the queue reaches the other devices at once. A closed stream takes its player away.
    device.replace(&[song], 0, None).await;
    event(&mut socket, "queue").await;
    drop(socket);
    for _ in 0..50 {
        if device.api.get("/v1/players").await["players"]
            .as_array()
            .unwrap()
            .len()
            == 1
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the player stayed after its stream closed");
}
