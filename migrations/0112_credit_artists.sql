-- A merge in the metadata service moves every credit of an artist to the one
-- that is kept, the featured ones too.
CREATE INDEX artist_credits_record_of ON artist_credits (artist_record)
    WHERE artist_record IS NOT NULL;
DROP INDEX artist_credits_artist;
