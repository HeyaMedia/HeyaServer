-- Whether an item has two files for the same part, kept like uhd and hdr. The
-- filter menu counts these on every library page.
ALTER TABLE entities ADD COLUMN several_files boolean NOT NULL DEFAULT false;
UPDATE entities SET several_files=true WHERE id IN (
    SELECT m.entity_id FROM (
        SELECT entity_id FROM entity_files GROUP BY entity_id HAVING count(*)>1) several
    JOIN entity_files m USING (entity_id)
    JOIN library_files f ON f.id=m.file_id AND f.status<>'missing' AND f.class='primary'
    GROUP BY m.entity_id,m.part_number HAVING count(*)>1);
CREATE INDEX entities_several_files ON entities (library_id, kind, id) WHERE available AND several_files;
