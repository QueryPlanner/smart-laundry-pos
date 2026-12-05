-- Keep the saved bill document for preview and explicit reprints without submitting it at checkout.
ALTER TABLE print_jobs ADD COLUMN skipped INTEGER NOT NULL DEFAULT 0
  CHECK(skipped IN (0,1) AND (skipped=0 OR (kind='bill' AND state='pending' AND source_job_id IS NULL)));
