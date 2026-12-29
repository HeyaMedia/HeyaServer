//! The music facts route and its lists keep the viewer's library boundary.
use std::fs;

use serde_json::Value;
use sqlx::PgPool;

use super::support::{Api, Postgres, Service};

const PERSON: &str = "00000000-0000-4000-8000-000000000101";
const LABEL: &str = "00000000-0000-4000-8000-000000000102";
const PLACE: &str = "00000000-0000-4000-8000-000000000103";
const WORK: &str = "00000000-0000-4000-8000-000000000104";

async fn seed(pool: &PgPool, library: &str, artist: &str, album: &str, song: &str) {
    sqlx::query(
        "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
         SELECT md5(x.title)::uuid,l.id,x.title,x.title,lower(x.title),x.title,x.kind,md5(x.parent)::uuid
         FROM libraries l CROSS JOIN (VALUES ($2,'artist',NULL),($3,'album',$2),($4,'track',$3))
             x(title,kind,parent) WHERE l.name=$1",
    ).bind(library).bind(artist).bind(album).bind(song).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,id) VALUES('artist',md5($1)::uuid)")
        .bind(artist)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO entity_specs(kind,id,primary_artist_id) VALUES('album',md5($1)::uuid,md5($2)::uuid)",
    )
    .bind(album)
    .bind(artist)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,disc_number,id,track_number) VALUES('track',1,md5($1)::uuid,1)")
        .bind(song)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO music_contributors(entity_id,source,ordinal,role,label,name,musicbrainz_key)
         VALUES (md5($1)::uuid,'provider',0,'producer','producer','Arden Frost',$2::uuid)",
    )
    .bind(song)
    .bind(PERSON)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO music_labels(album_id,label,ordinal,name,catalog_number)
         VALUES (md5($1)::uuid,$2::uuid,0,'Copper Desk','CD-7')",
    )
    .bind(album)
    .bind(LABEL)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO music_places(entity_id,role,place,name,area,city)
         VALUES (md5($1)::uuid,'recorded',$2::uuid,'Glass Room',false,'North Quay')",
    )
    .bind(song)
    .bind(PLACE)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO music_works(entity_id,source,ordinal,musicbrainz_key,title)
         VALUES (md5($1)::uuid,'provider',0,$2::uuid,'Paper Boat')",
    )
    .bind(song)
    .bind(WORK)
    .execute(pool)
    .await
    .unwrap();
}

async fn id(pool: &PgPool, title: &str) -> uuid::Uuid {
    sqlx::query_scalar("SELECT md5($1)::uuid")
        .bind(title)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn credit_places_covers_and_labels_follow_the_viewers_grants() {
    let pg = Postgres::start().await;
    let (url, pool) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    for name in ["Music", "Private"] {
        let folder = data.path().join(name);
        fs::create_dir(&folder).unwrap();
        service
            .json(&["library", "add", name, "music", folder.to_str().unwrap()])
            .await;
    }
    seed(&pool, "Music", "North Press", "Fold", "Paper Boat").await;
    seed(&pool, "Music", "Bird Mill", "Bend", "Origami").await;
    seed(
        &pool,
        "Private",
        "Hidden Group",
        "Restricted",
        "Hidden Song",
    )
    .await;
    sqlx::query(
        "INSERT INTO music_covers(track_id,work) VALUES (md5('Origami')::uuid,$1::uuid),
             (md5('Hidden Song')::uuid,$1::uuid)",
    )
    .bind(WORK)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO library_files(id,library_path_id,path,class,size_bytes,modified_at,
                                  content_stamp,status,inspection_pending,library_id)
         SELECT e.id,p.id,e.entity_key||'.flac','primary',123,now(),e.entity_key,'ok',false,e.library_id
         FROM entities e JOIN library_paths p ON p.library_id=e.library_id WHERE e.kind='track';
         INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
         SELECT id,id,1,library_id FROM entities WHERE kind='track';
         INSERT INTO music_labels(album_id,label,ordinal,name)
         VALUES (md5('Restricted')::uuid,'00000000-0000-4000-8000-000000000105',1,'Private Label');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let account = service.account("viewer", "Music").await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &account).await;
    let song = id(&pool, "Paper Boat").await;
    let album = id(&pool, "Fold").await;
    let cover = id(&pool, "Origami").await;
    let facts = api.get(&format!("/v1/items/{song}/facts")).await;
    assert_eq!(facts["state"], "ready");
    assert_eq!(facts["covers"]["total"], 1);
    assert_eq!(facts["covers"]["items"][0]["item"], cover.to_string());
    assert_eq!(facts["credits"][0]["items"][0]["held"], 2);
    assert_eq!(
        facts["credits"][0]["items"][0]["key"],
        format!("{PERSON}:producer")
    );
    assert_eq!(facts["places"][0]["places"][0]["held"], 2);
    assert_eq!(facts["places"][0]["places"][0]["note"], "North Quay");
    let facts = api.get(&format!("/v1/items/{album}/facts")).await;
    assert_eq!(facts["labels"]["items"][0]["held"], 2);
    assert_eq!(facts["labels"]["items"][0]["note"], "CD-7");
    assert_eq!(facts["credits"][0]["items"][0]["name"], "Arden Frost");

    for (fact, count) in [
        (format!("person:{PERSON}:producer"), 2),
        (format!("label:{LABEL}"), 2),
        (format!("place:{PLACE}"), 2),
        ("covers:owned".into(), 1),
    ] {
        let rows: Value = api.get(&format!("/v1/items?fact={fact}")).await;
        assert_eq!(rows.as_array().unwrap().len(), count, "{fact}");
    }

    for fact in [
        format!("person:{PERSON}:producer"),
        format!("label:{LABEL}"),
        format!("place:{PLACE}"),
    ] {
        let ids = api
            .get(&format!("/v1/music/queue?mix=radio&limit=1&fact={fact}"))
            .await;
        let ids = ids.as_array().unwrap();
        assert_eq!(ids.len(), 1, "{fact}");
        assert!(ids[0] == song.to_string() || ids[0] == cover.to_string());
    }
    let covers = api
        .get("/v1/music/queue?mix=radio&limit=1&fact=covers:owned")
        .await;
    assert_eq!(covers, serde_json::json!([cover]));
    let hidden = api
        .get("/v1/music/queue?mix=radio&fact=label:00000000-0000-4000-8000-000000000105")
        .await;
    assert_eq!(hidden, serde_json::json!([]));
}
