-- Lyrics that a public source gave for a song. The text stays as it came, so
-- that a better reader can read it again. One song can have several from one
-- source, for a person to choose from. A source that has none keeps one row
-- with an empty remote_id.
CREATE TABLE song_lyrics (
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    source text NOT NULL CHECK (source IN ('lrclib', 'unison')),
    remote_id text NOT NULL DEFAULT '' CHECK (octet_length(remote_id) <= 64),
    -- 0 is the best one of this source.
    place smallint NOT NULL DEFAULT 0 CHECK (place BETWEEN 0 AND 9),
    timing text NOT NULL CHECK (timing IN ('word', 'line', 'plain', 'instrumental', 'missing')),
    format text CHECK (format IN ('ttml', 'lrc', 'lyricsfile', 'plain')),
    body text CHECK (octet_length(body) <= 1048576),
    etag text CHECK (octet_length(etag) <= 200),
    -- What the source says that these lyrics belong to.
    matched_title text CHECK (octet_length(matched_title) <= 1024),
    matched_duration_ms bigint CHECK (matched_duration_ms > 0),
    -- Who is thanked, and where the links lead.
    credit_name text CHECK (octet_length(credit_name) <= 200),
    credit_url text CHECK (octet_length(credit_url) <= 300),
    song_url text CHECK (octet_length(song_url) <= 300),
    -- Artist, title, album, length and ISRC of the song when it was asked for.
    -- After a change of these it is asked for again. NULL when not known.
    asked_for text CHECK (octet_length(asked_for) <= 4096),
    asked_at timestamptz NOT NULL,
    due_at timestamptz NOT NULL,
    PRIMARY KEY (entity_id, source, remote_id),
    CHECK (due_at >= asked_at),
    CHECK ((body IS NULL) = (timing IN ('instrumental', 'missing'))),
    CHECK ((body IS NULL) = (format IS NULL)),
    CHECK ((timing = 'missing') <= (remote_id = ''))
);

-- What one person wants for a song. A name is `file` for the song's own lyrics,
-- or a source and its ID, such as `lrclib:123`.
CREATE TABLE song_lyrics_choices (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    chosen text CHECK (octet_length(chosen) <= 80),
    hidden text[] NOT NULL DEFAULT '{}' CHECK (cardinality(hidden) <= 50),
    shift_ms integer NOT NULL DEFAULT 0 CHECK (abs(shift_ms) <= 10000),
    PRIMARY KEY (account_id, entity_id)
);
CREATE INDEX song_lyrics_choices_entity ON song_lyrics_choices (entity_id);

-- What LRCLIB gave until now. It shows at once and is asked for again when
-- somebody opens it. The old rows stay, so that going back is possible.
INSERT INTO song_lyrics (entity_id, source, timing, format, body, asked_at, due_at)
SELECT r.entity_id, 'lrclib', f.timing,
    CASE f.timing WHEN 'line' THEN 'lrc' WHEN 'plain' THEN 'plain' END,
    CASE WHEN f.timing IN ('line', 'plain') THEN t.value END, f.at, f.at
FROM entities_details r
LEFT JOIN entities_details t
    ON t.entity_id = r.entity_id AND t.key = 'lyrics_lrclib' AND t.ordinal = 0
    AND octet_length(t.value) <= 1048576
CROSS JOIN LATERAL (SELECT
    CASE WHEN r.value = 'found2' AND t.value ~ '(^|\n)\s*\[\d{1,4}:\d\d' THEN 'line'
         WHEN r.value = 'found2' AND btrim(t.value) <> '' THEN 'plain'
         WHEN r.value = 'instrumental2' THEN 'instrumental'
         WHEN r.value ~ '^missing2:\d{1,11}$' THEN 'missing' END AS timing,
    CASE WHEN r.value ~ '^missing2:\d{1,11}$'
         THEN least(to_timestamp(split_part(r.value, ':', 2)::bigint), now())
         ELSE now() END AS at) f
WHERE r.key = 'lyrics_lrclib_result' AND r.ordinal = 0 AND f.timing IS NOT NULL;
