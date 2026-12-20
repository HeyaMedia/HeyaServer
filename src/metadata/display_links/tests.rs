use super::*;
use axum::{
    Json as Reply, Router,
    extract::{Path, Query, State},
    routing::get,
};
use heya_metadata_client::api::{Artist, Detail, Edition, Film, LinkPage, Reference};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

#[derive(Clone, Default)]
struct Catalogue(Arc<Mutex<CatalogueState>>);

#[derive(Default)]
struct CatalogueState {
    records: BTreeMap<Uuid, (Edition, Vec<Link>)>,
    calls: Vec<(Uuid, String, i64)>,
}

impl Catalogue {
    fn publish(&self, id: Uuid, revision: i64, detail: Detail, links: Vec<Link>) -> Edition {
        let mut counts = BTreeMap::new();
        for link in &links {
            *counts.entry(link.relation.clone()).or_default() += 1;
        }
        let edition = Edition {
            revision,
            available_languages: vec![],
            record: Record {
                id,
                detail,
                counts,
                language: "und".into(),
                ids: BTreeMap::new(),
                title: "Test Record".into(),
                original_title: None,
                overview: None,
                aliases: vec![],
                date: None,
                genres: vec![],
                lyrics: None,
                metrics: BTreeMap::new(),
                ratings: vec![],
                artwork: vec![],
                watch: None,
                evidence: BTreeMap::new(),
                policy: 1,
            },
        };
        self.0
            .lock()
            .unwrap()
            .records
            .insert(id, (edition.clone(), links));
        edition
    }

    fn count(&self) -> usize {
        self.0.lock().unwrap().calls.len()
    }
}

async fn mock_links(
    State(catalogue): State<Catalogue>,
    Path(id): Path<Uuid>,
    Query(query): Query<LinkQuery>,
) -> Reply<LinkPage> {
    let relation = query.relation.unwrap();
    let offset = query.offset.unwrap();
    assert_eq!(query.language.as_deref(), Some("und"));
    assert_eq!(query.limit, Some(PAGE_SIZE));
    let mut state = catalogue.0.lock().unwrap();
    state.calls.push((id, relation.clone(), offset));
    let (edition, links) = &state.records[&id];
    let mut rows: Vec<_> = links
        .iter()
        .filter(|link| link.relation == relation)
        .skip(offset as usize)
        .take(PAGE_SIZE as usize + 1)
        .cloned()
        .collect();
    let next = if rows.len() > PAGE_SIZE as usize {
        rows.pop();
        Some(offset + PAGE_SIZE)
    } else {
        None
    };
    Reply(LinkPage {
        revision: edition.revision,
        links: rows,
        next,
    })
}

async fn mock_record(
    State(catalogue): State<Catalogue>,
    Path(id): Path<Uuid>,
) -> ([(&'static str, &'static str); 2], Reply<Edition>) {
    let edition = catalogue.0.lock().unwrap().records[&id].0.clone();
    (
        [("ETag", "\"fixture\""), ("X-Heya-Freshness", "fresh")],
        Reply(edition),
    )
}

fn related(relation: &str, title: &str, kind: &str, id: Uuid) -> Link {
    Link {
        relation: relation.into(),
        title: title.into(),
        entity_id: Some(id),
        target: Some(Reference {
            kind: kind.into(),
            scheme: "tmdb".into(),
            value: "4242".into(),
        }),
        ..Link::default()
    }
}

fn url(value: &str) -> Link {
    Link {
        relation: "url".into(),
        title: value.into(),
        ..Link::default()
    }
}

async fn local(pool: &PgPool, library: &str, kind: &str, edition: &Edition) -> Result<Uuid> {
    let item: Uuid = sqlx::query_scalar(
        "INSERT INTO media_item(id,library_id,key,kind,title,ids)
         SELECT gen_random_uuid(),id,gen_random_uuid()::text,$2,'Fixture','{}'
         FROM library WHERE name=$1 RETURNING id",
    )
    .bind(library)
    .bind(kind)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO metadata_item(local_id,intent,original,payload,state,entity_id,language)
         VALUES($1,gen_random_uuid(),'{}','{}','ready',$2,'en-US')",
    )
    .bind(item.to_string())
    .bind(edition.record.id)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO metadata_snapshot(entity_id,language,actual_language,revision,edition,wanted)
         VALUES($1,'en-US','und',$2,$3,false) ON CONFLICT DO NOTHING",
    )
    .bind(edition.record.id)
    .bind(edition.revision)
    .bind(Json(edition))
    .execute(pool)
    .await?;
    Ok(item)
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database and HEYA_DISPLAY_LINK_TEST_DB"]
async fn queue_cache_formats_links_and_invalidates_by_revision() -> Result<()> {
    let database = std::env::var("HEYA_DISPLAY_LINK_TEST_DB")?;
    let address = reqwest::Url::parse(&database)?;
    anyhow::ensure!(
        address.host_str() == Some("127.0.0.1") && address.path() == "/display_links_test",
        "use a disposable loopback database named display_links_test"
    );
    let pool = PgPool::connect(&database).await?;
    let empty: bool = sqlx::query_scalar("SELECT to_regclass('service_identity') IS NULL")
        .fetch_one(&pool)
        .await?;
    anyhow::ensure!(empty, "use a fresh database");
    crate::db::migrate(&pool).await?;
    sqlx::query(
        "INSERT INTO library(name,kind,root_path,enrich) VALUES
        ('screen','movies','/fixture/one',true),('private','movies','/fixture/two',true),
        ('music','music','/fixture/three',true)",
    )
    .execute(&pool)
    .await?;

    let catalogue = Catalogue::default();
    let router = Router::new()
        .route("/v1/catalog/{id}/links", get(mock_links))
        .route("/v1/catalog/{id}", get(mock_record))
        .with_state(catalogue.clone());
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", socket.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(socket, router).await });
    let client = Client::new(&origin, "fixture-token")?;
    let film = Uuid::new_v4();
    let private = Uuid::new_v4();
    let person = Uuid::new_v4();
    let mut cast = related("cast", "Lead", "person", person);
    cast.position = Some(0);
    cast.character = Some("Hero".into());
    cast.image = Some("/lead.jpg".into());
    cast.image_thumbnail = Some("https://untrusted.invalid/lead.jpg".into());
    let mut cast_rows = vec![cast];
    for n in 1..105 {
        let mut row = related("cast", &format!("Person {n}"), "person", Uuid::new_v4());
        row.position = Some(n);
        cast_rows.push(row);
    }
    let mut recommendation = related("recommendation", "Another film", "movie", private);
    recommendation.date = Some("2025-01-02".into());
    recommendation.image = Some("https://untrusted.invalid/poster.jpg".into());
    let mut director = related("crew", "Lead", "person", person);
    director.role = Some("Director".into());
    let mut trailer = Link {
        title: "Preview".into(),
        relation: "video".into(),
        role: Some("Trailer".into()),
        target: Some(Reference {
            kind: "video".into(),
            scheme: "youtube".into(),
            value: "a1234567-B_".into(),
        }),
        ..Default::default()
    };
    let mut links = cast_rows;
    links.extend([
        director,
        recommendation,
        trailer.clone(),
        url("https://www.imdb.com/title/tt12345/"),
        url("https://www.imdb.com/title/tt12345/?share=private"),
        url("https://open.spotify.com/redirect"),
        Link {
            relation: "studio".into(),
            title: "Fixture Pictures".into(),
            ..Default::default()
        },
    ]);
    trailer.target.as_mut().unwrap().value = "bad/url/key".into();
    links.push(trailer);
    let edition = catalogue.publish(film, 1, Detail::Movie(Film::default()), links);
    let item = local(&pool, "screen", "movie", &edition).await?;
    let duplicate = local(&pool, "private", "movie", &edition).await?;
    let other = catalogue.publish(private, 1, Detail::Movie(Film::default()), vec![]);
    let foreign_item = local(&pool, "private", "movie", &other).await?;
    let mismatched = local(&pool, "screen", "artist", &edition).await?;

    assert_eq!(queue(&pool, Some("screen"), None, 1, false).await?, 1);
    assert_eq!(queue(&pool, None, Some(duplicate), 1, false).await?, 0);
    assert_eq!(display_links(&pool, item).await?, json!({}));
    assert_eq!(catalogue.count(), 0);
    assert_eq!(tick(&pool, &client).await?, 1);
    let details = display_links(&pool, item).await?;
    assert_eq!(details, display_links(&pool, duplicate).await?);
    assert_eq!(display_links(&pool, mismatched).await?, json!({}));
    assert_eq!(details["cast"].as_array().unwrap().len(), 60);
    assert_eq!(
        details["cast"][0],
        json!({
            "person":person,"name":"Lead","character":"Hero","photo":"https://image.tmdb.org/t/p/w342/lead.jpg"
        })
    );
    assert_eq!(
        details["crew"],
        json!([{"person":person,"name":"Lead","job":"Director"}])
    );
    assert_eq!(details["studios"], json!(["Fixture Pictures"]));
    assert_eq!(
        details["clips"],
        json!([{
            "id":"a1234567-B_","title":"Preview","kind":"Trailer","thumb":"https://i.ytimg.com/vi/a1234567-B_/hqdefault.jpg"
        }])
    );
    assert_eq!(
        details["related"],
        json!([{"id":private,"title":"Another film","year":2025}])
    );
    assert!(!details.to_string().contains(&foreign_item.to_string()));
    assert_eq!(
        details["sites"],
        json!([{"name":"IMDb","url":"https://www.imdb.com/title/tt12345/"}])
    );
    assert!(
        catalogue
            .0
            .lock()
            .unwrap()
            .calls
            .contains(&(film, "cast".into(), 100))
    );
    let calls = catalogue.count();
    assert_eq!(tick(&pool, &client).await?, 0);
    assert_eq!(catalogue.count(), calls);

    let artist = Uuid::new_v4();
    let similar = Uuid::new_v4();
    let release = Uuid::new_v4();
    let mut disc = related("release_group", "Album Title", "release_group", release);
    disc.release_type = Some("Album".into());
    disc.date = Some("2022-01".into());
    let artist_edition = catalogue.publish(
        artist,
        1,
        Detail::Artist(Artist::default()),
        vec![
            related("similar", "Similar Artist", "artist", similar),
            related("artist", "The Parent", "artist", artist),
            related("top_track", "Popular Track", "recording", Uuid::new_v4()),
            disc,
            url("https://open.spotify.com/artist/Abc012"),
        ],
    );
    let music = local(&pool, "music", "artist", &artist_edition).await?;
    assert_eq!(queue(&pool, None, Some(music), 1, false).await?, 1);
    assert_eq!(tick(&pool, &client).await?, 1);
    assert_eq!(
        display_links(&pool, music).await?,
        json!({
            "similar":[{"id":similar,"name":"Similar Artist"}],
            "popular":["Popular Track"],
            "discography":[{"type":"Album","total":1,"items":[{"id":release,"title":"Album Title","date":"2022-01"}]}],
            "sites":[{"name":"Spotify","url":"https://open.spotify.com/artist/Abc012"}]
        })
    );

    let replace_studio = |name: &str| Link {
        relation: "studio".into(),
        title: name.into(),
        ..Default::default()
    };
    catalogue.publish(
        film,
        2,
        Detail::Movie(Film::default()),
        vec![replace_studio("New Studio")],
    );
    sqlx::query("UPDATE metadata_snapshot SET wanted=true WHERE entity_id=$1")
        .bind(film)
        .execute(&pool)
        .await?;
    assert_eq!(
        crate::metadata::snapshots::refresh(&pool, &client).await?,
        1
    );
    assert_eq!(display_links(&pool, item).await?, json!({}));
    catalogue.publish(
        film,
        3,
        Detail::Movie(Film::default()),
        vec![replace_studio("Newest Studio")],
    );
    assert_eq!(tick(&pool, &client).await?, 1);
    assert_eq!(display_links(&pool, item).await?, json!({}));
    let error: String =
        sqlx::query_scalar("SELECT error_code FROM metadata_display_link WHERE entity_id=$1")
            .bind(film)
            .fetch_one(&pool)
            .await?;
    assert_eq!(error, "revision_changed");
    assert_eq!(
        crate::metadata::snapshots::refresh(&pool, &client).await?,
        1
    );
    assert_eq!(tick(&pool, &client).await?, 1);
    assert_eq!(
        display_links(&pool, item).await?,
        json!({"studios":["Newest Studio"]})
    );

    catalogue.publish(
        film,
        3,
        Detail::Movie(Film::default()),
        vec![replace_studio("Restored Studio")],
    );
    sqlx::query("UPDATE metadata_snapshot SET reset_revision=true,wanted=true WHERE entity_id=$1")
        .bind(film)
        .execute(&pool)
        .await?;
    assert_eq!(display_links(&pool, item).await?, json!({}));
    assert_eq!(
        crate::metadata::snapshots::refresh(&pool, &client).await?,
        1
    );
    assert_eq!(tick(&pool, &client).await?, 1);
    assert_eq!(
        display_links(&pool, item).await?,
        json!({"studios":["Restored Studio"]})
    );

    sqlx::query(
        "UPDATE metadata_display_link SET due=NULL,error_code='invalid_links' WHERE entity_id=$1",
    )
    .bind(film)
    .execute(&pool)
    .await?;
    assert_eq!(queue(&pool, None, Some(item), 1, false).await?, 0);
    assert_eq!(queue(&pool, None, Some(item), 1, true).await?, 1);
    assert_eq!(queue(&pool, None, Some(item), 1, true).await?, 0);
    server.abort();
    Ok(())
}
