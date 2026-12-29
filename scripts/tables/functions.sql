-- Install only after copying and checking the snapshot. No historical trigger
-- may increment a counter, enqueue work or publish a change during transfer.
-- The four sections follow the same order as the server handoff.

-- 2A. Files, measurements and inventory. Additional writers go in 2a.sql.

CREATE FUNCTION heya_server.derive_file_library_scope()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    IF TG_TABLE_NAME = 'library_files' THEN
        SELECT root.library_id INTO NEW.library_id
        FROM library_paths AS root WHERE root.id = NEW.library_path_id;
    ELSE
        SELECT file.library_id INTO NEW.library_id
        FROM library_files AS file WHERE file.id = NEW.file_id;
    END IF;
    RETURN NEW;
END;
$function$;

CREATE FUNCTION heya_server.file_tempo_follows_tags()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    IF TG_OP <> 'INSERT' AND OLD.key = 'probe_music_tag_bpm' AND OLD.ordinal = 0 THEN
        DELETE FROM file_tempo WHERE file_id = OLD.file_id;
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.key = 'probe_music_tag_bpm' AND NEW.ordinal = 0
       AND tag_bpm(NEW.value) IS NOT NULL THEN
        INSERT INTO file_tempo(file_id, bpm) VALUES (NEW.file_id, tag_bpm(NEW.value))
        ON CONFLICT (file_id) DO UPDATE SET bpm = excluded.bpm;
    END IF;
    RETURN NULL;
END $function$;

CREATE FUNCTION heya_server.forget_marker_check()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    NEW.markers_checked_at := NULL;
    NEW.markers_check_failed := false;
    RETURN NEW;
END $function$;

CREATE TRIGGER entity_files_derive_scope BEFORE INSERT OR UPDATE OF file_id, library_id ON heya_server.entity_files FOR EACH ROW EXECUTE FUNCTION derive_file_library_scope();

CREATE TRIGGER library_files_derive_scope BEFORE INSERT OR UPDATE OF library_path_id, library_id ON heya_server.library_files FOR EACH ROW EXECUTE FUNCTION derive_file_library_scope();

CREATE TRIGGER file_details_bpm_added AFTER INSERT ON heya_server.file_details FOR EACH ROW WHEN ((new.key = 'probe_music_tag_bpm'::text)) EXECUTE FUNCTION file_tempo_follows_tags();

CREATE TRIGGER file_details_bpm_changed AFTER UPDATE ON heya_server.file_details FOR EACH ROW WHEN (((new.key = 'probe_music_tag_bpm'::text) OR (old.key = 'probe_music_tag_bpm'::text))) EXECUTE FUNCTION file_tempo_follows_tags();

CREATE TRIGGER file_details_bpm_removed AFTER DELETE ON heya_server.file_details FOR EACH ROW WHEN ((old.key = 'probe_music_tag_bpm'::text)) EXECUTE FUNCTION file_tempo_follows_tags();

CREATE TRIGGER library_files_forget_marker_check BEFORE UPDATE OF content_stamp ON heya_server.library_files FOR EACH ROW WHEN ((old.content_stamp IS DISTINCT FROM new.content_stamp)) EXECUTE FUNCTION forget_marker_check();


-- 2B. Catalog, ages, credits, matching and counts. Additional writers go in 2b.sql.

CREATE FUNCTION heya_server.entity_metadata_kind()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    -- An item never changes its kind.
    SELECT kind INTO NEW.kind FROM entities WHERE id = NEW.entity_id;
    RETURN NEW;
END $function$;

CREATE TRIGGER entity_metadata_kind BEFORE INSERT ON heya_server.entity_metadata FOR EACH ROW EXECUTE FUNCTION entity_metadata_kind();


-- Age limits are resolved inside the writing transaction.
CREATE FUNCTION heya_server.age_due_resolve()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    PERFORM set_title_ages(ARRAY[NEW.entity_id]);
    DELETE FROM age_due WHERE entity_id = NEW.entity_id;
    RETURN NULL;
END $function$;

CREATE FUNCTION heya_server.album_age_on_song()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    IF TG_OP = 'INSERT' THEN
        UPDATE heya_server.entities SET min_age = 0 WHERE id = NEW.parent_id AND min_age = 18;
    ELSE
        PERFORM set_album_ages(ARRAY[OLD.parent_id, NEW.parent_id]);
    END IF;
    RETURN NULL;
END $function$;

CREATE FUNCTION heya_server.all_title_ages()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    PERFORM set_title_ages(ARRAY(SELECT id FROM entities WHERE kind IN ('movie','series')));
    RETURN NULL;
END $function$;

CREATE FUNCTION heya_server.entity_age_due()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    INSERT INTO age_due(entity_id)
    SELECT DISTINCT id FROM unnest(ARRAY[OLD.entity_id, NEW.entity_id]) AS moved(id) ORDER BY id
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $function$;

CREATE FUNCTION heya_server.entity_age_on_write()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    IF NEW.kind IN ('season','episode') THEN
        -- Locked: a change of the show's age either waits for this row and then
        -- sees it, or is waited for and read.
        NEW.min_age := (SELECT min_age FROM entities WHERE id = NEW.parent_id FOR SHARE);
        IF TG_OP = 'UPDATE' AND NEW.kind = 'season' THEN
            UPDATE entities SET min_age = NEW.min_age
            WHERE parent_id = NEW.id AND kind = 'episode'
              AND min_age IS DISTINCT FROM NEW.min_age;
        END IF;
    ELSIF NEW.kind IN ('movie','series') THEN
        NEW.min_age := CASE WHEN TG_OP = 'INSERT' THEN NULL ELSE title_age(NEW.id, NEW.kind) END;
    ELSIF TG_OP = 'INSERT' OR NEW.kind NOT IN ('track','album') OR OLD.kind <> NEW.kind THEN
        NEW.min_age := 0;
    END IF;
    RETURN NEW;
END $function$;

CREATE FUNCTION heya_server.entity_ratings_added()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    INSERT INTO age_due(entity_id)
    SELECT DISTINCT entity_id FROM added WHERE (field_type='detail' AND key IN ('content_rating','certification'))
       OR (field_type='edit' AND key='content_rating')
    -- One order for all, so that two writers never wait for each other.
    ORDER BY entity_id
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $function$;

CREATE FUNCTION heya_server.entity_ratings_removed()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    INSERT INTO age_due(entity_id)
    SELECT DISTINCT entity_id FROM removed WHERE (field_type='detail' AND key IN ('content_rating','certification'))
       OR (field_type='edit' AND key='content_rating')
    ORDER BY entity_id
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $function$;

CREATE FUNCTION heya_server.set_album_ages(albums uuid[])
 RETURNS void
 LANGUAGE sql
 SET search_path = heya_server, pg_temp
AS $function$
    UPDATE heya_server.entities a SET min_age = n.age
    FROM (SELECT b.id, (CASE WHEN count(t.id) > 0 AND bool_and(coalesce(t.min_age, 0) >= 18)
                             THEN 18 ELSE 0 END)::smallint AS age
          FROM heya_server.entities b
          LEFT JOIN heya_server.entities t ON t.parent_id = b.id AND t.kind = 'track'
          WHERE b.id = ANY(albums) AND b.kind = 'album' GROUP BY b.id) n
    WHERE a.id = n.id AND a.min_age IS DISTINCT FROM n.age
$function$;

CREATE FUNCTION heya_server.set_explicit(songs uuid[], marked uuid[], who text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
DECLARE
    albums uuid[];
BEGIN
    DELETE FROM explicit_songs x
    WHERE x.entity_id = ANY(songs) AND x.source = who AND NOT x.entity_id = ANY(marked);
    INSERT INTO explicit_songs(entity_id, source)
    SELECT e.id, who FROM heya_server.entities e
    WHERE e.id = ANY(songs) AND e.id = ANY(marked) AND e.kind = 'track'
    ORDER BY e.id
    ON CONFLICT DO NOTHING;
    WITH wanted AS (
        SELECT e.id, (CASE WHEN EXISTS (SELECT FROM explicit_songs x WHERE x.entity_id = e.id)
                           THEN 18 ELSE 0 END)::smallint AS age
        FROM heya_server.entities e WHERE e.id = ANY(songs) AND e.kind = 'track'
    ), changed AS (
        UPDATE heya_server.entities e SET min_age = w.age FROM wanted w
        WHERE e.id = w.id AND e.min_age IS DISTINCT FROM w.age
        RETURNING e.parent_id
    )
    SELECT array_agg(DISTINCT parent_id) INTO albums FROM changed;
    IF albums IS NOT NULL THEN
        PERFORM set_album_ages(albums);
    END IF;
END $function$;

CREATE FUNCTION heya_server.set_title_ages(titles uuid[])
 RETURNS void
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
DECLARE
    moved bigint;
    total bigint := 0;
BEGIN
    UPDATE entities e SET min_age = t.age
    FROM (SELECT id, title_age(id, kind) AS age FROM entities
          WHERE id = ANY(titles) AND kind IN ('movie','series')) t
    WHERE e.id = t.id AND e.min_age IS DISTINCT FROM t.age;
    GET DIAGNOSTICS moved = ROW_COUNT;
    total := total + moved;
    UPDATE entities s SET min_age = t.min_age FROM entities t
    WHERE s.parent_id = ANY(titles) AND t.id = s.parent_id AND t.kind = 'series'
      AND s.kind IN ('season','episode') AND s.min_age IS DISTINCT FROM t.min_age;
    GET DIAGNOSTICS moved = ROW_COUNT;
    total := total + moved;
    UPDATE entities x SET min_age = s.min_age FROM entities s
    WHERE s.parent_id = ANY(titles) AND s.kind = 'season' AND x.parent_id = s.id
      AND x.kind = 'episode' AND x.min_age IS DISTINCT FROM s.min_age;
    GET DIAGNOSTICS moved = ROW_COUNT;
    total := total + moved;
    IF total > 0 THEN
        INSERT INTO profile_pending (account_id, section)
        SELECT a.id, part FROM accounts a
        CROSS JOIN unnest(ARRAY['saved', 'loved', 'loved_albums', 'loved_artists', 'reactions',
            'playlists', 'lists', 'book_bookmarks', 'audio_bookmarks', 'queue', 'progress',
            'history']) part
        WHERE a.max_age IS NOT NULL;
    END IF;
END $function$;

CREATE CONSTRAINT TRIGGER age_due_resolve AFTER INSERT ON heya_server.age_due DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION age_due_resolve();

CREATE TRIGGER config_rating_country_set AFTER INSERT OR UPDATE ON heya_server.config FOR EACH ROW WHEN (((new.key = 'rating_country'::text) AND (new.account_id IS NULL))) EXECUTE FUNCTION all_title_ages();

CREATE TRIGGER config_rating_country_unset AFTER DELETE ON heya_server.config FOR EACH ROW WHEN (((old.key = 'rating_country'::text) AND (old.account_id IS NULL))) EXECUTE FUNCTION all_title_ages();

CREATE TRIGGER entities_age_moved BEFORE UPDATE OF kind, parent_id ON heya_server.entities FOR EACH ROW WHEN (((old.kind IS DISTINCT FROM new.kind) OR (old.parent_id IS DISTINCT FROM new.parent_id))) EXECUTE FUNCTION entity_age_on_write();

CREATE TRIGGER entities_age_new BEFORE INSERT ON heya_server.entities FOR EACH ROW WHEN ((new.kind = ANY (ARRAY['movie'::text, 'series'::text, 'season'::text, 'episode'::text]))) EXECUTE FUNCTION entity_age_on_write();

CREATE TRIGGER entities_album_age_moved AFTER UPDATE OF parent_id ON heya_server.entities FOR EACH ROW WHEN (((new.kind = 'track'::text) AND (old.parent_id IS DISTINCT FROM new.parent_id))) EXECUTE FUNCTION album_age_on_song();

CREATE TRIGGER entities_album_age_new AFTER INSERT ON heya_server.entities FOR EACH ROW WHEN (((new.kind = 'track'::text) AND (new.parent_id IS NOT NULL))) EXECUTE FUNCTION album_age_on_song();

CREATE TRIGGER fields_age_added AFTER INSERT ON heya_server.entity_fields
    REFERENCING NEW TABLE AS added FOR EACH STATEMENT EXECUTE FUNCTION entity_ratings_added();

CREATE TRIGGER fields_age_removed AFTER DELETE ON heya_server.entity_fields
    REFERENCING OLD TABLE AS removed FOR EACH STATEMENT EXECUTE FUNCTION entity_ratings_removed();

CREATE TRIGGER fields_age_changed AFTER UPDATE ON heya_server.entity_fields
    FOR EACH ROW WHEN (
        (OLD.field_type='detail' AND OLD.key IN ('content_rating','certification'))
        OR (NEW.field_type='detail' AND NEW.key IN ('content_rating','certification'))
        OR (OLD.field_type='edit' AND OLD.key='content_rating')
        OR (NEW.field_type='edit' AND NEW.key='content_rating')
    ) EXECUTE FUNCTION entity_age_due();

-- 2C. Accounts, progress, lists, playback and deferred profile revisions. Additional writers go in 2c.sql.

CREATE FUNCTION heya_server.app_password_forget()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    DELETE FROM app_passwords WHERE session_id = NEW.id;
    RETURN NULL;
END
$function$;

CREATE FUNCTION heya_server.play_kind()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    NEW.kind := (SELECT kind FROM entities WHERE id = NEW.entity_id);
    RETURN NEW;
END $function$;

CREATE FUNCTION heya_server.require_active_library()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
DECLARE
    removed timestamptz;
    current_stamp text;
BEGIN
    -- These locks serialize new grants and tickets with library retirement.
    IF TG_TABLE_NAME = 'playbacks' THEN
        SELECT library.removed_at, file.content_stamp INTO removed, current_stamp
        FROM library_files AS file
        JOIN library_paths AS root ON root.id = file.library_path_id
        JOIN libraries AS library ON library.id = root.library_id
        WHERE file.id = NEW.file_id
        FOR KEY SHARE OF library, file;

        IF FOUND AND current_stamp IS DISTINCT FROM NEW.file_stamp THEN
            RAISE EXCEPTION 'ticket does not match the current file stamp' USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        SELECT removed_at INTO removed FROM libraries WHERE id = NEW.library_id FOR SHARE;
    END IF;

    IF removed IS NOT NULL THEN
        RAISE EXCEPTION 'library is being removed' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END;
$function$;

CREATE FUNCTION heya_server.revoke_removed_library_access()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path = heya_server, pg_temp
AS $function$
BEGIN
    IF NEW.removed_at IS NULL THEN
        RAISE EXCEPTION 'a library pending purge cannot be restored' USING ERRCODE = 'check_violation';
    END IF;
    IF OLD.removed_at IS NOT NULL THEN
        RETURN NULL;
    END IF;

    DELETE FROM library_access WHERE library_id = NEW.id;
    DELETE FROM playbacks AS playback
    USING library_files AS file, library_paths AS root
    WHERE playback.file_id = file.id AND file.library_path_id = root.id AND root.library_id = NEW.id;
    RETURN NULL;
END;
$function$;

CREATE TRIGGER account_sessions_forget_password AFTER UPDATE OF revoked_at ON heya_server.account_sessions FOR EACH ROW WHEN (((old.revoked_at IS NULL) AND (new.revoked_at IS NOT NULL))) EXECUTE FUNCTION app_password_forget();

CREATE TRIGGER libraries_revoke_access AFTER UPDATE OF removed_at ON heya_server.libraries FOR EACH ROW WHEN ((old.removed_at IS DISTINCT FROM new.removed_at)) EXECUTE FUNCTION revoke_removed_library_access();

CREATE TRIGGER library_access_active BEFORE INSERT OR UPDATE OF library_id ON heya_server.library_access FOR EACH ROW EXECUTE FUNCTION require_active_library();

CREATE TRIGGER play_events_kind BEFORE INSERT OR UPDATE OF entity_id ON heya_server.play_events FOR EACH ROW EXECUTE FUNCTION play_kind();

CREATE TRIGGER playbacks_library_active BEFORE INSERT OR UPDATE OF file_id, file_stamp ON heya_server.playbacks FOR EACH ROW EXECUTE FUNCTION require_active_library();


-- Count each changed section once, including age changes above.
CREATE FUNCTION heya_server.profile_count() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    WITH done AS (
        DELETE FROM profile_pending WHERE tx = pg_current_xact_id() RETURNING account_id, section
    )
    INSERT INTO revisions (scope, account_id, section)
    SELECT DISTINCT 'profile', d.account_id, d.section
    FROM done d JOIN accounts a ON a.id = d.account_id ORDER BY 2, 3
    ON CONFLICT (account_id, section) WHERE scope = 'profile'
    DO UPDATE SET revision = revisions.revision + 1;
    RETURN NULL;
END;
$$;

CREATE CONSTRAINT TRIGGER profile_counted AFTER INSERT ON heya_server.profile_pending
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION profile_count();

-- 2D. Administration, tasks and reporting. Additional writers go in 2d.sql.
