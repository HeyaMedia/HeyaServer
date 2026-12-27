-- Whether an item has Dolby Vision, HDR10+ or Dolby Atmos, kept like uhd and
-- hdr. Every list read the facts of all such files for its filter menu.
SET LOCAL lock_timeout = '15s';
ALTER TABLE entities ADD COLUMN dolby_vision boolean NOT NULL DEFAULT false,
    ADD COLUMN hdr10_plus boolean NOT NULL DEFAULT false,
    ADD COLUMN atmos boolean NOT NULL DEFAULT false;
