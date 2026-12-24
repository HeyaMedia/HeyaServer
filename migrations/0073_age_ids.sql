-- The age limit looks titles up by the numbers of these sources. TMDB and IMDb
-- numbers have an index already.
CREATE INDEX entities_details_other_ids ON entities_details (value,key,entity_id)
  WHERE key IN ('tvdb','tvmaze','anidb','anilist','mal') AND octet_length(value)<=2500;
