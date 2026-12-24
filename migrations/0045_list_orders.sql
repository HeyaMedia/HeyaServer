-- The orders in which the titles of a collection can be watched: release,
-- story or another one. The first by position is the default.
CREATE TABLE list_orders (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    list_id uuid NOT NULL REFERENCES lists (id) ON DELETE CASCADE,
    position integer NOT NULL CHECK (position >= 0),
    name text NOT NULL,
    description text,
    UNIQUE (list_id, name)
);

-- A title is named by its record in the metadata service, so it stays in the
-- order when no library has it, and any library can bring it.
CREATE TABLE list_order_items (
    order_id uuid NOT NULL REFERENCES list_orders (id) ON DELETE CASCADE,
    position integer NOT NULL CHECK (position >= 0),
    record uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('movie', 'show', 'season')),
    title text NOT NULL,
    year integer,
    first_episode integer CHECK (first_episode > 0),
    last_episode integer CHECK (last_episode >= first_episode),
    PRIMARY KEY (order_id, position)
);
CREATE INDEX list_order_items_record ON list_order_items (record);
