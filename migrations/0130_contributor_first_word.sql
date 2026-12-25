-- no-transaction
-- "Davis, Miles" stays one person when "Miles" starts many known names. The
-- scan asks for those names by their first word. Longer names than an index
-- entry holds are left out, as catalog/credit_names.rs leaves them out.
CREATE INDEX CONCURRENTLY music_contributors_first_word ON music_contributors
    ((split_part(lower(btrim(name)),' ',1)))
    WHERE (musicbrainz_key IS NOT NULL OR artist_id IS NOT NULL)
        AND strpos(lower(btrim(name)),' ')>0 AND octet_length(name)<=2000;
