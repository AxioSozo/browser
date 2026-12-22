PRAGMA journal_mode=WAL; PRAGMA synchronous=OFF;DROP INDEX IF EXISTS places_frecency;
CREATE INDEX places_rank ON places(frecency DESC, last_visit DESC);
CREATE INDEX places_start ON places(lower(substr(url, instr(url, '://') + 3, 32)));
CREATE INDEX places_inner ON places(lower(substr(substr(url, instr(url, '://') + 3), instr(substr(url, instr(url, '://') + 3), '://') + 3, 32))) WHERE instr(substr(url, instr(url, '://') + 3), '://') > 0;
CREATE INDEX places_deep ON places(id) WHERE instr(substr(substr(url, instr(url, '://') + 3), instr(substr(url, instr(url, '://') + 3), '://') + 3), '://') > 0;
 PRAGMA wal_checkpoint(TRUNCATE);