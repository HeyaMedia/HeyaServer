-- Names of songs and albums in another script than their title, so that a
-- Japanese song is found by its English and romaji names. `search_terms` holds
-- them too. The rows here tell which name matched and which one may be shown.
SET LOCAL lock_timeout = '15s';

CREATE TABLE entity_names (
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    -- The best known name has the lowest number.
    position smallint NOT NULL,
    name text NOT NULL CHECK (btrim(name) <> ''),
    search_name text GENERATED ALWAYS AS (heya_search_title(name)) STORED,
    language text,
    -- `hint` can be misspelled and `sound` is spelled out by Heya. Neither is shown.
    source text NOT NULL CHECK (source IN ('release', 'alias', 'store', 'hint', 'sound')),
    PRIMARY KEY (entity_id, position)
);
CREATE INDEX entity_names_start ON entity_names
    (heya_search_squashed(search_name) text_pattern_ops);

-- The record that the names were read for. Null asks for them again.
ALTER TABLE entity_metadata ADD COLUMN names_for uuid;
CREATE INDEX entity_metadata_names_due ON entity_metadata (entity_id)
    WHERE kind IN ('track', 'album') AND provider_entity_key IS NOT NULL
      AND names_for IS DISTINCT FROM provider_entity_key;
