-- The metadata service can now say which artist of a name is the guest, so the
-- names that several artists have are looked at again.
UPDATE credit_guests SET checked_at = '-infinity';
