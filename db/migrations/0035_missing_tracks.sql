-- A recording can move between the mounted library and managed uploads.
-- Keep its recovery window on the track so visibility changes also advance
-- the catalog and offline revisions. Unlinked exclusions still age by path.
ALTER TABLE tracks ADD COLUMN missing_since timestamptz;
UPDATE tracks t SET missing_since = f.missing_since
FROM library_files f
WHERE f.track_id = t.id AND t.file_path = 'library/' || f.path AND f.missing_since IS NOT NULL;
UPDATE library_files SET missing_since = NULL WHERE track_id IS NOT NULL AND missing_since IS NOT NULL;

CREATE OR REPLACE VIEW readable_tracks AS
SELECT t.* FROM tracks t
WHERE t.missing_since IS NULL AND NOT EXISTS (
    SELECT 1 FROM library_files f
    WHERE f.track_id = t.id AND t.file_path = 'library/' || f.path
      AND (f.status <> 1 OR f.content_hash IS DISTINCT FROM t.content_hash)
);

-- A failed in-place change blocks a previously playable track without
-- updating tracks. A successful retry updates the track itself.
CREATE TRIGGER offline_file_unreadable AFTER UPDATE ON library_files
    FOR EACH ROW WHEN (OLD.status = 1 AND NEW.status IN (5, 6))
    EXECUTE FUNCTION sync_global_change('catalog');
