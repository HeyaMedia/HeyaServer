-- What an AI provider was asked for, and who may use AI.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- What each task cost in a month (UTC), in millionths of a dollar. The most
-- that a request can cost is counted before it is sent. What it did not cost is
-- taken off afterwards. A request without an answer stays counted in full,
-- because nobody knows what the provider charges for it.
CREATE TABLE ai_use (
    month date NOT NULL CHECK (extract(day FROM month) = 1),
    task text NOT NULL,
    model text NOT NULL,
    micros bigint NOT NULL DEFAULT 0 CHECK (micros >= 0),
    requests bigint NOT NULL DEFAULT 0,
    input_tokens bigint NOT NULL DEFAULT 0,
    output_tokens bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (month, task, model)
);

-- The sum of a month. One row, so that two requests at once cannot pass the
-- limit together.
CREATE TABLE ai_months (
    month date PRIMARY KEY CHECK (extract(day FROM month) = 1),
    micros bigint NOT NULL DEFAULT 0 CHECK (micros >= 0)
);

-- It costs money, so an administrator allows it. Administrators always may.
ALTER TABLE accounts ADD COLUMN may_use_ai boolean NOT NULL DEFAULT false;
-- The account's own switch.
ALTER TABLE accounts ADD COLUMN ai_off boolean NOT NULL DEFAULT false;
-- The account's own choice: what it played may be sent to the provider.
ALTER TABLE accounts ADD COLUMN ai_history boolean NOT NULL DEFAULT false;
