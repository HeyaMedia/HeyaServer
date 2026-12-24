-- Items that a review shows. The rest is matched and only counted.
CREATE INDEX entity_metadata_open ON entity_metadata (entity_id)
WHERE NOT (match_state = 'ready' AND last_error IS NULL AND dismissed_fingerprint IS NULL);
-- Files whose sidecar disagrees, a few hundred of all files.
CREATE INDEX library_files_sidecar_issues ON library_files (library_id) INCLUDE (id)
WHERE status <> 'missing'
  AND last_error IN ('sidecar_conflict', 'sidecar_unverified', 'invalid_sidecar');
