-- The radio host speaks with a live model, and its voice follows the character
-- until somebody chooses one.
SET LOCAL lock_timeout = '15s';

-- These were the defaults. They were stored when anything else was saved, so
-- they are no choice. Every other voice and model stays.
DELETE FROM config WHERE account_id IS NOT NULL AND key='host_voice' AND value='marin';
DELETE FROM config WHERE account_id IS NULL AND key='ai_model_host' AND value='gpt-audio-1.5';
