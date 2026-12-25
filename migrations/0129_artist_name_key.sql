-- no-transaction
-- A batch of a music scan asks which of its artist names the library already has,
-- compared without signs, spaces and capitals. The expression is the one that
-- catalog/spellings.rs asks with.
CREATE INDEX CONCURRENTLY entities_artist_name_key ON entities
    (library_id, (regexp_replace(lower(normalize(title,NFKC)),'[^[:alnum:]]','','g')))
    WHERE kind='artist' AND available AND octet_length(title)<=2000;
