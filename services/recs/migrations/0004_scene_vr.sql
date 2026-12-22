-- recs: recognise VR scenes so phones and computers can leave them out (DESIGN.md section 7).
-- vr_file: the primary file's name or frame says VR (worked out at sync; the name isn't stored).
ALTER TABLE scene
  ADD COLUMN width   integer,
  ADD COLUMN vr_file boolean NOT NULL DEFAULT false;

-- Existing rows learn width and vr_file at the next full sync: make that the next round.
UPDATE sync_state SET last_ok_at = NULL WHERE job = 'full';
