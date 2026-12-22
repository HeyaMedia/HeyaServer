-- Keep the full precision profiles and the portable projection index.
-- pgvector 0.7 and later provide halfvec. Only index complete audio profiles.
DO $$
BEGIN
    IF EXISTS (SELECT FROM pg_extension WHERE extname = 'vector')
       AND to_regtype('halfvec') IS NOT NULL THEN
        CREATE INDEX sonic_analysis_neighbors ON sonic_analysis
            USING hnsw ((embedding::halfvec(1280)) halfvec_cosine_ops)
            WHERE embedding IS NOT NULL AND cardinality(embedding) = 1280;
    END IF;
END $$;
