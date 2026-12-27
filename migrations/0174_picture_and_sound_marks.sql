-- Whether an item has Dolby Vision, HDR10+ or Dolby Atmos, kept like uhd and
-- hdr. Every list read the facts of all such files for its filter menu.
ALTER TABLE entities ADD COLUMN dolby_vision boolean NOT NULL DEFAULT false,
    ADD COLUMN hdr10_plus boolean NOT NULL DEFAULT false,
    ADD COLUMN atmos boolean NOT NULL DEFAULT false;

WITH evidence AS MATERIALIZED (
    SELECT file_id,CASE key WHEN 'probe_stream_hdr10plus' THEN 'hdr10_plus'
                            WHEN 'probe_stream_profile' THEN 'atmos'
                            ELSE 'dolby_vision' END AS flag
    FROM library_files_details
    WHERE (key='probe_stream_dv_profile'
       OR (key='probe_stream_codec_tag_string' AND value IN ('dvh1','dvhe','dva1','dvav'))
       OR (key='probe_stream_hdr10plus' AND value='true')
       OR (key IN ('probe_stream_profile','probe_stream_tag_title') AND value ILIKE '%atmos%'))
      AND key<>'probe_stream_tag_title'
    UNION
    SELECT file_id,'atmos' FROM file_streams
    WHERE source='embedded' AND kind='audio' AND title ILIKE '%atmos%'
), own AS MATERIALIZED (
    SELECT m.entity_id AS id,h.flag FROM evidence h
    CROSS JOIN LATERAL (SELECT ef.entity_id FROM library_files f
        JOIN entity_files ef ON ef.file_id=f.id
        WHERE f.id=h.file_id AND f.status='ok' AND f.class='primary' OFFSET 0) m
), marked AS (
    SELECT id,flag FROM own
    UNION ALL
    SELECT up.id,o.flag FROM own o
    CROSS JOIN LATERAL (SELECT e.parent_id FROM entities e
        WHERE e.id=o.id AND e.kind='episode' AND e.available OFFSET 0) e
    CROSS JOIN LATERAL (SELECT s.id,s.parent_id FROM entities s
        WHERE s.id=e.parent_id AND s.kind='season' AND s.available OFFSET 0) s
    CROSS JOIN LATERAL (VALUES (s.id),(s.parent_id)) AS up(id)
), marks AS MATERIALIZED (
    SELECT id,bool_or(flag='dolby_vision') AS dolby_vision,
           bool_or(flag='hdr10_plus') AS hdr10_plus,bool_or(flag='atmos') AS atmos
    FROM marked GROUP BY id
)
UPDATE entities e SET dolby_vision=m.dolby_vision,hdr10_plus=m.hdr10_plus,atmos=m.atmos
FROM marks m WHERE e.id=m.id;

CREATE INDEX entities_dolby_vision ON entities (library_id, kind, id) WHERE available AND dolby_vision;
CREATE INDEX entities_hdr10_plus ON entities (library_id, kind, id) WHERE available AND hdr10_plus;
CREATE INDEX entities_atmos ON entities (library_id, kind, id) WHERE available AND atmos;
