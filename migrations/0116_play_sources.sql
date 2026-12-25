-- Where a play came from, and the listens of songs that are not in the library.
SET LOCAL lock_timeout = '15s';

-- A constant default changes no row, so this does not rewrite the table.
ALTER TABLE play_events ADD COLUMN source text NOT NULL DEFAULT 'heya'
    CHECK (source IN ('heya', 'listenbrainz', 'lastfm', 'plex'));
-- The kind of the title that was played, so that sums need no title. A title
-- never changes its kind.
ALTER TABLE play_events ADD COLUMN kind text;

-- One pass fills both. The imports wrote exactly this: no playback ticket, their
-- own name, and both services marked as sent. A device name alone says nothing,
-- because a person can give a device any name.
UPDATE play_events p
   SET kind = e.kind,
       source = CASE
           WHEN p.playback_id IS NULL AND p.device_name IN ('ListenBrainz', 'Last.fm')
               AND p.scrobbled_at IS NOT NULL AND p.lastfm_sent_at IS NOT NULL
           THEN CASE p.device_name WHEN 'ListenBrainz' THEN 'listenbrainz' ELSE 'lastfm' END
           ELSE p.source END
  FROM entities e
 WHERE e.id = p.entity_id;
ALTER TABLE play_events ALTER COLUMN kind SET NOT NULL;

-- Every insert gets the kind here, in one place.
CREATE FUNCTION play_kind() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.kind := (SELECT kind FROM entities WHERE id = NEW.entity_id);
    RETURN NEW;
END $$;
CREATE TRIGGER play_events_kind BEFORE INSERT OR UPDATE OF entity_id ON play_events
    FOR EACH ROW EXECUTE FUNCTION play_kind();

-- A listen of a song that is in none of the account's libraries. It becomes a
-- play, with the same ID, when the song arrives.
CREATE TABLE outside_listens (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    source text NOT NULL CHECK (source IN ('listenbrainz', 'lastfm', 'plex')),
    artist text NOT NULL CHECK (octet_length(artist) BETWEEN 1 AND 2000),
    album text CHECK (octet_length(album) BETWEEN 1 AND 2000),
    title text NOT NULL CHECK (octet_length(title) BETWEEN 1 AND 2000),
    -- The names as they are compared: letters and digits, without a guest, or
    -- the whole name where it has neither. Cut to 200 characters, so that the
    -- index takes them however long a name is.
    artist_key text NOT NULL CHECK (length(artist_key) <= 200),
    title_key text NOT NULL CHECK (length(title_key) <= 200),
    started_at timestamptz NOT NULL,
    -- 0 when the service does not say how long the song is.
    played_ms bigint NOT NULL CHECK (played_ms >= 0),
    -- The MusicBrainz recording that the service named.
    recording uuid
);

-- One listen, whichever service told of it. An import that runs again adds nothing.
CREATE UNIQUE INDEX outside_listens_once
    ON outside_listens (account_id, started_at, artist_key, title_key);
CREATE INDEX outside_listens_account
    ON outside_listens (account_id, started_at DESC, id DESC);

-- The history of an account changes with this table as with its plays.
CREATE TRIGGER profile_added AFTER INSERT ON outside_listens REFERENCING NEW TABLE AS after_rows
    FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(
        'SELECT account_id, ''history'' AS section FROM moved', '{}');
CREATE TRIGGER profile_updated AFTER UPDATE ON outside_listens
    REFERENCING OLD TABLE AS before_rows NEW TABLE AS after_rows
    FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(
        'SELECT account_id, ''history'' AS section FROM moved', '{}');
CREATE TRIGGER profile_removed AFTER DELETE ON outside_listens REFERENCING OLD TABLE AS before_rows
    FOR EACH STATEMENT EXECUTE FUNCTION profile_changed(
        'SELECT account_id, ''history'' AS section FROM moved', '{}');
