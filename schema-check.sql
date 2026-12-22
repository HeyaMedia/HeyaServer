\set ON_ERROR_STOP on

BEGIN READ ONLY;
SET LOCAL search_path TO pg_catalog;

DO $schema_check$
DECLARE
    failures text;
BEGIN
    WITH RECURSIVE
    expected_tables (table_name) AS (
        -- The 37 application tables in the workspace's TABLES.md.
        VALUES
            ('account_sessions'), ('accounts'), ('audit_log'), ('config'),
            ('credits'), ('entities'), ('entities_details'), ('entity_files'),
            ('entity_metadata'), ('entity_overrides'), ('entity_progress'),
            ('file_segments'), ('file_streams'), ('libraries'), ('libraries_config'),
            ('library_access'), ('library_files'), ('library_files_details'),
            ('library_paths'), ('list_items'), ('lists'), ('metadata_sync'),
            ('music_albums'), ('music_artists'), ('music_credits'), ('music_tracks'),
            ('people'), ('playback_sessions'), ('podcast_state'), ('radio_stations'),
            ('scan_checkpoints'), ('service_status'), ('sonic_analysis'), ('task_runs'),
            ('tv_episodes'), ('tv_seasons'), ('tv_series')
    ),
    application_tables AS (
        SELECT c.oid, n.nspname AS schema_name, c.relname AS table_name,
               format('%I.%I', n.nspname, c.relname) AS qualified_name
        FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind IN ('r', 'p', 'f')
          AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'
          AND c.relname <> '_sqlx_migrations' AND c.relname !~ '^river_'
    ),
    application_columns AS (
        SELECT t.oid AS table_oid, t.qualified_name,
               a.attnum, a.attname, a.atttypid, a.attcollation,
               -- A stored literal kind enforces the type of the referenced row.
               -- It cannot narrow an index lookup within the referencing table.
               coalesce(a.attgenerated = 's' AND a.attname ~ '(^|_)kind$' AND
                   pg_get_expr(d.adbin, d.adrelid) ~ '^''[a-z]+''::text$', false) AS fixed_kind
        FROM application_tables t
        JOIN pg_attribute a ON a.attrelid = t.oid
        LEFT JOIN pg_attrdef d ON d.adrelid = t.oid AND d.adnum = a.attnum AND a.attgenerated = 's'
        WHERE a.attnum > 0 AND NOT a.attisdropped
    ),
    column_types (table_oid, attnum, type_oid) AS (
        SELECT table_oid, attnum, atttypid
        FROM application_columns
        UNION ALL
        -- Unwrap domains and arrays in either order, including nested domains.
        SELECT ct.table_oid, ct.attnum, coalesce(nullif(t.typbasetype, 0), t.typelem)
        FROM column_types ct
        JOIN pg_type t ON t.oid = ct.type_oid
        WHERE t.typbasetype <> 0 OR t.typelem <> 0
    ),
    foreign_keys AS (
        SELECT c.oid, c.conrelid, c.conname, c.conkey, c.conpfeqop, t.qualified_name
        FROM pg_constraint c
        JOIN application_tables t ON t.oid = c.conrelid
        WHERE c.contype = 'f'
    ),
    foreign_key_columns AS (
        SELECT fk.oid AS constraint_oid, a.attnum, a.attname, a.attcollation, a.fixed_kind,
               comparison.oprcom AS lookup_operator, implementation.proisstrict
        FROM foreign_keys fk
        CROSS JOIN LATERAL unnest(fk.conkey, fk.conpfeqop) AS k(attnum, comparison_oid)
        JOIN application_columns a ON a.table_oid = fk.conrelid AND a.attnum = k.attnum
        JOIN pg_operator comparison ON comparison.oid = k.comparison_oid
        JOIN pg_proc implementation ON implementation.oid = comparison.oprcode
    ),
    required_prefix AS (
        SELECT constraint_oid, count(*) FILTER (WHERE NOT fixed_kind)::integer AS width
        FROM foreign_key_columns GROUP BY constraint_oid
    ),
    violations (message) AS (
        SELECT format('Missing table public.%I', e.table_name)
        FROM expected_tables e
        WHERE NOT EXISTS (
            SELECT 1 FROM application_tables t
            WHERE t.schema_name = 'public' AND t.table_name = e.table_name
        )
        UNION ALL
        SELECT format('Unexpected table %s', t.qualified_name)
        FROM application_tables t
        WHERE t.schema_name <> 'public' OR NOT EXISTS (
            SELECT 1 FROM expected_tables e WHERE e.table_name = t.table_name
        )
        UNION ALL
        SELECT format('JSON/JSONB column %s.%I (%s)', a.qualified_name, a.attname,
                      format_type(a.atttypid, NULL))
        FROM application_columns a
        -- The rules of a smart playlist are the one approved JSON value.
        WHERE (a.qualified_name, a.attname::text) <> ('lists', 'rules')
          AND (a.qualified_name, a.attname::text) <> ('public.lists', 'rules')
          AND EXISTS (
            SELECT 1 FROM column_types ct
            WHERE ct.table_oid = a.table_oid AND ct.attnum = a.attnum
              AND ct.type_oid IN ('json'::regtype, 'jsonb'::regtype)
        )
        UNION ALL
        SELECT format('Missing foreign key for %s.%I', a.qualified_name, a.attname)
        FROM application_columns a
        WHERE a.attname ~ '_id$' AND NOT EXISTS (
            SELECT 1 FROM foreign_keys fk
            WHERE fk.conrelid = a.table_oid AND a.attnum = ANY (fk.conkey)
        )
        UNION ALL
        SELECT format('Missing usable leading index for %s constraint %I (%s)',
                      fk.qualified_name, fk.conname, pg_get_constraintdef(fk.oid))
        FROM foreign_keys fk
        JOIN required_prefix required ON required.constraint_oid = fk.oid
        WHERE NOT EXISTS (
            SELECT 1
            FROM pg_index i
            WHERE i.indrelid = fk.conrelid
              AND i.indisvalid AND i.indisready AND i.indislive
              AND i.indnkeyatts >= required.width
              -- Equality covers all FK columns, so their order in the prefix may differ.
              -- Check the key positions and their operator families, skipping INCLUDE columns.
              AND NOT EXISTS (
                  SELECT 1 FROM foreign_key_columns col
                  WHERE col.constraint_oid = fk.oid AND NOT col.fixed_kind AND NOT EXISTS (
                      SELECT 1
                      FROM generate_series(0, required.width - 1) AS prefix(pos)
                      JOIN pg_opclass opclass ON opclass.oid = i.indclass[prefix.pos]
                      JOIN pg_amop op ON op.amopfamily = opclass.opcfamily
                      WHERE i.indkey[prefix.pos] = col.attnum
                        AND i.indcollation[prefix.pos] = col.attcollation
                        AND op.amopopr = col.lookup_operator AND op.amoppurpose = 's'
                  )
              )
              -- A strict comparison proves a plain FK column is non-null.
              -- Allow conjunctions of those null tests as partial predicates.
              AND (i.indpred IS NULL OR NOT EXISTS (
                  SELECT 1 FROM unnest(string_to_array(pg_get_expr(i.indpred, i.indrelid), ') AND ('))
                      AS predicate(clause)
                  WHERE NOT EXISTS (
                      SELECT 1 FROM foreign_key_columns col
                      WHERE col.constraint_oid = fk.oid AND col.proisstrict
                        AND btrim(predicate.clause, '()') = format('%I IS NOT NULL', col.attname)
                  )
              ))
        )
    )
    SELECT string_agg(message, E'\n' ORDER BY message) INTO failures
    FROM violations;

    IF failures IS NOT NULL THEN
        RAISE EXCEPTION USING MESSAGE = 'Heya schema check failed', DETAIL = failures;
    END IF;
END;
$schema_check$;

COMMIT;
\echo Heya schema check passed.
