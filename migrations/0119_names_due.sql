-- The names whose credits changed. The next pass over the names works these,
-- instead of every credit there is. Without a key on the name: whoever notes
-- one never waits for the pass that is taking the earlier notes of it.
CREATE TABLE music_names_due (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    folded text NOT NULL
);

-- A removed credit is noted for the pass over the names too, also when it goes
-- with its item: it may have been the only proof for a person.
CREATE OR REPLACE FUNCTION music_person_credits_gone() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO music_credit_names(work, folded, mbid)
    SELECT DISTINCT false, folded, mbid FROM removed;
    INSERT INTO music_names_due(folded)
    SELECT DISTINCT folded FROM removed;
    RETURN NULL;
END $$;
