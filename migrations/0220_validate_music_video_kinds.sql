SET LOCAL lock_timeout = '15s';

ALTER TABLE libraries VALIDATE CONSTRAINT libraries_kind_check;
ALTER TABLE entities VALIDATE CONSTRAINT entities_kind_check;
