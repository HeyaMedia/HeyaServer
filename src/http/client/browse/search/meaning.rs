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
        Ok(())
    }
}
