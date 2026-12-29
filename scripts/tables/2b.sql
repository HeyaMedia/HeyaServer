-- 2B. Keep catalog counts and pending work in the transaction that changed the item.

CREATE FUNCTION heya_server.entity_copies_note() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, changed_id)
    VALUES ('copies', (to_jsonb(CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END) ->> TG_ARGV[0])::uuid)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.entity_copies_refresh(changed uuid[]) RETURNS void LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
DECLARE
    affected uuid[];
    records uuid[];
BEGIN
    SELECT array_agg(id) INTO affected FROM (
        SELECT unnest(changed) AS id
        UNION SELECT e.id FROM entities e WHERE e.parent_id = ANY(changed)) x;
    SELECT array_agg(id) INTO affected FROM (
        SELECT unnest(affected) AS id
        UNION SELECT other.entity_id FROM entity_copies own JOIN entity_copies other USING (group_id)
              WHERE own.entity_id = ANY(affected)) x;
    SELECT array_agg(DISTINCT provider_entity_key) INTO records FROM entity_metadata
        WHERE entity_id = ANY(affected) AND match_state = 'ready';
    WITH members AS (
        SELECT e.id, first_value(e.id) OVER same AS group_id, count(*) OVER same AS copies
        FROM entity_metadata m JOIN entities e ON e.id = m.entity_id
        LEFT JOIN entity_metadata p ON p.entity_id = e.parent_id AND p.match_state = 'ready'
        LEFT JOIN entity_specs s ON s.id = e.id AND s.kind = e.kind
            AND s.kind IN ('track', 'series', 'season', 'episode')
        WHERE m.match_state = 'ready' AND m.provider_entity_key = ANY(records)
        -- A recording can be on several albums, or on one of them twice. Those
        -- stay apart: a copy has the same place under the same parent record.
        WINDOW same AS (PARTITION BY e.kind, m.provider_entity_key, coalesce(p.provider_entity_key, e.parent_id),
            CASE WHEN s.kind = 'series' THEN s.anime END,
            CASE WHEN s.kind = 'season' THEN s.season_number END,
            CASE WHEN s.kind = 'episode' THEN s.episode_number END,
            CASE WHEN s.kind = 'track' THEN s.disc_number END,
            CASE WHEN s.kind = 'track' THEN s.track_number END
            ORDER BY e.id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)
    ), gone AS (
        DELETE FROM entity_copies c
        WHERE (c.entity_id = ANY(affected) OR c.entity_id IN (SELECT id FROM members))
          AND NOT EXISTS (SELECT FROM members m WHERE m.id = c.entity_id AND m.copies > 1)
    )
    INSERT INTO entity_copies AS c (entity_id, group_id) SELECT id, group_id FROM members WHERE copies > 1
    ON CONFLICT (entity_id) DO UPDATE SET group_id = excluded.group_id
        WHERE c.group_id <> excluded.group_id;
END $$;

CREATE FUNCTION heya_server.entity_copies_fill() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    SELECT e.library_id, e.kind, e.available, e.lossless,
           EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id = e.id AND m.document_key IS NOT NULL)
        INTO NEW.library_id, NEW.kind, NEW.available, NEW.lossless, NEW.documented
        FROM entities e WHERE e.id = NEW.entity_id;
    RETURN NEW;
END $$;

CREATE FUNCTION heya_server.entity_copies_follow_item() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    UPDATE entity_copies SET library_id = NEW.library_id, kind = NEW.kind,
        available = NEW.available, lossless = NEW.lossless WHERE entity_id = NEW.id;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.entity_copies_follow_record() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    UPDATE entity_copies SET documented = NEW.document_key IS NOT NULL WHERE entity_id = NEW.entity_id;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.library_counts_note() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    IF TG_OP <> 'INSERT' AND OLD.available THEN
        INSERT INTO library_deltas(measure, library_id, kind, items, roots)
            SELECT 'titles', OLD.library_id, OLD.kind, -1, -(OLD.parent_id IS NULL)::int
            -- The library itself can be on its way out.
            WHERE TG_OP <> 'DELETE' OR EXISTS (SELECT FROM libraries WHERE id = OLD.library_id);
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.available THEN
        INSERT INTO library_deltas(measure, library_id, kind, items, roots)
            VALUES ('titles', NEW.library_id, NEW.kind, 1, (NEW.parent_id IS NULL)::int);
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.barcode_due_note() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, entity_id)
    SELECT 'barcode', entity_id FROM changed
    WHERE kind = 'album' AND match_state IN ('needs_review','no_match')
      AND provider_entity_key IS NULL
    ORDER BY entity_id
    ON CONFLICT (entity_id) WHERE queue = 'barcode' DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.music_credits_note() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, entity_id)
    SELECT 'credits', e.id FROM (SELECT DISTINCT entity_id FROM changed) c
    JOIN entities e ON e.id = c.entity_id
    ORDER BY e.id
    ON CONFLICT (entity_id) WHERE queue = 'credits' DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;

-- A credit can move between items. Rebuild both and let the deletion
-- triggers on credit_entries retain the old spellings for the recount.
CREATE FUNCTION heya_server.music_credits_reassigned() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, entity_id)
    SELECT 'credits', e.id FROM (
        SELECT entity_id FROM previous UNION SELECT entity_id FROM changed
    ) c JOIN entities e ON e.id = c.entity_id
    ORDER BY e.id
    ON CONFLICT (entity_id) WHERE queue = 'credits' DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.music_credits_moved() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, entity_id)
    WITH moved AS (
        SELECT n.id, n.kind FROM changed n JOIN previous o ON o.id = n.id
        WHERE n.kind IN ('artist','album','track')
          AND (o.available, o.parent_id, o.library_id)
              IS DISTINCT FROM (n.available, n.parent_id, n.library_id))
    SELECT 'credits', id FROM (
        SELECT id FROM moved
        UNION
        SELECT t.id FROM moved m JOIN entities t ON t.parent_id = m.id AND t.kind = 'track'
        WHERE m.kind = 'album') items
    ORDER BY id
    ON CONFLICT (entity_id) WHERE queue = 'credits' DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.music_credits_artist_id() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, entity_id)
    SELECT 'credits', e.id FROM (SELECT DISTINCT entity_id FROM changed WHERE field_type = 'detail' AND key = 'musicbrainz') c
    JOIN entities e ON e.id = c.entity_id AND e.kind = 'artist'
    ORDER BY e.id
    ON CONFLICT (entity_id) WHERE queue = 'credits' DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;

-- Moving or replacing a MusicBrainz detail also changes the artist that lost it.
CREATE FUNCTION heya_server.music_credits_artist_changed() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, entity_id)
    SELECT 'credits', e.id FROM (
        SELECT entity_id FROM previous WHERE field_type = 'detail' AND key = 'musicbrainz'
        UNION
        SELECT entity_id FROM changed WHERE field_type = 'detail' AND key = 'musicbrainz'
    ) c JOIN entities e ON e.id = c.entity_id AND e.kind = 'artist'
    ORDER BY e.id
    ON CONFLICT (entity_id) WHERE queue = 'credits' DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.music_person_credits_gone() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, work, folded, mbid)
    SELECT DISTINCT 'credit_names', false, folded, mbid FROM removed WHERE entry_type = 'person';
    INSERT INTO work(queue, folded)
    SELECT DISTINCT 'names', folded FROM removed WHERE entry_type = 'person';
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.music_work_credits_gone() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, work, folded, mbid)
    SELECT DISTINCT 'credit_names', true, folded, mbid FROM removed WHERE entry_type = 'work';
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.music_credits_library() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    IF NEW.removed_at IS NULL THEN
        INSERT INTO work(queue, entity_id)
        SELECT 'credits', id FROM entities WHERE library_id = NEW.id AND kind IN ('album','track')
        ORDER BY id
        ON CONFLICT (entity_id) WHERE queue = 'credits' DO UPDATE SET entity_id = excluded.entity_id;
    ELSE
        DELETE FROM credit_entries WHERE entry_type = 'person' AND library_id = NEW.id;
        DELETE FROM credit_entries WHERE entry_type = 'work' AND library_id = NEW.id;
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.genre_counts_detail() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    IF TG_OP <> 'INSERT' AND (OLD.field_type = 'detail' AND OLD.key = 'genre') AND octet_length(OLD.value) <= 2500 THEN
        INSERT INTO library_deltas(measure, library_id, kind, genre, items)
            SELECT 'genre', library_id, kind, OLD.value, -1 FROM entities
            WHERE id = OLD.entity_id AND available;
    END IF;
    IF TG_OP <> 'DELETE' AND (NEW.field_type = 'detail' AND NEW.key = 'genre') AND octet_length(NEW.value) <= 2500 THEN
        INSERT INTO library_deltas(measure, library_id, kind, genre, items)
            SELECT 'genre', library_id, kind, NEW.value, 1 FROM entities
            WHERE id = NEW.entity_id AND available;
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.genre_counts_item() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    IF OLD.available THEN
        INSERT INTO library_deltas(measure, library_id, kind, genre, items)
            SELECT 'genre', OLD.library_id, OLD.kind, value, -1 FROM entity_fields
            WHERE field_type = 'detail' AND entity_id = OLD.id AND key = 'genre' AND octet_length(value) <= 2500
              -- The library itself can be on its way out.
              AND EXISTS (SELECT FROM libraries WHERE id = OLD.library_id);
    END IF;
    IF TG_OP = 'UPDATE' AND NEW.available THEN
        INSERT INTO library_deltas(measure, library_id, kind, genre, items)
            SELECT 'genre', NEW.library_id, NEW.kind, value, 1 FROM entity_fields
            WHERE field_type = 'detail' AND entity_id = NEW.id AND key = 'genre' AND octet_length(value) <= 2500;
    END IF;
    RETURN CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END;
END $$;

CREATE FUNCTION heya_server.genre_spelled() RETURNS trigger LANGUAGE plpgsql
SET enable_seqscan = off
SET search_path = heya_server, pg_temp AS $$
DECLARE
    parts text[];
BEGIN
    IF octet_length(NEW.value) > 2500 THEN
        RETURN NEW;
    END IF;
    -- An upsert comes here again with the value that the insert step made.
    IF TG_OP = 'UPDATE' OR pg_trigger_depth() > 1 THEN
        NEW.value := heya_genre(NEW.value);
    ELSE
        parts := heya_genre_parts(NEW.value);
        -- What an earlier value of this row added.
        DELETE FROM entity_fields WHERE field_type = 'detail' AND entity_id = NEW.entity_id AND key = 'genre'
            AND ordinal = ANY (ARRAY(SELECT NEW.ordinal + 200 * k FROM generate_series(1, 19) k));
        IF cardinality(parts) = 0 THEN
            -- A tag that no longer names a genre takes its row along.
            DELETE FROM entity_fields
                WHERE field_type = 'detail' AND entity_id = NEW.entity_id AND key = 'genre' AND ordinal = NEW.ordinal
                  AND NEW.ordinal < 5000;
            RETURN NULL;
        END IF;
        NEW.value := heya_genre(parts[1]);
        IF cardinality(parts) > 1 THEN
            INSERT INTO entity_fields(field_type, entity_id, key, ordinal, value)
                SELECT 'detail', NEW.entity_id, 'genre', NEW.ordinal + 200 * (n - 1)::int, part
                FROM unnest(parts) WITH ORDINALITY x(part, n) WHERE n > 1
                ON CONFLICT (entity_id, key, ordinal) WHERE field_type = 'detail' DO UPDATE SET value = excluded.value;
        END IF;
    END IF;
    -- The item has it already, further in front.
    IF NEW.ordinal > 0 AND EXISTS (SELECT FROM entity_fields d WHERE d.field_type = 'detail' AND d.entity_id = NEW.entity_id
               AND d.key = 'genre' AND d.value = NEW.value AND d.ordinal < NEW.ordinal) THEN
        RETURN CASE WHEN TG_OP = 'INSERT' THEN NULL ELSE NEW END;
    END IF;
    RETURN NEW;
END $$;

CREATE FUNCTION heya_server.album_labels_song() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, album_id)
        SELECT 'labels', a.id FROM (SELECT OLD.parent_id AS id
            UNION SELECT CASE WHEN TG_OP = 'UPDATE' THEN NEW.parent_id END) a
        WHERE a.id IS NOT NULL;
    RETURN CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END;
END $$;

CREATE FUNCTION heya_server.album_labels_fold() RETURNS void LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
DECLARE
    albums uuid[];
BEGIN
    IF NOT EXISTS (SELECT FROM work WHERE queue = 'labels') THEN
        RETURN;
    END IF;
    PERFORM pg_advisory_xact_lock(hashtextextended('album_labels', 0));
    WITH taken AS (DELETE FROM work WHERE queue = 'labels' RETURNING album_id)
        SELECT array_agg(DISTINCT album_id) INTO albums FROM taken;
    -- An album that is being deleted is waited for and then left out, so that
    -- the reader gets no error. Locked before any row that goes with it.
    PERFORM FROM entities WHERE id = ANY(albums) ORDER BY id FOR KEY SHARE;
    DELETE FROM entity_facets WHERE facet = 'label' AND entity_id = ANY(albums);
    INSERT INTO entity_facets(facet, entity_id, label, name, main)
        SELECT 'label', tag.album_id, tag.label, tag.name,
            row_number() OVER (PARTITION BY tag.album_id ORDER BY tag.key, tag.track_id) = 1
        FROM unnest(albums) AS due(id)
        CROSS JOIN LATERAL (
            SELECT DISTINCT ON (v.label) v.* FROM album_label_tags v
            WHERE v.album_id = due.id AND v.label <> ''
            ORDER BY v.label, v.key, v.track_id
        ) tag;
END $$;

CREATE FUNCTION heya_server.entities_unlisted_new() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, entity_id) SELECT 'unlisted', id FROM added ORDER BY id
        ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.entities_unlisted_listed() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    DELETE FROM work u USING added a WHERE u.queue = 'unlisted' AND u.entity_id = a.entity_id;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.entities_unlisted_again() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    -- The title itself can be on its way out.
    INSERT INTO work(queue, entity_id)
        SELECT 'unlisted', e.id FROM removed r JOIN entities e ON e.id = r.entity_id ORDER BY e.id
        ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.letter_counts_added() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO library_deltas(measure, library_id, kind, first, items)
        SELECT 'letter', library_id, kind, left(sort_title, 1), count(*) FROM added
        WHERE available GROUP BY 2, 3, 4;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.letter_counts_removed() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO library_deltas(measure, library_id, kind, first, items)
        SELECT 'letter', library_id, kind, left(sort_title, 1), -count(*) FROM removed
        -- The library itself can be on its way out.
        WHERE available AND library_id IN (SELECT id FROM libraries) GROUP BY 2, 3, 4;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.letter_counts_changed() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    IF OLD.available THEN
        INSERT INTO library_deltas(measure, library_id, kind, first, items)
            VALUES ('letter', OLD.library_id, OLD.kind, left(OLD.sort_title, 1), -1);
    END IF;
    IF NEW.available THEN
        INSERT INTO library_deltas(measure, library_id, kind, first, items)
            VALUES ('letter', NEW.library_id, NEW.kind, left(NEW.sort_title, 1), 1);
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.season_counts_refresh(seasons uuid[]) RETURNS void LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO season_counts AS c (season_id)
        SELECT id FROM entities WHERE id = ANY(seasons) AND kind = 'season' ORDER BY id
        ON CONFLICT (season_id) DO UPDATE SET episodes = c.episodes;
    UPDATE season_counts c SET episodes = n.episodes, newest_at = n.newest_at
        FROM unnest(seasons) AS s(id)
        CROSS JOIN LATERAL (SELECT count(*) AS episodes, max(e.added_at) AS newest_at
            FROM entities e WHERE e.parent_id = s.id AND e.kind = 'episode' AND e.available
            OFFSET 0) n
        WHERE c.season_id = s.id AND (c.episodes, c.newest_at) IS DISTINCT FROM (n.episodes, n.newest_at);
END $$;

CREATE FUNCTION heya_server.season_counts_added() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
DECLARE seasons uuid[];
BEGIN
    -- A season can come after its episodes.
    SELECT array_agg(DISTINCT CASE kind WHEN 'episode' THEN parent_id ELSE id END) INTO seasons
        FROM added WHERE kind IN ('season', 'episode');
    IF seasons IS NOT NULL THEN PERFORM season_counts_refresh(seasons); END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.season_counts_removed() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
DECLARE seasons uuid[];
BEGIN
    SELECT array_agg(DISTINCT parent_id) INTO seasons FROM removed WHERE kind = 'episode';
    IF seasons IS NOT NULL THEN PERFORM season_counts_refresh(seasons); END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.season_counts_changed() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
DECLARE seasons uuid[];
BEGIN
    SELECT array_agg(DISTINCT s.id) INTO seasons
        FROM previous o JOIN changed n USING (id)
        CROSS JOIN LATERAL (VALUES (o.parent_id, o.kind), (n.parent_id, n.kind)) AS s(id, kind)
        WHERE s.kind = 'episode'
          AND (o.parent_id, o.kind, o.available, o.added_at)
              IS DISTINCT FROM (n.parent_id, n.kind, n.available, n.added_at);
    IF seasons IS NOT NULL THEN PERFORM season_counts_refresh(seasons); END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.title_streams_item() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        INSERT INTO work(queue, changed_id) VALUES ('streams', NEW.id);
    END IF;
    -- The show that it was in.
    IF OLD.parent_id IS NOT NULL AND (TG_OP = 'DELETE' OR OLD.parent_id IS DISTINCT FROM NEW.parent_id) THEN
        INSERT INTO work(queue, changed_id) VALUES ('streams', OLD.parent_id);
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.music_collections_album() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    IF TG_OP <> 'DELETE' AND NEW.parent_id IS NOT NULL THEN
        INSERT INTO work(queue, artist_id) VALUES ('collections', NEW.parent_id);
    END IF;
    IF TG_OP <> 'INSERT' AND OLD.parent_id IS NOT NULL
        AND (TG_OP = 'DELETE' OR OLD.parent_id IS DISTINCT FROM NEW.parent_id) THEN
        INSERT INTO work(queue, artist_id) VALUES ('collections', OLD.parent_id);
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION heya_server.music_collections_artist() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, artist_id) VALUES ('collections', NEW.id);
    RETURN NULL;
END $$;

CREATE TRIGGER entity_metadata_copies_added AFTER INSERT ON heya_server.entity_metadata
    FOR EACH ROW WHEN (NEW.match_state = 'ready') EXECUTE FUNCTION entity_copies_note('entity_id');

CREATE TRIGGER entity_metadata_copies_changed AFTER UPDATE OF match_state, provider_entity_key ON heya_server.entity_metadata
    FOR EACH ROW WHEN ((OLD.match_state = 'ready' OR NEW.match_state = 'ready')
        AND (OLD.match_state, OLD.provider_entity_key) IS DISTINCT FROM (NEW.match_state, NEW.provider_entity_key))
    EXECUTE FUNCTION entity_copies_note('entity_id');

CREATE TRIGGER entity_metadata_copies_removed AFTER DELETE ON heya_server.entity_metadata
    FOR EACH ROW WHEN (OLD.match_state = 'ready') EXECUTE FUNCTION entity_copies_note('entity_id');

CREATE TRIGGER entities_copies_moved AFTER UPDATE OF parent_id ON heya_server.entities
    FOR EACH ROW WHEN (OLD.parent_id IS DISTINCT FROM NEW.parent_id) EXECUTE FUNCTION entity_copies_note('id');

CREATE TRIGGER music_tracks_copies AFTER UPDATE OF disc_number, track_number ON heya_server.entity_specs
    FOR EACH ROW WHEN (NEW.kind = 'track' AND (OLD.disc_number, OLD.track_number) IS DISTINCT FROM (NEW.disc_number, NEW.track_number))
    EXECUTE FUNCTION entity_copies_note('id');

CREATE TRIGGER tv_seasons_copies AFTER UPDATE OF season_number ON heya_server.entity_specs
    FOR EACH ROW WHEN (NEW.kind = 'season' AND OLD.season_number IS DISTINCT FROM NEW.season_number) EXECUTE FUNCTION entity_copies_note('id');

CREATE TRIGGER tv_episodes_copies AFTER UPDATE OF episode_number ON heya_server.entity_specs
    FOR EACH ROW WHEN (NEW.kind = 'episode' AND OLD.episode_number IS DISTINCT FROM NEW.episode_number) EXECUTE FUNCTION entity_copies_note('id');

CREATE TRIGGER entity_copies_filled BEFORE INSERT ON heya_server.entity_copies
    FOR EACH ROW EXECUTE FUNCTION entity_copies_fill();

CREATE TRIGGER entities_copies_follow AFTER UPDATE OF library_id, kind, available, lossless ON heya_server.entities
    FOR EACH ROW WHEN ((OLD.library_id, OLD.kind, OLD.available, OLD.lossless)
        IS DISTINCT FROM (NEW.library_id, NEW.kind, NEW.available, NEW.lossless))
    EXECUTE FUNCTION entity_copies_follow_item();

CREATE TRIGGER entity_metadata_copies_follow AFTER UPDATE OF document_key ON heya_server.entity_metadata
    FOR EACH ROW WHEN ((OLD.document_key IS NULL) <> (NEW.document_key IS NULL))
    EXECUTE FUNCTION entity_copies_follow_record();

CREATE TRIGGER entities_counted AFTER INSERT OR DELETE ON heya_server.entities
    FOR EACH ROW EXECUTE FUNCTION library_counts_note();

CREATE TRIGGER entities_recounted AFTER UPDATE OF available, kind, library_id, parent_id ON heya_server.entities
    FOR EACH ROW WHEN ((OLD.available, OLD.kind, OLD.library_id, OLD.parent_id IS NULL)
        IS DISTINCT FROM (NEW.available, NEW.kind, NEW.library_id, NEW.parent_id IS NULL))
    EXECUTE FUNCTION library_counts_note();

CREATE TRIGGER entity_metadata_barcode_added AFTER INSERT ON heya_server.entity_metadata
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION barcode_due_note();

CREATE TRIGGER entity_metadata_barcode_changed AFTER UPDATE ON heya_server.entity_metadata
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION barcode_due_note();

CREATE TRIGGER music_contributors_due_added AFTER INSERT ON heya_server.music_contributors
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();

CREATE TRIGGER music_contributors_due_changed AFTER UPDATE ON heya_server.music_contributors
    REFERENCING OLD TABLE AS previous NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_reassigned();

CREATE TRIGGER music_contributors_due_removed AFTER DELETE ON heya_server.music_contributors
    REFERENCING OLD TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();

CREATE TRIGGER music_works_due_added AFTER INSERT ON heya_server.music_works
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();

CREATE TRIGGER music_works_due_changed AFTER UPDATE ON heya_server.music_works
    REFERENCING OLD TABLE AS previous NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_reassigned();

CREATE TRIGGER music_works_due_removed AFTER DELETE ON heya_server.music_works
    REFERENCING OLD TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();

CREATE TRIGGER entities_credits_moved AFTER UPDATE ON heya_server.entities
    REFERENCING OLD TABLE AS previous NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_moved();

CREATE TRIGGER entities_details_credits_added AFTER INSERT ON heya_server.entity_fields
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_artist_id();

CREATE TRIGGER entities_details_credits_changed AFTER UPDATE ON heya_server.entity_fields
    REFERENCING OLD TABLE AS previous NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_artist_changed();

CREATE TRIGGER entities_details_credits_removed AFTER DELETE ON heya_server.entity_fields
    REFERENCING OLD TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_artist_id();

CREATE TRIGGER music_person_credits_removed AFTER DELETE ON heya_server.credit_entries
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION music_person_credits_gone();

CREATE TRIGGER music_work_credits_removed AFTER DELETE ON heya_server.credit_entries
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION music_work_credits_gone();

CREATE TRIGGER libraries_credits_removed AFTER UPDATE OF removed_at ON heya_server.libraries
    FOR EACH ROW WHEN ((OLD.removed_at IS NULL) <> (NEW.removed_at IS NULL))
    EXECUTE FUNCTION music_credits_library();

CREATE TRIGGER genre_counted AFTER INSERT ON heya_server.entity_fields
    FOR EACH ROW WHEN ((NEW.field_type = 'detail' AND NEW.key = 'genre')) EXECUTE FUNCTION genre_counts_detail();

CREATE TRIGGER genre_uncounted AFTER DELETE ON heya_server.entity_fields
    FOR EACH ROW WHEN ((OLD.field_type = 'detail' AND OLD.key = 'genre')) EXECUTE FUNCTION genre_counts_detail();

CREATE TRIGGER genre_recounted AFTER UPDATE ON heya_server.entity_fields
    FOR EACH ROW WHEN (((OLD.field_type = 'detail' AND OLD.key = 'genre') OR (NEW.field_type = 'detail' AND NEW.key = 'genre'))
        AND (OLD.field_type, OLD.entity_id, OLD.key, OLD.value) IS DISTINCT FROM (NEW.field_type, NEW.entity_id, NEW.key, NEW.value))
    EXECUTE FUNCTION genre_counts_detail();

CREATE TRIGGER entities_genres_gone BEFORE DELETE ON heya_server.entities
    FOR EACH ROW EXECUTE FUNCTION genre_counts_item();

CREATE TRIGGER entities_genres_moved AFTER UPDATE OF available, kind, library_id ON heya_server.entities
    FOR EACH ROW WHEN ((OLD.available, OLD.kind, OLD.library_id)
        IS DISTINCT FROM (NEW.available, NEW.kind, NEW.library_id))
    EXECUTE FUNCTION genre_counts_item();

CREATE TRIGGER genre_spelled BEFORE INSERT OR UPDATE ON heya_server.entity_fields
    FOR EACH ROW WHEN ((NEW.field_type = 'detail' AND NEW.key = 'genre')) EXECUTE FUNCTION genre_spelled();

CREATE TRIGGER album_labels_song_gone BEFORE DELETE ON heya_server.entities
    FOR EACH ROW WHEN (OLD.kind = 'track') EXECUTE FUNCTION album_labels_song();

CREATE TRIGGER album_labels_song_moved AFTER UPDATE OF available, parent_id, kind ON heya_server.entities
    FOR EACH ROW WHEN ((OLD.kind = 'track' OR NEW.kind = 'track')
        AND (OLD.available, OLD.parent_id, OLD.kind)
            IS DISTINCT FROM (NEW.available, NEW.parent_id, NEW.kind))
    EXECUTE FUNCTION album_labels_song();

CREATE TRIGGER entities_unlisted_new AFTER INSERT ON heya_server.entities
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION entities_unlisted_new();

CREATE TRIGGER entity_metadata_listed AFTER INSERT ON heya_server.entity_metadata
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION entities_unlisted_listed();

CREATE TRIGGER entity_metadata_unlisted AFTER DELETE ON heya_server.entity_metadata
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION entities_unlisted_again();

CREATE TRIGGER entities_letters_added AFTER INSERT ON heya_server.entities
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION letter_counts_added();

CREATE TRIGGER entities_letters_removed AFTER DELETE ON heya_server.entities
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION letter_counts_removed();

CREATE TRIGGER entities_letters_changed
    AFTER UPDATE OF sort_title, available, kind, library_id ON heya_server.entities
    FOR EACH ROW WHEN ((OLD.available, OLD.kind, OLD.library_id, left(OLD.sort_title, 1))
        IS DISTINCT FROM (NEW.available, NEW.kind, NEW.library_id, left(NEW.sort_title, 1)))
    EXECUTE FUNCTION letter_counts_changed();

CREATE TRIGGER entities_season_added AFTER INSERT ON heya_server.entities
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION season_counts_added();

CREATE TRIGGER entities_season_removed AFTER DELETE ON heya_server.entities
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION season_counts_removed();

CREATE TRIGGER entities_season_changed AFTER UPDATE ON heya_server.entities
    REFERENCING OLD TABLE AS previous NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION season_counts_changed();

CREATE TRIGGER title_streams_item_changed
    AFTER UPDATE OF available, parent_id, kind, dolby_vision, hdr10_plus, atmos ON heya_server.entities
    FOR EACH ROW WHEN (NEW.kind IN ('movie', 'series', 'season', 'episode')
        AND (OLD.available, OLD.parent_id, OLD.kind, OLD.dolby_vision, OLD.hdr10_plus, OLD.atmos)
        IS DISTINCT FROM (NEW.available, NEW.parent_id, NEW.kind, NEW.dolby_vision, NEW.hdr10_plus, NEW.atmos))
    EXECUTE FUNCTION title_streams_item();

CREATE TRIGGER title_streams_item_removed AFTER DELETE ON heya_server.entities
    FOR EACH ROW WHEN (OLD.kind IN ('season', 'episode')) EXECUTE FUNCTION title_streams_item();

CREATE TRIGGER music_collections_added AFTER INSERT ON heya_server.entities
    FOR EACH ROW WHEN (NEW.kind = 'album') EXECUTE FUNCTION music_collections_album();

CREATE TRIGGER music_collections_removed AFTER DELETE ON heya_server.entities
    FOR EACH ROW WHEN (OLD.kind = 'album') EXECUTE FUNCTION music_collections_album();

CREATE TRIGGER music_collections_changed
    AFTER UPDATE OF display_title, parent_id, available, year, release_date, min_age ON heya_server.entities
    FOR EACH ROW WHEN (NEW.kind = 'album'
        AND (OLD.display_title, OLD.parent_id, OLD.available, OLD.year, OLD.release_date, OLD.min_age)
        IS DISTINCT FROM (NEW.display_title, NEW.parent_id, NEW.available, NEW.year, NEW.release_date, NEW.min_age))
    EXECUTE FUNCTION music_collections_album();

CREATE TRIGGER music_collections_renamed AFTER UPDATE OF title, display_title ON heya_server.entities
    FOR EACH ROW WHEN (NEW.kind = 'artist'
        AND (OLD.title, OLD.display_title) IS DISTINCT FROM (NEW.title, NEW.display_title))
    EXECUTE FUNCTION music_collections_artist();
