use std::collections::HashMap;

use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

use super::plan::{Layout, Plan, sort_title};
use crate::metadata::{NFO_ORDINAL, PROVIDER_ORDINAL};

pub(super) async fn publish(
    conn: &mut PgConnection,
    library_id: Uuid,
    plan: &Plan,
    ids: &HashMap<String, Uuid>,
) -> Result<bool> {
    if ids.is_empty() {
        return Ok(false);
    }
    let mut entity_ids: Vec<_> = ids.values().copied().collect();
    entity_ids.sort_unstable();
    sqlx::query("SELECT id FROM entities WHERE id=ANY($1) ORDER BY id FOR NO KEY UPDATE")
        .bind(&entity_ids)
        .fetch_all(&mut *conn)
        .await?;

    // Populate parents before children, including on an initial scan.
    let mut changed = false;
    for depth in 0..=2 {
        let mut entity_ids = Vec::new();
        let mut keys = Vec::new();
        let mut kinds = Vec::new();
        let mut parents = Vec::new();
        let mut titles = Vec::new();
        let mut sort_titles = Vec::new();
        let mut years = Vec::new();
        let mut contexts = Vec::new();
        for (key, item) in plan
            .0
            .iter()
            .filter(|(_, item)| item.layout.depth() == depth)
        {
            entity_ids.push(ids[key]);
            keys.push(key.clone());
            kinds.push(item.layout.kind().to_owned());
            parents.push(item.parent.as_ref().map(|parent| ids[parent]));
            titles.push(item.title.clone());
            sort_titles.push(sort_title(&item.title));
            years.push(item.year);
            contexts.push(item.context.clone());
        }
        if entity_ids.is_empty() {
            continue;
        }
        let result = sqlx::query(
            "WITH incoming AS (
                 SELECT * FROM unnest($2::uuid[],$3::text[],$4::text[],$5::uuid[],
                                           $6::text[],$7::text[],$8::integer[],$9::text[])
                 AS i(id,key,kind,parent_id,title,sort_title,year,context)
             ), projected AS (
                 SELECT i.*,e.search_terms AS saved_search,e.sort_title AS saved_sort,
                        CASE WHEN i.kind='episode' AND e.entity_key=i.key AND EXISTS (
                            SELECT FROM entities original JOIN entities mapped ON mapped.parent_id=original.parent_id
                            JOIN entity_specs series ON series.kind='series' AND series.id=original.parent_id
                            WHERE original.id=i.parent_id AND mapped.id=e.parent_id AND series.episode_order='thexem'
                        ) THEN e.parent_id ELSE i.parent_id END AS display_parent,
                        e.display_title AS saved_display,e.year AS saved_year,
                        m.provider_entity_key IS NOT NULL AS enriched,
                        nullif(btrim(ot.value),'') AS title_override,oy.entity_id IS NOT NULL AS year_override
                 FROM incoming i LEFT JOIN entities e USING(id)
                 LEFT JOIN entity_metadata m ON m.entity_id=i.id
                 LEFT JOIN entity_fields ot ON ot.field_type='edit' AND ot.entity_id=i.id AND ot.key='title'
                 LEFT JOIN entity_fields oy ON oy.field_type='edit' AND oy.entity_id=i.id AND oy.key='year'
             )
             INSERT INTO entities AS e
                 (library_id,id,entity_key,kind,parent_id,title,display_title,sort_title,search_terms,year,available)
             SELECT $1,id,key,kind,display_parent,title,coalesce(title_override,
                       CASE WHEN enriched THEN saved_display ELSE title END),
                    CASE WHEN title_override IS NOT NULL THEN left(lower(title_override),625)
                         WHEN enriched THEN saved_sort ELSE sort_title END,
                    heya_search_fold(
                        CASE WHEN enriched AND title_override IS NOT NULL AND title_override IS DISTINCT FROM saved_display
                                  THEN title_override||' '||saved_search
                             WHEN enriched THEN saved_search
                             ELSE concat_ws(' ',title_override,title,nullif(context,''),year::text,
                                 (SELECT string_agg(n.name,' ' ORDER BY n.position) FROM entity_fields n
                                  WHERE n.field_type='name' AND n.entity_id=projected.id)) END),
                    CASE WHEN enriched OR year_override THEN saved_year ELSE year END,false
             FROM projected
             ON CONFLICT(id) DO UPDATE SET entity_key=excluded.entity_key,parent_id=excluded.parent_id,
                 title=excluded.title,display_title=excluded.display_title,sort_title=excluded.sort_title,
                 search_terms=excluded.search_terms,year=excluded.year,changed_at=clock_timestamp()
             WHERE (e.entity_key,e.parent_id,e.title,e.display_title,e.sort_title,e.search_terms,e.year)
                 IS DISTINCT FROM (excluded.entity_key,excluded.parent_id,excluded.title,excluded.display_title,
                                   excluded.sort_title,excluded.search_terms,excluded.year)",
        )
        .bind(library_id)
        .bind(entity_ids)
        .bind(keys)
        .bind(kinds)
        .bind(parents)
        .bind(titles)
        .bind(sort_titles)
        .bind(years)
        .bind(contexts)
        .execute(&mut *conn)
        .await?;
        changed |= result.rows_affected() > 0;
    }

    save_extensions(conn, plan, ids).await?;
    save_details(conn, plan, ids).await?;
    save_credits(conn, plan, ids).await?;
    Ok(changed)
}

async fn save_extensions(
    conn: &mut PgConnection,
    plan: &Plan,
    ids: &HashMap<String, Uuid>,
) -> Result<()> {
    let mut series = Vec::new();
    let mut anime = Vec::new();
    let mut seasons = Vec::new();
    let mut season_numbers = Vec::new();
    let mut episodes = Vec::new();
    let mut episode_numbers = Vec::new();
    let mut absolute_numbers = Vec::new();
    let mut artists = Vec::new();
    let mut albums = Vec::new();
    let mut album_artists = Vec::new();
    let mut tracks = Vec::new();
    let mut discs = Vec::new();
    let mut track_numbers = Vec::new();
    for (key, item) in &plan.0 {
        let id = ids[key];
        match item.layout {
            Layout::Series { anime: is_anime } => {
                series.push(id);
                anime.push(is_anime);
            }
            Layout::Season { number } => {
                seasons.push(id);
                season_numbers.push(number);
            }
            Layout::Episode { number } => {
                episodes.push(id);
                episode_numbers.push(number);
                absolute_numbers.push(item.absolute.filter(|n| *n > 0));
            }
            Layout::Artist => artists.push(id),
            Layout::Album => {
                albums.push(id);
                album_artists.push(ids[item.parent.as_ref().expect("album artist")]);
            }
            Layout::Track { disc, number } => {
                tracks.push(id);
                discs.push(disc);
                track_numbers.push(number);
            }
            Layout::Movie | Layout::MusicVideo | Layout::Book | Layout::Audiobook => {}
        }
    }
    if !series.is_empty() {
        sqlx::query(
            "INSERT INTO entity_specs(kind,id,anime) SELECT 'series',* FROM unnest($1::uuid[],$2::bool[])
             ON CONFLICT(id) DO NOTHING",
        )
        .bind(series)
        .bind(anime)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO entity_specs AS s(kind,id,season_number)
             SELECT 'season',* FROM unnest($1::uuid[],$2::integer[])
             ON CONFLICT(id) DO UPDATE SET season_number=excluded.season_number
             WHERE s.kind='season' AND s.season_number<>excluded.season_number",
        )
        .bind(seasons)
        .bind(season_numbers)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO entity_specs AS e(kind,id,episode_number,absolute_number)
             SELECT 'episode',* FROM unnest($1::uuid[],$2::integer[],$3::integer[])
             ON CONFLICT(id) DO UPDATE SET absolute_number=excluded.absolute_number
             WHERE e.kind='episode' AND e.absolute_number IS NULL AND excluded.absolute_number IS NOT NULL",
        )
        .bind(episodes)
        .bind(episode_numbers)
        .bind(absolute_numbers)
        .execute(&mut *conn)
        .await?;
    }
    if !artists.is_empty() {
        sqlx::query(
            "INSERT INTO entity_specs(kind,id) SELECT 'artist',unnest($1::uuid[]) ON CONFLICT(id) DO NOTHING",
        )
        .bind(artists)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO entity_specs AS a(kind,id,primary_artist_id)
             SELECT 'album',* FROM unnest($1::uuid[],$2::uuid[])
             ON CONFLICT(id) DO UPDATE SET primary_artist_id=excluded.primary_artist_id
             WHERE a.kind='album' AND a.primary_artist_id<>excluded.primary_artist_id",
        )
        .bind(albums)
        .bind(album_artists)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO entity_specs AS t(kind,id,disc_number,track_number)
             SELECT 'track',* FROM unnest($1::uuid[],$2::integer[],$3::integer[])
             ON CONFLICT(id) DO UPDATE SET disc_number=excluded.disc_number,track_number=excluded.track_number
             WHERE t.kind='track' AND (t.disc_number,t.track_number) IS DISTINCT FROM (excluded.disc_number,excluded.track_number)",
        )
        .bind(tracks)
        .bind(discs)
        .bind(track_numbers)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn save_details(
    conn: &mut PgConnection,
    plan: &Plan,
    ids: &HashMap<String, Uuid>,
) -> Result<()> {
    let mut items = Vec::new();
    let mut keys = Vec::new();
    let mut values = Vec::new();
    let mut videos = Vec::new();
    for (item_key, item) in &plan.0 {
        if item.layout == Layout::MusicVideo {
            videos.push(ids[item_key]);
        }
        for (key, value) in &item.details {
            items.push(ids[item_key]);
            keys.push(key.clone());
            values.push(value.clone());
        }
    }
    if !videos.is_empty() {
        // A rename can remove a credit or upload ID. Leave user edits alone.
        sqlx::query(
            "DELETE FROM entity_fields d WHERE field_type='detail' AND entity_id=ANY($1)
             AND key IN ('music_video_artist','youtube') AND NOT EXISTS (
                SELECT FROM unnest($2::uuid[],$3::text[]) v(id,k) WHERE v.id=d.entity_id AND v.k=d.key)",
        )
        .bind(videos)
        .bind(&items)
        .bind(&keys)
        .execute(&mut *conn)
        .await?;
    }
    if !items.is_empty() {
        sqlx::query(
            "INSERT INTO entity_fields AS d(field_type,entity_id,key,ordinal,value)
             SELECT 'detail',entity_id,key,0,value FROM unnest($1::uuid[],$2::text[],$3::text[]) AS v(entity_id,key,value)
             -- A tag that the album credits proved wrong stays out.
             WHERE NOT EXISTS (SELECT FROM entity_fields r WHERE r.field_type='detail' AND r.entity_id=v.entity_id
                 AND v.key='musicbrainz' AND r.key='musicbrainz_rejected' AND r.value=lower(v.value))
             ON CONFLICT(entity_id,key,ordinal) WHERE field_type='detail' DO UPDATE SET value=excluded.value
             WHERE d.value<>excluded.value",
        )
        .bind(items)
        .bind(keys)
        .bind(values)
        .execute(&mut *conn)
        .await?;
    }
    save_nfo(conn, plan, ids).await?;
    for (key, item) in &plan.0 {
        if let Some(local) = item.local.as_ref().filter(|local| !local.edits.is_empty()) {
            crate::metadata::restore_edits(conn, ids[key], &local.edits).await?;
        }
    }
    let ids: Vec<_> = ids.values().copied().collect();
    crate::metadata::apply_edits(conn, &ids).await?;
    Ok(())
}

/// Replace the NFO fallback rows of video items. A key that already has a
/// downloaded value gets none. Metadata writes remove the rows that they
/// supersede later.
async fn save_nfo(conn: &mut PgConnection, plan: &Plan, ids: &HashMap<String, Uuid>) -> Result<()> {
    let mut replaced = Vec::new();
    let (mut items, mut keys, mut ordinals, mut values) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (item_key, item) in &plan.0 {
        // A movie or episode comes with all its files. A series or season can
        // be in a batch that read no NFO for it, and then keeps its rows.
        let complete = matches!(item.layout, Layout::Movie | Layout::Episode { .. });
        let video =
            complete || matches!(item.layout, Layout::Series { .. } | Layout::Season { .. });
        if !video || (!complete && item.local.is_none()) {
            continue;
        }
        let id = ids[item_key];
        replaced.push(id);
        let Some(local) = &item.local else { continue };
        let single = [
            ("overview", &local.overview),
            ("rating_imdb", &local.rating_imdb),
        ];
        let rows = single
            .into_iter()
            .filter_map(|(key, value)| Some((key, 0, value.as_ref()?)))
            .chain(
                (0..)
                    .zip(&local.genres)
                    .map(|(n, genre)| ("genre", n, genre)),
            );
        for (key, ordinal, value) in rows {
            items.push(id);
            keys.push(key);
            ordinals.push(NFO_ORDINAL + ordinal);
            values.push(value.clone());
        }
    }
    if replaced.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "DELETE FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=ANY($1) AND d.ordinal>=$2 AND d.ordinal<$3
           AND NOT EXISTS (SELECT FROM unnest($4::uuid[],$5::text[],$6::int[],$7::text[])
             v(entity_id,key,ordinal,value) WHERE v.entity_id=d.entity_id
             AND d.key IN (v.key,v.key||'_source')
             AND v.ordinal=d.ordinal AND v.value=d.value)",
    )
    .bind(replaced)
    .bind(NFO_ORDINAL)
    .bind(PROVIDER_ORDINAL)
    .bind(&items)
    .bind(&keys)
    .bind(&ordinals)
    .bind(&values)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',* FROM unnest($1::uuid[],$2::text[],$3::int[],$4::text[]) v(entity_id,key,ordinal,value)
         WHERE NOT EXISTS (SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=v.entity_id
                           AND d.key=v.key AND d.ordinal>=$5 AND d.ordinal<$6)
         ON CONFLICT(entity_id,key,ordinal) WHERE field_type='detail' DO NOTHING",
    )
    .bind(items)
    .bind(keys)
    .bind(ordinals)
    .bind(values)
    .bind(PROVIDER_ORDINAL)
    .bind(crate::metadata::EDIT_ORDINAL)
    .execute(conn)
    .await?;
    Ok(())
}

async fn save_credits(
    conn: &mut PgConnection,
    plan: &Plan,
    ids: &HashMap<String, Uuid>,
) -> Result<()> {
    let mut titles = Vec::new();
    let mut names = Vec::new();
    let mut roles = Vec::new();
    let mut ordinals = Vec::new();
    let mut recordings = Vec::new();
    let mut performers = Vec::new();
    for (key, item) in &plan.0 {
        for (role, names_for_role) in [("author", &item.authors), ("narrator", &item.narrators)] {
            for (ordinal, name) in names_for_role.iter().enumerate() {
                titles.push(ids[key]);
                names.push(name.clone());
                roles.push(role.to_owned());
                ordinals.push(ordinal as i32);
            }
        }
        for performer in &item.performers {
            recordings.push(ids[key]);
            performers.push(ids[performer]);
        }
    }
    if !titles.is_empty() {
        sqlx::query(
            "WITH missing AS MATERIALIZED (
                 SELECT v.*,uuidv7() AS person_id
                 FROM unnest($1::uuid[],$2::text[],$3::text[],$4::int[]) AS v(entity_id,name,role,ordinal)
                 WHERE NOT EXISTS (SELECT 1 FROM item_credits c WHERE c.credit_type='person' AND c.entity_id=v.entity_id AND c.role=v.role)
             ), persons AS (
                 INSERT INTO people(id,name) SELECT person_id,name FROM missing RETURNING id
             )
             INSERT INTO item_credits(credit_type,entity_id,person_id,role,ordinal)
             SELECT 'person',m.entity_id,p.id,m.role,m.ordinal FROM missing m JOIN persons p ON p.id=m.person_id",
        )
        .bind(titles)
        .bind(names)
        .bind(roles)
        .bind(ordinals)
        .execute(&mut *conn)
        .await?;
    }
    if !recordings.is_empty() {
        // The tags name them now, so what a record said goes.
        sqlx::query("DELETE FROM item_credits WHERE credit_type='artist' AND entity_id=ANY($1) AND record IS NOT NULL")
            .bind(&recordings)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "INSERT INTO item_credits(credit_type,entity_id,artist_id,role)
             SELECT 'artist',entity_id,artist_id,'performer' FROM unnest($1::uuid[],$2::uuid[]) AS v(entity_id,artist_id)
             ON CONFLICT DO NOTHING",
        )
        .bind(recordings)
        .bind(performers)
        .execute(conn)
        .await?;
    }
    Ok(())
}

pub(super) async fn replace_links(
    conn: &mut PgConnection,
    library_id: Uuid,
    files: &[Uuid],
    plan: &Plan,
    ids: &HashMap<String, Uuid>,
    joined: &[super::song_join::Placed],
) -> Result<bool> {
    let mut items = Vec::new();
    let mut sources = Vec::new();
    let mut parts = Vec::new();
    let mut editions = Vec::new();
    for (key, item) in &plan.0 {
        for link in &item.links {
            items.push(ids[key]);
            sources.push(link.file_id);
            parts.push(link.part);
            editions.push(link.edition.clone());
        }
    }
    for (item, file, part, edition) in joined {
        items.push(*item);
        sources.push(*file);
        parts.push(*part);
        editions.push(edition.clone());
    }
    let changed = sqlx::query_scalar(
        "WITH incoming AS MATERIALIZED (
             SELECT * FROM unnest($3::uuid[],$4::uuid[],$5::integer[],$6::text[])
             AS v(entity_id,file_id,part_number,edition_label)
         ), removed AS (
             DELETE FROM entity_files ef USING entities e
             WHERE ef.entity_id=e.id AND e.library_id=$1 AND ef.file_id=ANY($2)
             AND NOT EXISTS (SELECT 1 FROM incoming i WHERE i.entity_id=ef.entity_id AND i.file_id=ef.file_id)
             RETURNING ef.entity_id
         ), applied AS (
             INSERT INTO entity_files AS ef (entity_id,file_id,part_number,edition_label)
             SELECT entity_id,file_id,part_number,edition_label FROM incoming
             ON CONFLICT(entity_id,file_id) DO UPDATE SET part_number=excluded.part_number,
                 edition_label=coalesce(excluded.edition_label,ef.edition_label)
             WHERE (ef.part_number,ef.edition_label) IS DISTINCT FROM
                   (excluded.part_number,coalesce(excluded.edition_label,ef.edition_label))
             RETURNING ef.entity_id
         ), touched AS (
             -- An item whose files changed has changed, also when its sums did not.
             UPDATE entities SET changed_at=clock_timestamp()
             WHERE id IN (SELECT entity_id FROM removed UNION SELECT entity_id FROM applied)
         )
         SELECT EXISTS(SELECT 1 FROM removed) OR EXISTS(SELECT 1 FROM applied)",
    )
    .bind(library_id)
    .bind(files)
    .bind(items)
    .bind(sources)
    .bind(parts)
    .bind(editions)
    .fetch_one(&mut *conn)
    .await?;
    date_titles(conn, files, false).await?;
    Ok(changed)
}

/// Give the titles of these files the day on which the first file came to the
/// storage, instead of the day on which Heya found it. A date only goes back,
/// so a better copy does not make an old title new. `afresh` is for files whose
/// arrival was not known: the date of the title may then go forward, up to the
/// day on which Heya found it, which its ID holds.
pub async fn date_titles(
    conn: &mut PgConnection,
    files: &[Uuid],
    afresh: bool,
) -> sqlx::Result<()> {
    let mut above: Vec<Uuid> = sqlx::query_scalar(
        "WITH title AS MATERIALIZED (
             SELECT DISTINCT ef.entity_id AS id FROM library_files f
             JOIN entity_files ef ON ef.file_id=f.id
             WHERE f.id=ANY($1) AND f.class='primary' AND f.arrived_at IS NOT NULL
         ), came AS MATERIALIZED (
             SELECT t.id,(SELECT min(f.arrived_at) FROM entity_files ef
                 JOIN library_files f ON f.id=ef.file_id
                 WHERE ef.entity_id=t.id AND f.class='primary') AS at FROM title t
         ), dated AS (
             UPDATE entities e SET added_at=least(c.at,uuid_extract_timestamp(e.id))
             FROM came c WHERE e.id=c.id AND (e.added_at>c.at
                 OR ($2 AND e.added_at<>least(c.at,uuid_extract_timestamp(e.id))))
         )
         SELECT DISTINCT e.parent_id FROM entities e JOIN title t ON t.id=e.id
         WHERE e.parent_id IS NOT NULL",
    )
    .bind(files)
    .bind(afresh)
    .fetch_all(&mut *conn)
    .await?;
    // A season and its series, or an album and its artist.
    while !above.is_empty() {
        above = sqlx::query_scalar(
            "WITH came AS MATERIALIZED (
                 SELECT p.id,(SELECT min(e.added_at) FROM entities e WHERE e.parent_id=p.id) AS at
                 FROM unnest($1::uuid[]) p(id)
             ), dated AS (
                 UPDATE entities e SET added_at=least(c.at,uuid_extract_timestamp(e.id))
                 FROM came c WHERE e.id=c.id AND (e.added_at>c.at
                     OR ($2 AND e.added_at<>least(c.at,uuid_extract_timestamp(e.id))))
             )
             SELECT DISTINCT e.parent_id FROM entities e JOIN came c ON c.id=e.id
             WHERE e.parent_id IS NOT NULL",
        )
        .bind(&above)
        .bind(afresh)
        .fetch_all(&mut *conn)
        .await?;
    }
    Ok(())
}
