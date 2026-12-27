-- The tidy-up helper: a model looks at the titles that the rules of a run left
-- alone. What it suggests is taken only when an administrator chose it.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- A run whose titles the model looks at now, and why it stopped before the end.
ALTER TABLE review_fixes ADD COLUMN asking boolean NOT NULL DEFAULT false;
ALTER TABLE review_fixes ADD COLUMN ai_trouble text;
ALTER TABLE review_fix_items ADD COLUMN asked boolean NOT NULL DEFAULT false;
-- What the model says about its suggestion.
ALTER TABLE review_fix_items ADD COLUMN why text;
-- An administrator wants this one carried out.
ALTER TABLE review_fix_items ADD COLUMN chosen boolean NOT NULL DEFAULT false;
