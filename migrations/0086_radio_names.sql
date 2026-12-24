-- Other names of stations are what people add. None comes with Heya.
DELETE FROM radio_names WHERE station_id = '961b92e3-0601-11e8-ae97-52543be04c81';
-- The first reading was cut off by a restart.
UPDATE radio_directory SET due_at = now() WHERE read_at IS NULL;
