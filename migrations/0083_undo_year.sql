-- Publication fills an empty year from the record, and clearing does not take it
-- out again. Note which items had none, so that an undo can.
ALTER TABLE metadata_undo ADD COLUMN no_year boolean NOT NULL DEFAULT false;
