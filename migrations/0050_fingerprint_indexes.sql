-- The overview counts the songs with a fingerprint answer. They are few, and
-- without these it reads every song and every analysis for them.
CREATE INDEX entity_metadata_fingerprint ON entity_metadata(entity_id) WHERE acoustid_entity IS NOT NULL;
CREATE INDEX sonic_analysis_answered ON sonic_analysis(file_id) WHERE acoustid_outcome IS NOT NULL;
