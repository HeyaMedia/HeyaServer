//! A series in TheXEM's order and back in that of its files.

use std::collections::BTreeMap;
use std::fs::{self, File};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Catalogue, Metadata, scan};
use crate::support::{Api, eventually};

use super::super::{Postgres, Service};

/// TVDB keeps two seasons of two in the first one. A third one moves up.
fn show(index: &mut Catalogue) -> (Uuid, BTreeMap<&'static str, Uuid>) {
    let tv = index.root("tv", "Blue Harbor", json!({}));
    let mut seasons = BTreeMap::new();
    for (name, number, relation, source) in [
        ("shown 1", 1, "season", Some("thexem")),
        ("shown 2", 2, "season", Some("thexem")),
        ("shown 3", 3, "season", Some("thexem")),
        ("own 1", 1, "source_season", None),
        ("own 2", 2, "source_season", None),
    ] {
        let data = json!({"series_id":"100","number":number});
        let id = index.edition("season", name, data);
        index.link(tv, relation, id, json!({"position":number,"source":source}));
        seasons.insert(name, id);
    }
    for (own, shown) in [
        ((1, 1), (1, 1)),
        ((1, 2), (1, 2)),
        ((1, 3), (2, 1)),
        ((1, 4), (2, 2)),
        ((2, 1), (3, 1)),
    ] {
        let title = format!("Story {}x{}", own.0, own.1);
        let data = json!({"series_id":"100","season":own.0,"episode":own.1});
        let id = index.edition("episode", &title, data);
        let place = |scheme: &str, slot: (i32, i32)| json!({"scheme":scheme,"season":slot.0,"episode":slot.1.to_string()});
        let places = json!([
            place("tvdb", own),
            place("scene", shown),
            place("thexem", shown)
        ]);
        let fields = json!({"position":own.1,"medium":own.0,"placements":places});
        index.link(tv, "placement", id, fields);
        let season = seasons[format!("shown {}", shown.0).as_str()];
        index.link(
            season,
            "episode",
            id,
            json!({"position":shown.1,"placements":places}),
        );
        let season = seasons[format!("own {}", own.0).as_str()];
        index.link(
            season,
            "episode",
            id,
            json!({"position":own.1,"placements":places}),
        );
    }
    (tv, seasons)
}

/// Each episode by its row, with its place, record and watched mark.
async fn state(db: &PgPool) -> BTreeMap<String, Vec<String>> {
    let rows: Vec<(String, String, String, String, bool)> = sqlx::query_as(
        "SELECT e.id::text,s.season_number||'x'||t.episode_number,
            coalesce(t.tvdb_season||'x'||t.tvdb_number,'-'),
            coalesce(m.provider_entity_key::text,'-'),
            EXISTS(SELECT FROM account_items p WHERE p.position_unit IS NOT NULL AND p.entity_id=e.id AND p.finished)
         FROM entities e JOIN entity_specs t ON t.kind='episode' AND t.id=e.id JOIN entity_specs s ON s.kind='season' AND s.id=e.parent_id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id WHERE e.available",
    )
    .fetch_all(db)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(id, place, tvdb, record, seen)| (id, vec![place, tvdb, record, seen.to_string()]))
        .collect()
}

fn places(state: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut found: Vec<_> = state
        .values()
        .map(|row| format!("{} ({})", row[0], row[1]))
        .collect();
    found.sort();
    found
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_series_takes_thexems_order_and_goes_back() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut index = Catalogue::default();
    let (tv, seasons) = show(&mut index);
    index.records.get_mut(&tv).unwrap()["record"]["ids"] = json!({"tvdb":"100"});
    let metadata = Metadata::start(index).await;
    metadata.configure(&mut service, cache.path());
    service.cli(&["metadata", "sync"]).await;
    fs::create_dir_all(root.path().join("Blue Harbor")).unwrap();
    for file in ["S01E01", "S01E02", "S01E03", "S01E04", "S02E01"] {
        let name = format!("Blue Harbor/Blue Harbor - {file}.mkv");
        File::create(root.path().join(name)).unwrap();
    }
    let path = root.path().to_str().unwrap();
    service.cli(&["library", "add", "tv", "tv", path]).await;
    service
        .cli(&["library", "configure", "tv", "--enrich", "true"])
        .await;
    scan(&service, "tv").await;

    let owner = service.create_account("owner", true).await;
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &owner).await;
    let split = [
        "1x1 (1x1)",
        "1x2 (1x2)",
        "2x1 (1x3)",
        "2x2 (1x4)",
        "3x1 (2x1)",
    ];
    let settle = async |wanted: &[&str], what: &str| {
        eventually(what, async || {
            service.cli(&["metadata", "sync"]).await;
            let now = state(&db).await;
            let bound = now.values().all(|row| row[2] != "-");
            (bound && places(&now) == wanted).then_some(now)
        })
        .await
    };
    let shown = settle(&split, "TheXEM's order").await;
    // The mark of the file S01E03, now shown as the first of season 2.
    let (seen, _) = shown.iter().find(|(_, row)| row[0] == "2x1").unwrap();
    sqlx::query(
        "INSERT INTO account_items(position,play_count,continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,account_id,entity_id,position_unit,finished)
         SELECT 0,0,false,now(),now(),false,false,id,$1::uuid,'ms',true FROM accounts",
    )
    .bind(seen)
    .execute(&db)
    .await
    .unwrap();
    let shown = state(&db).await;
    // A rescan of files that changed leaves every episode where it is shown.
    for file in ["S01E02", "S01E03", "S02E01"] {
        let name = format!("Blue Harbor/Blue Harbor - {file}.mkv");
        fs::write(root.path().join(name), file).unwrap();
    }
    scan(&service, "tv").await;
    assert_eq!(state(&db).await, shown);
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(state(&db).await, shown);

    let series: Uuid = sqlx::query_scalar("SELECT id FROM entity_specs WHERE kind='series'")
        .fetch_one(&db)
        .await
        .unwrap();
    let path = format!("/v1/admin/series/{series}/episode-order");
    let choose = async |order: &str| {
        let body = json!({"order":order});
        api.request(Method::PUT, &path, Some(&body), 204).await;
        api.request(Method::GET, &path, None, 200).await
    };
    let read: Value = api.request(Method::GET, &path, None, 200).await;
    assert_eq!(read, json!({"order":"automatic","reordered":true}));
    assert_eq!(choose("files").await["order"], "files");
    let own = ["1x1 (-)", "1x2 (-)", "1x3 (-)", "1x4 (-)", "2x1 (-)"];
    let filed = settle(&own, "the order of the files").await;
    // The same rows with the same records and marks, at other places.
    let same = |state: &BTreeMap<String, Vec<String>>| -> Vec<(String, Vec<String>)> {
        state
            .iter()
            .map(|(id, row)| (id.clone(), row[2..].to_vec()))
            .collect()
    };
    assert_eq!(same(&filed), same(&shown));
    assert_eq!(filed[seen][0], "1x3");
    eventually("the provider's seasons", async || {
        service.cli(&["metadata", "sync"]).await;
        let bound: Vec<Uuid> = sqlx::query_scalar(
            "SELECT m.provider_entity_key FROM entities e JOIN entity_specs s ON s.kind='season' AND s.id=e.id
             JOIN entity_metadata m ON m.entity_id=e.id AND m.provider_entity_key IS NOT NULL
             WHERE e.available ORDER BY s.season_number",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        (bound == [seasons["own 1"], seasons["own 2"]]).then_some(())
    })
    .await;

    // A scan and another sync leave the choice alone.
    scan(&service, "tv").await;
    service.cli(&["metadata", "sync"]).await;
    assert_eq!(places(&state(&db).await), own);

    choose("automatic").await;
    let again = settle(&split, "TheXEM's order again").await;
    assert_eq!(again, shown);
}
