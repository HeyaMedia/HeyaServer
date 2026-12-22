-- What the metadata service knows about a person, by language: biography, dates,
-- birthplace, other names, links and the titles they are best known for. Filled
-- when a person's page is opened.
ALTER TABLE people ADD COLUMN details jsonb NOT NULL DEFAULT '{}';
