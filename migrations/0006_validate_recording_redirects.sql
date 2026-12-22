-- Run in a separate SQLx migration after the short exclusive lock in 0005.
SET LOCAL lock_timeout = '5s';
ALTER TABLE source_record VALIDATE CONSTRAINT valid_continuation;
