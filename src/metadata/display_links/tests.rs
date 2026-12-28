use super::*;
use axum::{
    Json as Reply, Router,
    extract::{Path, Query, State},
    routing::get,
};
use heya_metadata_client::api::{Detail, Film, LinkPage, Record, Reference};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct Catalogue {
    edition: Edition,
    links: Vec<Link>,
    calls: Arc<Mutex<Vec<(String, i64)>>>,
}

async fn mock_links(
    State(catalogue): State<Catalogue>,
    Path(id): Path<Uuid>,
    Query(query): Query<LinkQuery>,
) -> Reply<LinkPage> {
    assert_eq!(id, catalogue.edition.record.id);
    assert_eq!(query.language.as_deref(), Some("und"));
    assert_eq!(query.limit, Some(PAGE_SIZE));
    let relation = query.relation.unwrap();
    let offset = query.offset.unwrap();
    catalogue
        .calls
        .lock()
        .unwrap()
        .push((relation.clone(), offset));
    let mut links: Vec<_> = catalogue
        .links
        .iter()
        .filter(|link| link.relation == relation)
        .skip(offset as usize)
        .take(PAGE_SIZE as usize + 1)
        .cloned()
        .collect();
    let next = if links.len() > PAGE_SIZE as usize {
        links.pop();
        Some(offset + PAGE_SIZE)
    } else {
        None
    };
    Reply(LinkPage {
        revision: catalogue.edition.revision,
        links,
        next,
    })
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

#[tokio::test]
async fn projects_paginated_links_at_the_published_revision() -> Result<()> {
    let film = Uuid::now_v7();
    let person = Uuid::now_v7();
    let similar = Uuid::now_v7();
    let mut lead = related("cast", "Lead", "person", person);
    lead.position = Some(0);
    lead.character = Some("Hero".into());
    lead.image = Some("/lead.jpg".into());
    lead.image_thumbnail = Some("https://untrusted.invalid/lead.jpg".into());
    let mut links = vec![lead];
    for ordinal in 1..105 {
        let mut row = related(
            "cast",
            &format!("Person {ordinal}"),
            "person",
            Uuid::now_v7(),
        );
        row.position = Some(ordinal);
        links.push(row);
    }
    let mut director = related("crew", "Lead", "person", person);
    director.role = Some("Director".into());
    links.extend([
        director,
        related("recommendation", "Another film", "movie", similar),
        related(
            "collection",
            "Film Collection",
            "collection",
            Uuid::now_v7(),
        ),
        Link {
            relation: "studio".into(),
            title: "Fixture Pictures".into(),
            ..Default::default()
        },
        Link {
            relation: "url".into(),
            title: "https://www.imdb.com/title/tt12345/".into(),
            ..Default::default()
        },
        Link {
            relation: "url".into(),
            title: "https://www.imdb.com/title/tt12345/?share=private".into(),
            ..Default::default()
        },
    ]);
    let mut counts = BTreeMap::new();
    for link in &links {
        *counts.entry(link.relation.clone()).or_default() += 1;
    }
    let edition = Edition {
        revision: 1,
        available_languages: vec![],
        record: Record {
            filling: false,
            moods: Vec::new(),
            id: film,
            detail: Detail::Movie(Film::default()),
            counts,
            language: "und".into(),
            ids: BTreeMap::new(),
            title: "Test Record".into(),
            original_title: None,
            overview: None,
            aliases: vec![],
            names: None,
            date: None,
            genres: vec![],
            lyrics: None,
            metrics: BTreeMap::new(),
            ratings: vec![],
            artwork: vec![],
            watch: None,
            evidence: BTreeMap::new(),
            policy: 1,
            listed: false,
        },
    };
    let calls = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route("/v1/catalog/{id}/links", get(mock_links))
        .with_state(Catalogue {
            edition: edition.clone(),
            links,
            calls: calls.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = Client::new(&origin, "fixture-token")?;
    let (details, _) = load(&client, &edition).await?;
    assert_eq!(details["cast"].as_array().unwrap().len(), 60);
    assert_eq!(
        details["cast"][0],
        json!({"person":person,"name":"Lead","character":"Hero","photo":"https://image.tmdb.org/t/p/w342/lead.jpg"})
    );
    assert_eq!(
        details["crew"],
        json!([{"person":person,"name":"Lead","job":"Director"}])
    );
    assert_eq!(details["studios"], json!(["Fixture Pictures"]));
    assert_eq!(
        details["related"],
        json!([{"id":similar,"title":"Another film","refs":["tmdb:movie:4242"]}])
    );
    assert_eq!(
        details["collection"],
        json!({"id":"tmdb:collection:4242","label":"Film Collection"})
    );
    assert_eq!(
        details["sites"],
        json!([{"name":"IMDb","url":"https://www.imdb.com/title/tt12345/"}])
    );
    assert!(calls.lock().unwrap().contains(&("cast".into(), 100)));
    let wrong = Edition {
        revision: 2,
        ..edition
    };
    assert_eq!(
        load(&client, &wrong).await.unwrap_err().to_string(),
        "revision_changed"
    );
    server.abort();
    Ok(())
}
