# Memory schema migration

New databases contain seven business tables. `prompt_memories` has exactly 15 columns:

`id, topic_id, revision_no, scope_key, project, title, prompt, rationale, remark, status, invalid_at, superseded_by, metadata, created_at, updated_at`.

The retired memory qualifiers `environment`, `fact_time`, and `verification_status` are no longer read, written, returned, or accepted by memory curation. Run tags with the same names remain valid. New update snapshots omit these fields. The extraction worker ignores legacy `freeze_clusters` responses and no longer uses the cluster-freeze table.

## Upgrade existing installations

1. Back up the selected database and record row counts, IDs, and extraction progress. Check that every retired qualifier is NULL or its original `unknown` default. If meaningful values exist, preserve their facts before considering removal. Confirm the old freeze table is empty and no other application depends on it.
2. Deploy the new binary first. Explicit column projections and writes work with both the old and new schema. Startup does not drop retired columns/tables, and does not recreate them when absent. Verify reads, writes, curation, recall, and background workers against the existing schema.
3. Only after successful verification, explicitly remove unused objects from the intended database. For MySQL:

   ```sql
   SELECT COUNT(*) FROM prompt_memories
   WHERE environment IS NOT NULL OR fact_time IS NOT NULL
      OR verification_status <> 'unknown';
   SELECT COUNT(*) FROM prompt_memory_extract_cluster_freezes;
   -- Both counts must be zero before continuing.
   ALTER TABLE prompt_memories
     DROP COLUMN environment,
     DROP COLUMN fact_time,
     DROP COLUMN verification_status;
   DROP TABLE IF EXISTS prompt_memory_extract_cluster_freezes;
   ```

   For an existing SQLite database, the bundled SQLite supports separate `ALTER TABLE prompt_memories DROP COLUMN ...` statements. Perform the same checks and a SQLite-consistent backup first; run the explicit DDL in a transaction. Leaving unused columns/table in place is supported.

4. If existing `metadata.history` snapshots contain the retired keys, remove only those three top-level keys from each snapshot object. Keep all other keys, array order, bodies, revisions, and metadata intact. Lock each affected memory while reading and updating its metadata, or use an equivalent compare-and-swap. In MySQL, explicitly retain `updated_at=updated_at`; this cleanup is not a knowledge revision. Compare the complete row against the expected transformed row before committing. Do not recursively remove matching keys from arbitrary nested metadata or run tags.
5. Verify schema, retained IDs and progress, snapshot content preservation, and ongoing extraction/topic refinement. Keep the backup until acceptance completes.

No reset, truncation, or replay of runs, tags, memories, topics, source links, or job tables is required. Curation clients must stop sending the retired parameters; unknown fields are rejected rather than silently discarded.
