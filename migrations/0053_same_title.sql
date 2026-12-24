-- Find other items of the same name, for the duplicates in a review.
CREATE INDEX entities_same_title ON entities (library_id, kind, lower(title))
WHERE available AND kind IN ('movie', 'series', 'artist', 'album', 'book', 'audiobook');
