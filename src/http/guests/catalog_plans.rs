use super::*;

#[tokio::test]
#[ignore = "requires Docker and a catalog fixture with 374,000 songs and 81,000 albums"]
async fn guest_catalog_plans() -> anyhow::Result<()> {
    let pg = crate::test_postgres::Postgres::start().await;
    let (_, pool) = pg.database("guest_catalog_plans").await;
    crate::db::migrate(&pool).await?;
    sqlx::raw_sql("INSERT INTO accounts(id,username,password_hash) VALUES(md5('guest-fixture-host')::uuid,'guest-fixture-host','x');
        INSERT INTO libraries(id,name,kind) VALUES(md5('guest-fixture-library')::uuid,'Guest fixture library','music');
        INSERT INTO library_access(account_id,library_id) VALUES(md5('guest-fixture-host')::uuid,md5('guest-fixture-library')::uuid);
        INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title)
        SELECT md5('artist-'||n)::uuid,md5('guest-fixture-library')::uuid,'artist-'||n,'artist','Artist '||n,'Artist '||n,'Artist '||n
        FROM generate_series(1,6000) n;
        INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title,parent_id,year,added_at)
        SELECT md5('album-'||n)::uuid,md5('guest-fixture-library')::uuid,'album-'||n,'album','Album '||n,'Album '||n,'Album '||n,
               md5('artist-'||CASE WHEN n<=650 THEN 1 ELSE 2+n%5999 END)::uuid,2000+n%26,now() - interval '1 second'*n
        FROM generate_series(1,81000) n;
        INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title,parent_id)
        SELECT md5('song-'||n)::uuid,md5('guest-fixture-library')::uuid,'song-'||n,'track','Song '||n,'Song '||n,'Song '||n,
               md5('album-'||(1+n%81000))::uuid FROM generate_series(1,374000) n;
        INSERT INTO entity_specs(kind,id) VALUES('artist',md5('artist-1')::uuid),('artist',md5('artist-2')::uuid) ON CONFLICT DO NOTHING;
        INSERT INTO item_credits(entity_id,artist_id,credit_type,role)
        SELECT md5('song-'||n)::uuid,md5('artist-1')::uuid,'artist','performer' FROM generate_series(651,850) n
        UNION ALL
        SELECT md5('song-'||n)::uuid,md5('artist-2')::uuid,'artist','performer' FROM generate_series(5000,45000) n;")
        .execute(&pool).await?;
    for sql in ["VACUUM ANALYZE entities", "VACUUM ANALYZE item_credits"] {
        sqlx::query(sql).execute(&pool).await?;
    }
    let (host, artist, album): (Uuid, Uuid, Uuid) = sqlx::query_as(
        "SELECT md5('guest-fixture-host')::uuid,md5('artist-1')::uuid,md5('album-1')::uuid",
    )
    .fetch_one(&pool)
    .await?;
    let explain =
        |sql: &'static str| sqlx::AssertSqlSafe(format!("EXPLAIN (ANALYZE, BUFFERS) {sql}"));
    let release_plan = explain(crate::http::client::music_artist::ARTIST_RELEASES);
    let plan: Vec<String> = sqlx::query_scalar(release_plan)
        .bind(host)
        .bind([artist].as_slice())
        .bind(true)
        .bind(121_i64)
        .bind(0_i64)
        .fetch_all(&pool)
        .await?;
    let plan = plan.join("\n");
    eprintln!("Largest artist, 650 releases and 200 appearances\n{plan}");
    assert!(
        plan.contains("Index Cond: (parent_id = ANY") && plan.contains("music_credits_artist"),
        "{plan}"
    );
    let entries = explain(ENTRIES);
    let plan: Vec<String> = sqlx::query_scalar(entries)
        .bind(host)
        .bind([album].as_slice())
        .bind(true)
        .fetch_all(&pool)
        .await?;
    let plan = plan.join("\n");
    eprintln!("Album details and count\n{plan}");
    assert!(
        plan.contains("entities_pkey")
            && plan
                .lines()
                .any(|line| line.contains("Index Cond:") && line.contains("parent_id =")),
        "{plan}"
    );
    for (name, sql, index) in [
        ("Recent albums", RECENT, "entities_added"),
        ("Random artists", RANDOM_ARTISTS, "entities_sort_title"),
    ] {
        let explain = explain(sql);
        let plan: Vec<String> = sqlx::query_scalar(explain)
            .bind(host)
            .fetch_all(&pool)
            .await?;
        let plan = plan.join("\n");
        eprintln!("{name}\n{plan}");
        assert!(plan.contains(index) || plan.contains("Index"), "{plan}");
    }
    Ok(())
}
