-- The main colors of a picture, by the version in its address (`v=`). Another
-- picture has another version, so a row never changes. Written when a client
-- first asks for the colors. An empty list is a picture without a clear color.
CREATE TABLE artwork_colors (
    version text PRIMARY KEY CHECK (length(version) = 12),
    colors text[] NOT NULL
);
