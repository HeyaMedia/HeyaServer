//! Add a short list of descriptions to the ordinary search. The existing hit
//! query rechecks scope and filters, merges copies, and pages all ranks together.
use super::*;

pub(super) async fn find(pool: &PgPool, libs: &[Uuid], request: &Browse) -> Vec<(Uuid, f64)> {
    if request.q.split_whitespace().take(3).count() < 3 || request.id.is_some() {
        return Vec::new();
    }
    let Some(vector) = crate::sonic::video_search::query(&request.q).await else {
        return Vec::new();
    };
    // A missing extension, a rolling upgrade or a slow database must not
    // prevent the title query from answering.
    tokio::time::timeout(
        std::time::Duration::from_millis(300),
        nearest(pool, libs, request, vector),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default()
}

async fn nearest(
    pool: &PgPool,
    libs: &[Uuid],
    request: &Browse,
    vector: Vec<f32>,
) -> sqlx::Result<Vec<(Uuid, f64)>> {
    // Frequencies are computed after scope and restrictions. A title in a
    // different library must not even influence the ranking here.
    let mut sql = QueryBuilder::new(
        "WITH eligible AS MATERIALIZED (SELECT b.id,v.terms,1-(v.embedding::vector(384) <=> ",
    );
    sql.push_bind(vector).push(
        "::real[]::vector(384)) AS similarity
         FROM video_embeddings v JOIN entities b ON b.id=v.entity_id",
    );
    let kinds: &[&str] = match request.group.as_deref() {
        Some("movies") => &["movie"],
        Some("series") => &["tv"],
        Some("anime") => &["anime"],
        Some("tv") => &["tv", "anime"],
        _ => &["movie", "tv", "anime"],
    };
    scope(&mut sql, libs, kinds, &request.copies);
    restrict(&mut sql, request);
    sql.push(" AND v.model=")
        .push_bind(crate::sonic::video_search::VERSION)
        .push(" AND b.id<>ALL(")
        .push_bind(request.copies.hidden().to_vec())
        .push("::uuid[])")
        .push(
            "), shared_words AS (
            SELECT id, term, count(*) OVER (PARTITION BY term) AS frequency
            FROM eligible CROSS JOIN unnest(",
        )
        .push_bind(crate::sonic::video_search::terms(&request.q))
        .push(
            "::text[]) q(term)
            WHERE term=ANY(terms)
        ), boosts AS (
            SELECT id, 0.02*sum(ln((SELECT count(*) FROM eligible)::float8/frequency)) AS boost
            FROM shared_words GROUP BY id
        )
        SELECT id,similarity + coalesce(boost,0) AS score
        FROM eligible LEFT JOIN boosts USING(id)
        ORDER BY score DESC,id LIMIT 24",
        );
    sql.build_query_as().fetch_all(pool).await
}

pub(super) fn merge(close: &mut Close, hits: Vec<(Uuid, f64)>) {
    let Some(&(_, best)) = hits.first() else {
        return;
    };
    // Exact titles and literal text occupy ranks 0..=6. Close spellings
    // start at 100. Do not mark a description as a spelling correction.
    for (position, (id, score)) in hits.into_iter().enumerate() {
        if !score.is_finite() || score < 0.34 || score < best - 0.18 {
            break;
        }
        let rank = 10 + position as i32;
        if let Some(i) = close.ids.iter().position(|candidate| *candidate == id) {
            close.ranks[i] = rank;
        } else {
            close.ids.push(id);
            close.ranks.push(rank);
        }
        close.only = false;
    }
}

/// The same scope, copy selection, literal ranks and meaning ranks used by
/// normal search. Tonight also needs the exclusions for its general pool.
pub(in crate::http) struct VideoMatches {
    pub(in crate::http) ids: Vec<Uuid>,
    pub(in crate::http) hidden: Vec<Uuid>,
}

pub(in crate::http) async fn video_matches(
    pool: &PgPool,
    session: &Session,
    with: Option<Uuid>,
    query: &str,
    kind: Option<&str>,
) -> Result<VideoMatches, ApiError> {
    let mut libs = session.rights.libraries.clone();
    let mut age = session.rights.age;
    if let Some(other) = with {
        let other = crate::rights::of(pool, other).await?.ok_or_else(hidden)?;
        libs.retain(|id| other.libraries.contains(id));
        if let Some(limit) = other.age.max_age {
            age.show_unrated = !age.hides_unheld() && other.age.show_unrated;
            age.max_age = Some(age.max_age.map_or(limit, |own| own.min(limit)));
        }
    }
    let video = group(
        "video",
        "Video",
        SearchLayout::Posters,
        &["movie", "tv", "anime"],
        &["movies", "tv", "anime"],
    );
    let selected = match kind {
        Some("movie") => &GROUPS[0],
        Some("series") => &TV,
        _ => &video,
    };
    let mut request = Browse {
        view: View::Search,
        group: Some(selected.filter.id.into()),
        age,
        q: query.to_owned(),
        ..Default::default()
    };
    request.copies = copies::Copies::load(pool, &libs, &request).await?;
    let mut ids = Vec::new();
    if !libs.is_empty() && !query.trim().is_empty() {
        let mut close = Close::default();
        merge(&mut close, find(pool, &libs, &request).await);
        // A description can exceed the normal search box's word limit.
        // Keep its full meaning, but do not build a huge literal query.
        if query.split_whitespace().count() > 24 || query.len() > 256 {
            ids = close.ids;
            request.copies.unique(&mut ids);
        } else {
            let terms = Terms::new(pool, query).await?;
            if !terms.is_empty() {
                let ranked = Query {
                    request: &request,
                    libraries: &libs,
                    terms,
                    close,
                    ranked: true,
                    sort_key: YEAR,
                    order: Direction::Desc,
                    year_tie: false,
                    limit: 24,
                };
                ids = ranked.media(pool, selected, false).await?.ids;
                ids.truncate(24);
            }
        }
        check_grants(pool, session.user, &libs).await?;
        if let Some(other) = with {
            check_grants(pool, other, &libs).await?;
        }
    }
    Ok(VideoMatches {
        ids,
        hidden: request.copies.hidden().to_vec(),
    })
}

/// Only used when there are no catalog recommendations. Never send the
/// seed to the text encoder or require a model download on a detail read.
pub(in crate::http::client::browse) async fn similar(
    pool: &PgPool,
    libs: &[Uuid],
    request: &Browse,
    id: Uuid,
    kind: &str,
) -> Vec<Uuid> {
    let mut sql = QueryBuilder::new(
        "SELECT b.id FROM video_embeddings seed JOIN video_embeddings v ON v.model=seed.model
         JOIN entities b ON b.id=v.entity_id",
    );
    scope(
        &mut sql,
        libs,
        if kind == "movie" {
            &["movie"]
        } else {
            &["tv", "anime"]
        },
        &request.copies,
    );
    sql.push(" AND seed.entity_id=")
        .push_bind(id)
        .push(" AND seed.model=")
        .push_bind(crate::sonic::video_search::VERSION)
        .push(" AND b.id<>ALL(")
        .push_bind(request.copies.members(id))
        .push("::uuid[])")
        .push(" AND b.id<>ALL(")
        .push_bind(request.copies.hidden().to_vec())
        .push("::uuid[])")
        .push(" ORDER BY v.embedding::vector(384) <=> seed.embedding::vector(384), b.id LIMIT 16");
    tokio::time::timeout(
        std::time::Duration::from_millis(300),
        sql.build_query_scalar().fetch_all(pool),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_description_is_not_a_correction_or_a_duplicate() {
        let id = Uuid::from_u128;
        let mut close = Close {
            ids: vec![id(1)],
            ranks: vec![110],
            only: true,
            ..Default::default()
        };
        merge(
            &mut close,
            vec![(id(2), 0.90), (id(1), 0.88), (id(3), 0.69)],
        );
        assert_eq!(close.ids, [id(1), id(2)]);
        assert_eq!(close.ranks, [11, 10]);
        assert!(!close.only);
    }

    #[tokio::test]
    #[ignore = "requires Docker and PostgreSQL with pgvector"]
    async fn description_search_honors_library_access_and_exact_titles() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("video_search").await;
        let available: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM pg_available_extensions WHERE name='vector')",
        )
        .fetch_one(&pool)
        .await?;
        if !available {
            crate::db::migrate(&pool).await?;
            assert!(
                nearest(&pool, &[Uuid::nil()], &Browse::default(), vec![1.; 384])
                    .await
                    .is_err()
            );
            return Ok(());
        }
        sqlx::query("CREATE EXTENSION IF NOT EXISTS vector")
            .execute(&pool)
            .await?;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind) VALUES (md5('open')::uuid,'Open','movies'),(md5('private')::uuid,'Private','movies');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,search_terms,kind,available)
             SELECT md5(k)::uuid,md5(l)::uuid,k,t,t,t,lower(t),'movie',true
             FROM (VALUES ('a','open','The Winter Garden'),('b','open','A Different Day'),('c','private','Forbidden')) s(k,l,t);"
        ).execute(&pool).await?;
        let (open, exact, semantic, hidden): (Uuid, Uuid, Uuid, Uuid) =
            sqlx::query_as("SELECT md5('open')::uuid,md5('a')::uuid,md5('b')::uuid,md5('c')::uuid")
                .fetch_one(&pool)
                .await?;
        let vector = vec![1_f32; 384];
        for id in [semantic, hidden] {
            sqlx::query("INSERT INTO video_embeddings(entity_id,model,fingerprint,embedding) VALUES($1,$2,''::bytea,$3)")
                .bind(id).bind(crate::sonic::video_search::VERSION).bind(&vector).execute(&pool).await?;
        }
        let f = Browse {
            q: "The Winter Garden".into(),
            ..Default::default()
        };
        let mut only_series = f.clone();
        only_series.group = Some("series".into());
        assert!(
            nearest(&pool, &[open], &only_series, vector.clone())
                .await?
                .is_empty()
        );
        let mut restricted = f.clone();
        restricted.age = crate::rights::Age {
            max_age: Some(12),
            show_unrated: false,
        };
        restricted.copies = copies::Copies::load(&pool, &[open], &restricted)
            .await
            .map_err(|_| anyhow::anyhow!("could not apply age limit"))?;
        assert!(
            nearest(&pool, &[open], &restricted, vector.clone())
                .await?
                .is_empty()
        );
        let nearest = nearest(&pool, &[open], &f, vector).await?;
        assert_eq!(
            nearest.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [semantic]
        );
        let mut close = Close::default();
        merge(&mut close, nearest);
        let terms = Terms::new(&pool, &f.q)
            .await
            .map_err(|_| anyhow::anyhow!("could not split query"))?;
        let query = Query {
            request: &f,
            libraries: &[open],
            terms,
            close,
            ranked: true,
            sort_key: YEAR,
            order: Direction::Desc,
            year_tie: false,
            limit: 10,
        };
        let hits = query
            .media(&pool, &GROUPS[0], false)
            .await
            .map_err(|_| anyhow::anyhow!("search failed"))?;
        assert_eq!(hits.ids, [exact, semantic]);
        assert_eq!(hits.total, 2);
        // Similarity takes the same visible scope and omits the seed.
        assert!(similar(&pool, &[open], &f, exact, "movie").await.is_empty());
        sqlx::query(
            "INSERT INTO video_embeddings(entity_id,model,fingerprint,embedding)
            SELECT $1,model,fingerprint,embedding FROM video_embeddings WHERE entity_id=$2",
        )
        .bind(exact)
        .bind(semantic)
        .execute(&pool)
        .await?;
        assert_eq!(
            similar(&pool, &[open], &f, exact, "movie").await,
            [semantic]
        );
        assert!(
            similar(&pool, &[open], &restricted, exact, "movie")
                .await
                .is_empty()
        );
        assert!(
            similar(&pool, &[open], &f, exact, "series")
                .await
                .is_empty()
        );
        sqlx::raw_sql(
            "INSERT INTO accounts(id,username,password_hash) VALUES (md5('me')::uuid,'me','x'),(md5('friend')::uuid,'friend','x');
             INSERT INTO library_access(account_id,library_id)
                 SELECT id,md5('open')::uuid FROM accounts;
             UPDATE accounts SET max_age=12,show_unrated=false WHERE username='friend';"
        ).execute(&pool).await?;
        let (me, friend): (Uuid, Uuid) =
            sqlx::query_as("SELECT md5('me')::uuid,md5('friend')::uuid")
                .fetch_one(&pool)
                .await?;
        let session = Session {
            user: me,
            id: Uuid::new_v4(),
            admin: false,
            username: "me".into(),
            digest: vec![],
            api_token: false,
            read_only: false,
            rights: crate::rights::of(&pool, me).await?.unwrap(),
        };
        let matches = async |with, q: &str, kind: Option<&str>| {
            video_matches(&pool, &session, with, q, kind)
                .await
                .map(|m| m.ids)
                .map_err(|_| anyhow::anyhow!("could not find candidates"))
        };
        assert_eq!(matches(None, "Garden", None).await?, [exact]);
        assert!(matches(None, "Forbidden", None).await?.is_empty());
        assert!(matches(Some(friend), "Garden", None).await?.is_empty());
        assert!(matches(None, "Garden", Some("series")).await?.is_empty());
        if std::env::var_os("HEYA_TEST_VIDEO_MODEL").is_some() {
            let story = "a courier gets lost during a storm";
            let v = crate::sonic::video_search::query(story)
                .await
                .expect("fixture model");
            sqlx::query("UPDATE video_embeddings SET embedding=$1 WHERE entity_id=ANY($2)")
                .bind(v)
                .bind([semantic, hidden])
                .execute(&pool)
                .await?;
            assert_eq!(matches(None, story, None).await?.first(), Some(&semantic));
            assert!(matches(Some(friend), story, None).await?.is_empty());
        }
        Ok(())
    }
}
