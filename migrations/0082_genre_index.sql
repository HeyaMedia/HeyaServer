-- The session keeps the plan of the check for a genre that the item has
-- already. Made while the table is nearly empty, it reads the whole table,
-- and a large insert then takes time with the square of its rows: 100,000
-- genre tags took 18 minutes.
ALTER FUNCTION genre_spelled() SET enable_seqscan = off;
