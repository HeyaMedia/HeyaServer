-- Lyrics in another language, line by line. The key is the text itself, not
-- the song: the same text in two libraries is translated once, and a text that
-- changes is a new one. Who may read the lyrics may read these.
CREATE TABLE lyrics_translations (
    -- SHA-256 of the lines that were sent.
    text_digest bytea NOT NULL CHECK (octet_length(text_digest) = 32),
    language text NOT NULL CHECK (language ~ '^[a-z]{2,3}(-[A-Z]{2}|-[A-Z][a-z]{3})?$'),
    maker text NOT NULL CHECK (maker IN ('deepl', 'google')),
    -- One for each line of the lyrics, in the same order. Empty for a line
    -- without words.
    lines text[] NOT NULL CHECK (cardinality(lines) BETWEEN 1 AND 4096
        AND array_position(lines, NULL) IS NULL),
    source_language text CHECK (source_language ~ '^[a-z]{2,3}(-[A-Z]{2}|-[A-Z][a-z]{3})?$'),
    made_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (text_digest, language, maker)
);

-- What was sent to each translator in a month. It is counted before the
-- request. It is given back only when the translator surely did not count it:
-- without an answer nobody knows. Months and days are those of UTC.
CREATE TABLE translation_use (
    maker text NOT NULL CHECK (maker IN ('deepl', 'google')),
    month date NOT NULL CHECK (extract(day FROM month) = 1),
    characters bigint NOT NULL CHECK (characters >= 0),
    PRIMARY KEY (maker, month)
);

-- The part of each account, so that nobody uses up the month for all. Days
-- that are over are removed when a new one is written.
CREATE TABLE translation_shares (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    day date NOT NULL,
    characters bigint NOT NULL CHECK (characters >= 0),
    PRIMARY KEY (account_id, day)
);

-- Whether an account may have lyrics translated. Administrators always may.
ALTER TABLE accounts ADD COLUMN may_translate boolean NOT NULL DEFAULT true;
