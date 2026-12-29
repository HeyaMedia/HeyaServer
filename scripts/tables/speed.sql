-- Run this file only on the disposable restore after heya transfer, with psql -X -v ON_ERROR_STOP=1.
-- Use the read side of the server statements. Keep parameters out of reports.
BEGIN;
SET LOCAL search_path = public, pg_catalog;
DO $$ BEGIN
    IF current_database() <> 'rehearsal' OR to_regnamespace('heya_server') IS NULL THEN
        RAISE EXCEPTION 'This test requires the isolated rehearsal database';
    END IF;
END $$;
\ir compare.sql
CREATE INDEX tempo_trial ON heya_server.file_details (file_id, heya_server.tag_bpm(value))
    INCLUDE (value) WHERE key='probe_music_tag_bpm' AND ordinal=0 AND heya_server.tag_bpm(value) IS NOT NULL;
SET LOCAL plan_cache_mode = force_generic_plan;
SET LOCAL jit = off;
SET LOCAL statement_timeout = '4min';
CREATE TEMP TABLE timings (test text, variant text, elapsed double precision, blocks bigint, read_blocks bigint);

CREATE FUNCTION pg_temp.time_pair(label text, signature text, args text, statement_text text,
                                  candidate text DEFAULT NULL, samples integer DEFAULT 21)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    side text;
    plan jsonb;
    query text;
    pair text[];
    i integer;
BEGIN
    EXECUTE 'PREPARE original ' || signature || ' AS ' || replace(statement_text, '@', 'public.');
    EXECUTE 'PREPARE proposed ' || signature || ' AS ' ||
            coalesce(candidate, replace(statement_text, '@', 'check_0217.'));
    FOR i IN 0..samples LOOP
        pair := CASE WHEN i%2 = 0 THEN ARRAY['original','proposed'] ELSE ARRAY['proposed','original'] END;
        FOREACH side IN ARRAY pair LOOP
            query := 'EXPLAIN (ANALYZE, BUFFERS, TIMING OFF, FORMAT JSON) EXECUTE ' || side || args;
            EXECUTE query INTO plan;
            IF i > 0 THEN
                INSERT INTO timings VALUES (label,side,(plan->0->>'Execution Time')::double precision,
                    (plan->0->'Plan'->>'Shared Hit Blocks')::bigint + (plan->0->'Plan'->>'Shared Read Blocks')::bigint,
                    (plan->0->'Plan'->>'Shared Read Blocks')::bigint);
            END IF;
        END LOOP;
    END LOOP;
    DEALLOCATE original;
    DEALLOCATE proposed;
END $$;

DO $$
DECLARE
    account text := format('(%L)', (SELECT account_id FROM public.library_access GROUP BY account_id ORDER BY count(*) DESC, account_id LIMIT 1));
    library text := format('(%L)', (SELECT id FROM public.libraries WHERE kind = 'music' ORDER BY id LIMIT 1));
    scopes text := format('(%L,%L)', ARRAY(SELECT id FROM public.libraries ORDER BY id), ARRAY['track','album']);
    file_arg text := format('(%L)', (SELECT file_id FROM public.song_beats ORDER BY file_id LIMIT 1));
    season_arg text := format('(%L)', ARRAY(SELECT id FROM public.tv_seasons ORDER BY id LIMIT 100));
    timed text := $q$SELECT count(*) FROM (
        SELECT file_id,round(tempo_bpm)::int AS bpm FROM @song_beats
        WHERE start_beat_ms IS NOT NULL OR end_beat_ms IS NOT NULL
        UNION ALL SELECT w.file_id,w.bpm::int FROM @file_tempo w
        WHERE NOT EXISTS (SELECT FROM @song_beats b WHERE b.file_id=w.file_id
            AND (b.start_beat_ms IS NOT NULL OR b.end_beat_ms IS NOT NULL))
        ) t WHERE bpm BETWEEN $1 AND $2$q$;
BEGIN
    -- Admin cards, the match review total and the library menu.
    PERFORM pg_temp.time_pair('storage','(uuid)',library,
        'SELECT coalesce(sum(files),0)::bigint,coalesce(sum(bytes),0)::bigint FROM @library_sizes WHERE library_id=$1');
    PERFORM pg_temp.time_pair('titles','(uuid)',library,
        'SELECT coalesce(sum(items),0)::bigint FROM @library_counts WHERE library_id=$1');
    PERFORM pg_temp.time_pair('titles_live','(uuid)',library,
        'SELECT coalesce(sum(items),0)::bigint FROM @library_counts WHERE library_id=$1',
        'SELECT count(*) FROM public.entities WHERE library_id=$1 AND available');
    -- browse/facets.rs::kept_genres and listing.rs::kept_totals without copy deductions.
    PERFORM pg_temp.time_pair('genres','(uuid[],text[])',scopes,
        'SELECT id,id AS label,sum(n)::bigint AS count FROM (
            SELECT genre AS id,items AS n FROM @genre_counts WHERE library_id=ANY($1)
            AND kind=ANY($2)) parts GROUP BY id HAVING sum(n)>0');
    PERFORM pg_temp.time_pair('letters','(uuid[],text[])',scopes,
        'SELECT first,sum(items)::bigint FROM @letter_counts WHERE library_id=ANY($1)
            AND kind=ANY($2) GROUP BY first HAVING sum(items)>0');
    PERFORM pg_temp.time_pair('season_totals','(uuid[])',season_arg,
        'SELECT season_id,episodes,newest_at FROM @season_counts WHERE season_id=ANY($1)',
        $q$SELECT parent_id,count(*),max(added_at) FROM public.entities WHERE available AND kind='episode'
           AND parent_id=ANY($1) GROUP BY parent_id$q$);
    -- music_people.rs::credits and role_people.
    PERFORM pg_temp.time_pair('works','(uuid)',account,
        'SELECT count(DISTINCT w.key) FROM @music_work_titles w
         JOIN @library_access g ON g.library_id=w.library_id AND g.account_id=$1
         JOIN @libraries l ON l.id=w.library_id AND l.removed_at IS NULL');
    PERFORM pg_temp.time_pair('people','(uuid)',account,
        'SELECT role,count(*) FROM (SELECT p.role,p.key FROM @music_role_people p
         JOIN @library_access g ON g.library_id=p.library_id AND g.account_id=$1
         JOIN @libraries l ON l.id=p.library_id AND l.removed_at IS NULL
         GROUP BY p.role,p.key) person GROUP BY role',
        $q$SELECT p.role,count(DISTINCT p.key) FROM heya_server.credit_totals p
           WHERE p.entry_type='person' AND p.library_id IN (
             SELECT g.library_id FROM heya_server.library_access g JOIN heya_server.libraries l
             ON l.id=g.library_id AND l.removed_at IS NULL WHERE g.account_id=$1)
           GROUP BY p.role$q$);
    PERFORM pg_temp.time_pair('mix','(uuid)',file_arg,
        'SELECT e.length_ms,b.tempo_bpm FROM @song_edges e LEFT JOIN @song_beats b USING(file_id) WHERE e.file_id=$1',
        'SELECT length_ms,tempo_bpm FROM heya_server.file_mix WHERE file_id=$1 AND length_ms IS NOT NULL');
    PERFORM pg_temp.time_pair('tempo','(int,int)','(120,139)',timed,
        replace(replace(timed,'@song_beats','(SELECT * FROM heya_server.file_mix WHERE has_beats)'),'@file_tempo','heya_server.file_tempo'));
    -- Raw tags remain available even when a value is unsuitable.
    PERFORM pg_temp.time_pair('tempo_from_tag','(int,int)','(120,139)',timed,
        replace(replace(timed,'@song_beats','public.song_beats'),'@file_tempo',
          $q$(SELECT file_id,heya_server.tag_bpm(value) bpm FROM heya_server.file_details
              WHERE key='probe_music_tag_bpm' AND ordinal=0 AND heya_server.tag_bpm(value) IS NOT NULL)$q$));
    PERFORM pg_temp.time_pair('companions','(uuid)',file_arg,
        $q$SELECT a.ordinal,a.value,b.value FROM @library_files_details a
           JOIN @library_files_details b USING(file_id,ordinal)
           WHERE a.file_id=$1 AND a.key='companion_path' AND b.key='companion_stamp' ORDER BY a.ordinal$q$,
        'SELECT ordinal,path,stamp FROM heya_server.file_companions WHERE file_id=$1 ORDER BY ordinal');
    PERFORM pg_temp.time_pair('stream_facts','(uuid)',file_arg,
        $q$SELECT ordinal,key,value FROM @library_files_details WHERE file_id=$1 AND key LIKE 'probe_stream_%'$q$,
        'SELECT * FROM heya_server.file_stream_facts WHERE file_id=$1');
    PERFORM pg_temp.time_pair('steps','(uuid)',file_arg,
        'SELECT step,version,stamp,state,tries,retry_at FROM @file_steps WHERE file_id=$1');
    PERFORM pg_temp.time_pair('progress','(uuid)',account,
        'SELECT entity_id,position,updated_at FROM @entity_progress WHERE account_id=$1 ORDER BY updated_at DESC,entity_id DESC LIMIT 50');
    PERFORM pg_temp.time_pair('settings','(uuid)',account,
        'SELECT key,value FROM @config WHERE account_id=$1 ORDER BY key');
    PERFORM pg_temp.time_pair('lists','(uuid)',account,
        'SELECT l.id,count(i.entity_id) FROM @lists l LEFT JOIN @list_items i ON i.list_id=l.id
         WHERE l.account_id=$1 GROUP BY l.id');
    PERFORM pg_temp.time_pair('credits_due','(int)','(500)',
        'SELECT entity_id FROM @music_credits_due ORDER BY entity_id LIMIT $1 FOR UPDATE');
    PERFORM pg_temp.time_pair('names_due','(int)','(500)',
        'SELECT id,work,folded,mbid FROM @music_credit_names ORDER BY id LIMIT $1');
    PERFORM pg_temp.time_pair('barcode_due','(int)','(500)',
        'SELECT entity_id FROM @barcode_due ORDER BY entity_id LIMIT $1 FOR UPDATE');
    PERFORM pg_temp.time_pair('streams_due','(int)','(500)',
        'SELECT id,entity_id FROM @title_streams_due ORDER BY id LIMIT $1');
    PERFORM pg_temp.time_pair('labels_due','(int)','(500)',
        'SELECT id,album_id FROM @album_labels_due ORDER BY id LIMIT $1');
    PERFORM pg_temp.time_pair('collections_due','(int)','(500)',
        'SELECT id,artist_id FROM @music_collections_due ORDER BY id LIMIT $1');
    PERFORM pg_temp.time_pair('translations','(uuid)',account,
        'SELECT characters FROM @translation_shares WHERE account_id=$1 AND day=current_date');
    PERFORM pg_temp.time_pair('downloads','(uuid)',account,
        'SELECT downloads FROM @subtitle_downloads WHERE account_id=$1 AND day=current_date');
END $$;
-- The backup has mostly empty queues. Compare each claim under a mixed backlog.
-- The temporary tables use only made-up identifiers. No durable queue is claimed.
CREATE TEMP TABLE pending (LIKE heya_server.work INCLUDING ALL);
CREATE TEMP TABLE daily (LIKE heya_server.usage_buckets INCLUDING ALL);
DO $$
DECLARE
    t text;
    target text;
    owner text;
    queue_name text;
    query text;
    sample_account text := format('(%L)', md5('account1')::uuid);
BEGIN
    FOREACH t IN ARRAY ARRAY['barcode_due','music_credits_due','album_labels_due','music_collections_due','title_streams_due'] LOOP
        target := CASE t WHEN 'album_labels_due' THEN 'album_id' WHEN 'music_collections_due' THEN 'artist_id' ELSE 'entity_id' END;
        owner := CASE t WHEN 'title_streams_due' THEN 'changed_id' ELSE target END;
        queue_name := CASE t WHEN 'barcode_due' THEN 'barcode' WHEN 'music_credits_due' THEN 'credits'
                         WHEN 'album_labels_due' THEN 'labels' WHEN 'music_collections_due' THEN 'collections' ELSE 'streams' END;
        EXECUTE format('CREATE TEMP TABLE %I (LIKE public.%I INCLUDING ALL)', t,t);
        EXECUTE format('INSERT INTO pg_temp.%I (%I) SELECT md5(i::text)::uuid FROM generate_series(1,10000) i',t,target);
        EXECUTE format('INSERT INTO pending (id,queue,%I) SELECT i,%L,md5(i::text)::uuid FROM generate_series(1,10000) i',owner,queue_name);
        EXECUTE format('ANALYZE pg_temp.%I',t);
    END LOOP;
    ANALYZE pending;
    FOREACH t IN ARRAY ARRAY['barcode_due','music_credits_due','album_labels_due','music_collections_due','title_streams_due'] LOOP
        target := CASE t WHEN 'album_labels_due' THEN 'album_id' WHEN 'music_collections_due' THEN 'artist_id' ELSE 'entity_id' END;
        owner := CASE t WHEN 'title_streams_due' THEN 'changed_id' ELSE target END;
        queue_name := CASE t WHEN 'barcode_due' THEN 'barcode' WHEN 'music_credits_due' THEN 'credits'
                         WHEN 'album_labels_due' THEN 'labels' WHEN 'music_collections_due' THEN 'collections' ELSE 'streams' END;
        query := CASE WHEN queue_name IN ('barcode','credits') THEN 'ORDER BY entity_id LIMIT $1 FOR UPDATE' ELSE 'ORDER BY id LIMIT $1' END;
        PERFORM pg_temp.time_pair('busy_'||queue_name,'(int)','(500)',
            format('SELECT %I FROM pg_temp.%I %s',target,t,query),
            format('SELECT %I FROM pending WHERE queue=%L %s',owner,queue_name,query));
    END LOOP;
    CREATE TEMP TABLE characters (LIKE public.translation_shares INCLUDING ALL);
    CREATE TEMP TABLE downloads (LIKE public.subtitle_downloads INCLUDING ALL);
    INSERT INTO characters SELECT md5('account'||i)::uuid,current_date,i FROM generate_series(1,1000) i;
    INSERT INTO downloads SELECT md5('account'||i)::uuid,current_date,i FROM generate_series(1,1000) i;
    INSERT INTO daily (unit,account_id,day,characters) SELECT 'account_characters',account_id,day,characters FROM characters;
    INSERT INTO daily (unit,account_id,day,downloads) SELECT 'downloads',account_id,day,downloads FROM downloads;
    ANALYZE daily;
    ANALYZE characters;
    ANALYZE downloads;
    PERFORM pg_temp.time_pair('busy_characters','(uuid)',sample_account,
        'SELECT characters FROM characters WHERE account_id=$1 AND day=current_date',
        'SELECT characters FROM daily WHERE unit=''account_characters'' AND account_id=$1 AND day=current_date');
    PERFORM pg_temp.time_pair('busy_downloads','(uuid)',sample_account,
        'SELECT downloads FROM downloads WHERE account_id=$1 AND day=current_date',
        'SELECT downloads FROM daily WHERE unit=''downloads'' AND account_id=$1 AND day=current_date');
END $$;
CREATE TEMP TABLE specs AS SELECT s.*,c.episodes,c.newest_at FROM heya_server.entity_specs s LEFT JOIN public.season_counts c ON c.season_id=s.id;
CREATE UNIQUE INDEX specs_season ON specs(id) INCLUDE(episodes,newest_at) WHERE kind='season';
ANALYZE specs;
DO $$
DECLARE ids text := format('(%L)', ARRAY(SELECT id FROM public.tv_seasons ORDER BY id LIMIT 100));
BEGIN
  PERFORM pg_temp.time_pair('season_merge','(uuid[])',ids,
    'SELECT season_id,episodes,newest_at FROM @season_counts WHERE season_id=ANY($1)',
    $q$SELECT id,episodes,newest_at FROM specs WHERE kind='season' AND id=ANY($1)$q$);
  PERFORM pg_temp.time_pair('season_all','(int)','(0)',
    'SELECT sum(episodes),max(newest_at) FROM @season_counts WHERE episodes>$1',
    $q$SELECT sum(episodes),max(newest_at) FROM specs WHERE kind='season' AND episodes>$1$q$);
END $$;
-- The common empty first page of the regular music walk (src/jobs/media.rs).
-- The version is taken from the copy. Never print stamps or identifiers.
DO $$
DECLARE
    args text := format('(%L,%L,%L,100)', '00000000-0000-0000-0000-000000000000', 'styles',
        (SELECT version FROM public.file_steps WHERE step='styles' GROUP BY version ORDER BY count(*) DESC LIMIT 1));
BEGIN
    PERFORM pg_temp.time_pair('music_walk','(uuid,text,text,int)',args,
        $q$SELECT missing.* FROM (
            SELECT f.library_id,f.id item_id,f.content_stamp stamp
            FROM @libraries l JOIN @libraries_config c ON c.library_id=l.id
              AND c.key='share_type' AND c.library_path_id IS NOT NULL
            JOIN @library_files f ON f.library_id=l.id AND f.library_path_id=c.library_path_id
            WHERE l.removed_at IS NULL AND l.kind='music'
              AND f.id>$1 AND f.status='ok' AND f.class='primary'
              AND NOT f.rescan_needed AND NOT f.inspection_pending AND NOT f.verification_needed
              AND NOT EXISTS (
                SELECT FROM (SELECT file_id,stamp FROM @file_steps
                  WHERE step=$2 AND version=$3 AND state<>'failed' OFFSET 0) d
                WHERE d.file_id=f.id AND d.stamp=f.content_stamp)
            OFFSET 0
          ) missing
          JOIN @library_files p ON p.id=missing.item_id AND p.probed_at IS NOT NULL
          WHERE EXISTS (SELECT FROM @file_streams s WHERE s.file_id=missing.item_id
            AND s.source='embedded' AND s.kind='audio')
          ORDER BY missing.item_id LIMIT $4$q$, NULL, 11);
END $$;
SELECT test,variant,percentile_disc(0.5) WITHIN GROUP (ORDER BY elapsed) AS median_ms,
       percentile_disc(0.95) WITHIN GROUP (ORDER BY elapsed) AS p95_ms,
       percentile_disc(0.5) WITHIN GROUP (ORDER BY blocks) AS median_blocks,
       sum(read_blocks) AS disk_blocks
FROM timings GROUP BY test,variant ORDER BY test,variant;
ROLLBACK;
