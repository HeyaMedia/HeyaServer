-- Ready-made seek-bar pictures beside a video, once they were checked against
-- it. A row counts only while both stamps are those of the present files.
CREATE TABLE trickplay_sets (
    file_id uuid PRIMARY KEY REFERENCES library_files(id) ON DELETE CASCADE,
    folder text NOT NULL, -- in the library path of the video
    columns smallint NOT NULL CHECK (columns > 0),
    rows smallint NOT NULL CHECK (rows > 0),
    interval_ms integer NOT NULL CHECK (interval_ms > 0),
    pictures integer NOT NULL CHECK (pictures >= 0), -- 0: no set fits the video
    video_stamp text NOT NULL,
    sheets_stamp text NOT NULL -- a hash of the names and stamps of all sheets
);

-- Heya now makes sheets too, so its older pictures are made again when needed.
DELETE FROM video_made WHERE kind='trickplay';
