-- The youngest age that may see a film, a show, a season or an episode.
-- NULL: a title of these kinds without a known rating. Everything else is 0:
-- music and books carry no rating, and an age limit does not apply to them.
ALTER TABLE entities ADD COLUMN min_age smallint DEFAULT 0;

-- What a rating that is more than a plain number stands for. A text that is not
-- here and holds exactly one number stands for that age (DK:15, GB:12A,
-- FI:K-16, ES:16 anos). Anything else is not known and counts as no rating.
CREATE TABLE rating_ages (
    country text NOT NULL,
    kind    text NOT NULL CHECK (kind IN ('movie','series')),
    rating  text NOT NULL,
    age     smallint NOT NULL CHECK (age BETWEEN 0 AND 21),
    PRIMARY KEY (country, kind, rating)
);

-- Ages as each rating body describes its own classes. Where a class is advice
-- without an age ("parental guidance"), it counts as 8 for films, and as 10 for
-- US television, as other media servers do.
INSERT INTO rating_ages (country, kind, rating, age)
SELECT v.country, k.kind, v.rating, v.age
FROM (VALUES
    -- US: Motion Picture Association and the TV Parental Guidelines. Puerto
    -- Rico and the US Virgin Islands use them too.
    ('US','G',0),('US','PG',10),('US','PG-13',13),('US','R',17),('US','NC-17',18),
    ('US','TV-Y',0),('US','TV-G',0),('US','TV-PG',10),('US','TV-MA',17),
    ('PR','G',0),('PR','PG',10),('PR','R',17),('PR','TV-Y',0),('PR','TV-G',0),
    ('PR','TV-PG',10),('PR','TV-MA',17),
    ('VI','G',0),('VI','PG',10),('VI','R',17),('VI','TV-Y',0),('VI','TV-G',0),
    ('VI','TV-PG',10),('VI','TV-MA',17),
    -- GB: British Board of Film Classification.
    ('GB','U',0),('GB','PG',8),
    -- IE: Irish Film Classification Office.
    ('IE','G',0),('IE','PG',8),
    -- AU: Classification Board. NZ: Classification Office.
    ('AU','G',0),('AU','PG',8),('AU','M',15),
    ('NZ','G',0),('NZ','PG',8),('NZ','M',16),('NZ','R',18),
    -- CA: Canadian Home Video Rating System.
    ('CA','G',0),('CA','PG',8),('CA','R',18),('CA','A',18),
    -- FR: CNC. ES: ICAA. BR: ClassInd. NL: Kijkwijzer. BE: all-ages marks.
    ('FR','TP',0),('FR','U',0),
    ('ES','A',0),('ES','Ai',0),('ES','APTA',0),('ES','TP',0),
    ('BR','L',0),('NL','AL',0),('BE','AL',0),('BE','EA',0),('BE','KT',0),
    -- IT: film classification of the Ministry of Culture. PL: all ages.
    ('IT','T',0),('PL','AL',0),
    -- HU: NMHH, no age restriction. DK: Medieraadet. NO: Medietilsynet.
    ('HU','KN',0),('DK','A',0),('NO','A',0),
    -- SE: Statens medieraad. FI: KAVI. CZ and SK: all ages.
    ('SE','Btl',0),('FI','S',0),('CZ','U',0),('SK','U',0),
    -- PT: CCE. GR: the Greek classes. CH: advice.
    ('PT','T',0),('GR','K',0),('GR','G',0),('CH','PG',8),
    -- JP: Eirin. KR: KMRB. TW: the Taiwan classes. HK: OFNAA.
    ('JP','G',0),('KR','All',0),('KR','ALL',0),
    ('TW','普遍級',0),('TW','保護級',6),('TW','限制級',18),
    ('HK','I',0),('HK','IIA',12),('HK','IIB',16),('HK','III',18),
    -- IN: CBFC. SG: IMDA. MY: LPF. PH: MTRCB. ID: LSF.
    ('IN','U',0),('IN','UA',13),('IN','A',18),
    ('SG','G',0),('SG','PG',8),('MY','U',0),
    ('PH','G',0),('PH','PG',13),('PH','SPG',16),('PH','X',18),
    ('ID','SU',0),('ID','Semua Umur',0),('ID','A',0),('ID','Remaja',13),('ID','D',18),
    -- MX: RTC. AR: INCAA. CL: CCC. PE, VN, ZA, TH, TR, IL, LT, BG, IS, LU.
    ('MX','AA',0),('MX','A',0),('MX','B',12),('MX','C',18),('MX','D',18),
    ('AR','ATP',0),('AR','Atp',0),('CL','TE',0),('PE','APT',0),('PE','Apt',0),
    ('VN','P',0),('ZA','A',0),('ZA','PG',8),('TH','ส',0),('TH','ท',0),('TH','G',0),
    ('TR','Genel İzleyici',0),('TR','Genel İzleyici Kitlesi',0),
    ('IL','All',0),('IL','E',0),('IL','G',0),('IL','PG',8),('IL','הותר לכל',0),
    ('LT','V',0),('LT','S',18),
    ('BG','B',12),('BG','C',16),('BG','c',16),('BG','D',18),('BG','X',18),
    ('IS','L',0),('LU','Tous',0),('LU','A',0)
) v(country, rating, age)
CROSS JOIN (VALUES ('movie'),('series')) k(kind);

CREATE FUNCTION rating_age(of_country text, of_kind text, of_rating text) RETURNS smallint
LANGUAGE sql STABLE AS $$
    SELECT coalesce(
        (SELECT age FROM rating_ages
         WHERE country = of_country AND kind = of_kind AND rating = of_rating),
        (SELECT CASE WHEN count(*) = 1 AND max(n[1]::int) <= 21 THEN max(n[1]::int)::smallint END
         FROM regexp_matches(of_rating, '[0-9]+', 'g') n))
$$;

-- A hand edit wins, then the rating of the chosen country, then the strictest
-- known rating of any country.
CREATE FUNCTION title_age(title uuid, title_kind text) RETURNS smallint
LANGUAGE sql STABLE AS $$
    WITH chosen AS (
        SELECT coalesce((SELECT value FROM config
                         WHERE account_id IS NULL AND key = 'rating_country'), 'US') AS country
    ), manual AS (
        SELECT value FROM entity_overrides WHERE entity_id = title AND key = 'content_rating'
    ), known AS (
        SELECT r.country, rating_age(r.country, title_kind, r.rating) AS age
        FROM (SELECT 'US' AS country, value AS rating FROM entities_details
              WHERE entity_id = title AND key = 'content_rating'
              UNION ALL
              SELECT split_part(value, ':', 1), substr(value, 4) FROM entities_details
              WHERE entity_id = title AND key = 'certification') r
    )
    SELECT CASE WHEN EXISTS (SELECT FROM manual) THEN
        -- A hand edit names no country: the chosen one, then the US.
        (SELECT coalesce(rating_age((SELECT country FROM chosen), title_kind, value),
                         rating_age('US', title_kind, value)) FROM manual)
    ELSE coalesce(
        (SELECT max(age) FROM known WHERE country = (SELECT country FROM chosen)),
        (SELECT max(age) FROM known))
    END
$$;

-- Resolves films and shows again, and gives seasons and episodes the age of
-- their show. Rows that keep their age are not written.
CREATE FUNCTION set_title_ages(titles uuid[]) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE entities e SET min_age = t.age
    FROM (SELECT id, title_age(id, kind) AS age FROM entities
          WHERE id = ANY(titles) AND kind IN ('movie','series')) t
    WHERE e.id = t.id AND e.min_age IS DISTINCT FROM t.age;
    UPDATE entities s SET min_age = t.min_age FROM entities t
    WHERE s.parent_id = ANY(titles) AND t.id = s.parent_id AND t.kind = 'series'
      AND s.kind IN ('season','episode') AND s.min_age IS DISTINCT FROM t.min_age;
    UPDATE entities x SET min_age = s.min_age FROM entities s
    WHERE s.parent_id = ANY(titles) AND s.kind = 'season' AND x.parent_id = s.id
      AND x.kind = 'episode' AND x.min_age IS DISTINCT FROM s.min_age;
END $$;

-- A new film, show, season or episode never starts as one for everybody.
CREATE FUNCTION entity_age_on_write() RETURNS trigger
LANGUAGE plpgsql AS $$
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
    ELSE
        NEW.min_age := 0;
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER entities_age_new BEFORE INSERT ON entities
    FOR EACH ROW WHEN (NEW.kind IN ('movie','series','season','episode'))
    EXECUTE FUNCTION entity_age_on_write();
CREATE TRIGGER entities_age_moved BEFORE UPDATE OF kind, parent_id ON entities
    FOR EACH ROW WHEN (OLD.kind IS DISTINCT FROM NEW.kind
                       OR OLD.parent_id IS DISTINCT FROM NEW.parent_id)
    EXECUTE FUNCTION entity_age_on_write();

-- A title whose ratings changed is resolved once, when the transaction ends: a
-- refresh removes its ratings and adds them again, and the episodes are written
-- only if the age is another one afterwards.
CREATE UNLOGGED TABLE age_due (entity_id uuid PRIMARY KEY);
CREATE FUNCTION age_due_resolve() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM set_title_ages(ARRAY[NEW.entity_id]);
    DELETE FROM age_due WHERE entity_id = NEW.entity_id;
    RETURN NULL;
END $$;
CREATE CONSTRAINT TRIGGER age_due_resolve AFTER INSERT ON age_due
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION age_due_resolve();

CREATE FUNCTION entity_ratings_added() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO age_due(entity_id)
    SELECT DISTINCT entity_id FROM added WHERE key IN ('content_rating','certification')
    -- One order for all, so that two writers never wait for each other.
    ORDER BY entity_id
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE FUNCTION entity_ratings_removed() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO age_due(entity_id)
    SELECT DISTINCT entity_id FROM removed WHERE key IN ('content_rating','certification')
    ORDER BY entity_id
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE FUNCTION entity_age_due() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO age_due(entity_id)
    VALUES (CASE WHEN TG_OP = 'DELETE' THEN OLD.entity_id ELSE NEW.entity_id END)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;

CREATE TRIGGER entities_details_age_added AFTER INSERT ON entities_details
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION entity_ratings_added();
CREATE TRIGGER entities_details_age_removed AFTER DELETE ON entities_details
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION entity_ratings_removed();
CREATE TRIGGER entities_details_age_changed AFTER UPDATE ON entities_details
    FOR EACH ROW WHEN (OLD.key IN ('content_rating','certification')
                       OR NEW.key IN ('content_rating','certification'))
    EXECUTE FUNCTION entity_age_due();
CREATE TRIGGER entity_overrides_age_set AFTER INSERT OR UPDATE ON entity_overrides
    FOR EACH ROW WHEN (NEW.key = 'content_rating') EXECUTE FUNCTION entity_age_due();
CREATE TRIGGER entity_overrides_age_unset AFTER DELETE ON entity_overrides
    FOR EACH ROW WHEN (OLD.key = 'content_rating') EXECUTE FUNCTION entity_age_due();

-- Another chosen country changes what counts for every title.
CREATE FUNCTION all_title_ages() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM set_title_ages(ARRAY(SELECT id FROM entities WHERE kind IN ('movie','series')));
    RETURN NULL;
END $$;
CREATE TRIGGER config_rating_country_set AFTER INSERT OR UPDATE ON config
    FOR EACH ROW WHEN (NEW.key = 'rating_country' AND NEW.account_id IS NULL)
    EXECUTE FUNCTION all_title_ages();
CREATE TRIGGER config_rating_country_unset AFTER DELETE ON config
    FOR EACH ROW WHEN (OLD.key = 'rating_country' AND OLD.account_id IS NULL)
    EXECUTE FUNCTION all_title_ages();

-- What an account may see, for the condition that lists use:
--   coalesce(e.min_age, (SELECT age_unrated(account))) <= (SELECT age_ceiling(account))
CREATE FUNCTION age_ceiling(account uuid) RETURNS smallint
LANGUAGE sql STABLE AS $$
    -- No such account sees nothing.
    SELECT coalesce((SELECT coalesce(max_age, 32767) FROM accounts WHERE id = account), -1)::smallint
$$;
-- The age that a title without a rating counts as: 0 lets it through.
CREATE FUNCTION age_unrated(account uuid) RETURNS smallint
LANGUAGE sql STABLE AS $$
    SELECT (CASE WHEN (SELECT max_age IS NULL OR show_unrated FROM accounts WHERE id = account)
                 THEN 0 ELSE 32767 END)::smallint
$$;

-- A file is open when every title that it holds is. A file of no title of its
-- own, such as a trailer, follows the titles below the nearest folder above it
-- that has any.
CREATE FUNCTION age_allows_file(account uuid, file uuid) RETURNS boolean
LANGUAGE plpgsql STABLE AS $$
DECLARE
    ceiling smallint := age_ceiling(account);
    unrated smallint := age_unrated(account);
    root uuid;
    folder text;
    main uuid;
    found boolean;
    open boolean;
BEGIN
    IF ceiling = 32767 THEN
        RETURN true;
    END IF;
    SELECT library_path_id, path, coalesce(primary_file_id, id) INTO root, folder, main
    FROM library_files WHERE id = file;
    SELECT count(*) > 0, coalesce(bool_and(coalesce(e.min_age, unrated) <= ceiling), true)
    INTO found, open
    FROM entity_files l JOIN entities e ON e.id = l.entity_id
    WHERE l.file_id IN (file, main);
    IF found THEN
        RETURN open;
    END IF;
    WHILE folder LIKE '%/%' LOOP
        folder := regexp_replace(folder, '/[^/]*$', '');
        SELECT count(*) > 0, coalesce(bool_and(coalesce(e.min_age, unrated) <= ceiling), true)
        INTO found, open
        FROM library_files f
        JOIN entity_files l ON l.file_id = f.id
        JOIN entities e ON e.id = l.entity_id
        WHERE f.library_path_id = root AND f.class = 'primary'
          AND f.path >= folder || '/' AND f.path < folder || '0';
        IF found THEN
            RETURN open;
        END IF;
    END LOOP;
    -- Nothing says what it belongs to.
    RETURN unrated = 0;
END $$;
