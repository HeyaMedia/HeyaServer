use super::*;

impl Screen {
    pub async fn smart_page(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let rules = match self.smart.take() {
            Some(rules) => rules,
            None => SmartRules::of(pool, user, f).await?,
        };
        if rules.titles_only() {
            let (_, words) = search_words(pool, &f.q).await?;
            let ids = rules.titles(pool, user, libs, &f.copies, words).await?;
            let limit = f.limit.unwrap_or(60).clamp(1, 100);
            let end = f.offset.saturating_add(limit);
            self.total = i64::try_from(ids.len()).ok();
            self.next_offset = (ids.len() > end as usize).then_some(end);
            self.put(
                "results",
                ids.into_iter()
                    .skip(f.offset as usize)
                    .take(limit as usize)
                    .collect(),
            );
            self.smart = Some(rules);
            return Ok(());
        }
        let songs = rules.songs(pool, user, libs, f).await?;
        let limit = f.limit.unwrap_or(60).clamp(1, 100);
        let end = f.offset.saturating_add(limit);
        self.total = i64::try_from(songs.len()).ok();
        if f.offset == 0 {
            self.duration_ms = Some(songs.iter().filter_map(|(_, length)| *length).sum());
        }
        self.next_offset = (songs.len() > end as usize).then_some(end);
        self.put(
            "results",
            songs
                .iter()
                .skip(f.offset as usize)
                .take(limit as usize)
                .map(|(id, _)| *id)
                .collect(),
        );
        self.smart = Some(rules);
        Ok(())
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    /// A list far longer than a rule may ask for, so that the planner would
    /// rather join than check song by song.
    #[expect(
        clippy::field_reassign_with_default,
        reason = "The engine keeps other fields of Page private."
    )]
    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_long_list_keeps_its_order() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("smart_order_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO accounts(id,username,password_hash) VALUES (md5('me')::uuid,'me','x');
             INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','music');
             INSERT INTO library_paths(id,library_id,path) VALUES (md5('p')::uuid,md5('l')::uuid,'/m');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
                 ('artist','artist',NULL),('album','album','artist')) AS s(k,kind,parent);
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5('s'||n)::uuid,md5('l')::uuid,'s'||n,t,t,t,'track',md5('album')::uuid
               FROM generate_series(1,20000) n, LATERAL (SELECT lpad(n::text,5,'0') AS t) x;
             -- Every other song has a file.
             INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,class,
                 content_stamp,status)
               SELECT md5('f'||n)::uuid,md5('l')::uuid,md5('p')::uuid,n::text,1,now(),'primary','s','ok'
               FROM generate_series(2,20000,2) n;
             INSERT INTO entity_files(entity_id,file_id)
               SELECT md5('s'||n)::uuid,md5('f'||n)::uuid FROM generate_series(2,20000,2) n;
             ANALYZE;",
        )
        .execute(&pool)
        .await?;
        let id =
            |name: &'static str| sqlx::query_scalar::<_, Uuid>("SELECT md5($1)::uuid").bind(name);
        let me = id("me").fetch_one(&pool).await?;
        let library = id("l").fetch_one(&pool).await?;
        let expected: Vec<Uuid> = sqlx::query_scalar(
            "SELECT md5('s'||n)::uuid FROM generate_series(2,10000,2) n ORDER BY n",
        )
        .fetch_all(&pool)
        .await?;
        for offset in [0, 2500, 4900] {
            let mut page = Screen::default();
            page.smart = Some(serde_json::from_value(serde_json::json!({
                "sort": "title", "limit": 5000
            }))?);
            let asked = Browse {
                offset,
                limit: Some(100),
                ..Browse::default()
            };
            page.smart_page(&pool, me, &[library], &asked)
                .await
                .map_err(|_| anyhow::anyhow!("the list at {offset} failed"))?;
            let from = offset as usize;
            assert_eq!(page.total, Some(5000));
            assert_eq!(page.shelves["results"], expected[from..from + 100]);
        }
        Ok(())
    }
}
