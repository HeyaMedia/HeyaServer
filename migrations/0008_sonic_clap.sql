ALTER TABLE sonic_analysis ADD COLUMN clap_embedding real[] CHECK (array_ndims(clap_embedding) = 1 AND cardinality(clap_embedding) = 512);
