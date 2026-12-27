-- The radio host has characters: a voice sounds different in each of them.
SET LOCAL lock_timeout = '15s';

-- The samples so far stay, and are made anew when somebody asks for them.
ALTER TABLE host_samples ADD COLUMN character text NOT NULL DEFAULT 'easy_going';
ALTER TABLE host_samples ALTER COLUMN character DROP DEFAULT;
ALTER TABLE host_samples DROP CONSTRAINT host_samples_pkey;
ALTER TABLE host_samples ADD PRIMARY KEY (voice, language, character, model);
