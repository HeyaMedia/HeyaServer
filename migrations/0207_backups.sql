-- One row for each good copy of the database. The program that made and checked
-- the copy writes it: the server cannot look into the folder of the copies.
CREATE TABLE backups (
    finished_at timestamptz PRIMARY KEY DEFAULT now()
);
