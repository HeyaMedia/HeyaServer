-- Why an item waits for a match review, worked out from its candidates, which
-- only the metadata service holds. It counts while review_group_key equals
-- lookup_request_key. Another lookup therefore needs no clean-up here.
ALTER TABLE entity_metadata
    ADD COLUMN review_group text
        CHECK (review_group IN ('clear', 'one', 'same_name', 'several', 'none')),
    ADD COLUMN review_group_key uuid;
