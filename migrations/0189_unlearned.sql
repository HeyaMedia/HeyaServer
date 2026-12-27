-- "Do not learn from this": songs, and playlists with all their songs, whose
-- plays do not shape what Heya picks. The plays themselves stay.
SET LOCAL lock_timeout = '15s';

ALTER TABLE lists ADD COLUMN unlearned boolean NOT NULL DEFAULT false;
-- The songs are a list of their own, like the loved ones.
ALTER TABLE lists DROP CONSTRAINT lists_type_check;
ALTER TABLE lists ADD CONSTRAINT lists_type_check CHECK (type IN (
    'collection', 'list', 'playlist', 'queue', 'saved', 'loved', 'liked', 'disliked', 'bookmarks',
    'unlearned'
));
ALTER TABLE profile_marks DROP CONSTRAINT profile_marks_section_check;
ALTER TABLE profile_marks ADD CONSTRAINT profile_marks_section_check CHECK (section IN (
    'preferences', 'saved', 'loved', 'loved_albums', 'loved_artists', 'reactions', 'unlearned',
    'playlists', 'lists', 'book_bookmarks', 'audio_bookmarks', 'subscriptions',
    'queue', 'progress', 'history', 'podcasts', 'radio'
));

CREATE OR REPLACE FUNCTION profile_list_sections(type text) RETURNS text[] LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE type
        WHEN 'saved' THEN ARRAY['saved']
        WHEN 'loved' THEN ARRAY['loved', 'loved_albums', 'loved_artists']
        WHEN 'liked' THEN ARRAY['reactions']
        WHEN 'disliked' THEN ARRAY['reactions']
        WHEN 'unlearned' THEN ARRAY['unlearned']
        WHEN 'playlist' THEN ARRAY['playlists']
        WHEN 'list' THEN ARRAY['lists']
        WHEN 'bookmarks' THEN ARRAY['book_bookmarks', 'audio_bookmarks']
        WHEN 'queue' THEN ARRAY['queue']
        ELSE ARRAY[]::text[]
    END
$$;

CREATE VIEW unlearned_songs AS
SELECT DISTINCT l.account_id, i.entity_id
FROM lists l JOIN list_items i ON i.list_id = l.id
WHERE l.type = 'unlearned' OR (l.type = 'playlist' AND l.unlearned);

-- Albums of which the account has played nothing but such songs.
CREATE FUNCTION unlearned_albums(account uuid) RETURNS SETOF uuid LANGUAGE sql STABLE AS $$
    SELECT DISTINCT t.parent_id FROM unlearned_songs u JOIN entities t ON t.id = u.entity_id
    WHERE u.account_id = account AND t.parent_id IS NOT NULL AND NOT EXISTS (
        SELECT FROM entities o
        JOIN entity_progress p ON p.entity_id = o.id AND p.account_id = account AND p.play_count > 0
        WHERE o.parent_id = t.parent_id AND o.kind = 'track' AND o.id NOT IN (
            SELECT entity_id FROM unlearned_songs WHERE account_id = account))
$$;
