SET LOCAL client_min_messages = warning;
SELECT pg_advisory_xact_lock(7065);

CREATE TABLE IF NOT EXISTS jobs (
  id            bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  queue         text NOT NULL,
  payload       bytea NOT NULL,
  header_names  text[] NOT NULL,
  header_values bytea[] NOT NULL,
  dedup_key     text,
  -- When the job may run, or when the lease of its worker ends.
  due           timestamptz NOT NULL,
  leased        boolean NOT NULL DEFAULT false,
  generation    bigint NOT NULL DEFAULT 0,
  attempt       integer NOT NULL DEFAULT 0,
  lost          integer NOT NULL DEFAULT 0,
  dead          boolean NOT NULL DEFAULT false,
  error         text
);
CREATE INDEX IF NOT EXISTS jobs_due ON jobs (due, id) WHERE NOT dead;
CREATE INDEX IF NOT EXISTS jobs_key ON jobs (queue, dedup_key) WHERE dedup_key IS NOT NULL;

-- Keys pushed with `dedup_for`, which outlive their job.
CREATE TABLE IF NOT EXISTS job_keys (
  queue     text NOT NULL,
  dedup_key text NOT NULL,
  job       bigint NOT NULL,
  until     timestamptz NOT NULL,
  PRIMARY KEY (queue, dedup_key)
);
CREATE INDEX IF NOT EXISTS job_keys_until ON job_keys (until);

CREATE OR REPLACE FUNCTION push_job(
  to_queue text, payload bytea, names text[], vals bytea[], key text, key_for interval,
  delay interval, OUT job bigint, OUT duplicate boolean
) LANGUAGE plpgsql AS $$
BEGIN
  duplicate := false;
  IF key IS NOT NULL THEN
    -- One push of a key at a time. Each statement below sees what the one before it stored.
    PERFORM pg_advisory_xact_lock(hashtext(to_queue), hashtext(key));
    SELECT id INTO job FROM jobs
      WHERE queue = to_queue AND dedup_key = key AND NOT dead AND (NOT leased OR due <= now())
      ORDER BY id LIMIT 1;
    IF job IS NULL THEN
      SELECT k.job INTO job FROM job_keys k
        WHERE k.queue = to_queue AND k.dedup_key = key AND until > now();
    END IF;
    IF job IS NOT NULL THEN
      duplicate := true;
      RETURN;
    END IF;
  END IF;
  INSERT INTO jobs (queue, payload, header_names, header_values, dedup_key, due)
    VALUES (to_queue, payload, names, vals, key, now() + delay)
    RETURNING id INTO job;
  IF key IS NOT NULL AND key_for IS NOT NULL THEN
    INSERT INTO job_keys VALUES (to_queue, key, job, now() + key_for)
      ON CONFLICT (queue, dedup_key) DO UPDATE SET job = excluded.job, until = excluded.until;
    DELETE FROM job_keys WHERE ctid IN (
      SELECT ctid FROM job_keys WHERE until <= now() LIMIT 100 FOR UPDATE SKIP LOCKED);
  END IF;
END $$;
