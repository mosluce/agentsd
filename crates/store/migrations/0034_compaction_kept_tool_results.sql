-- compaction-clear-kept-tool-results D1: what a summary's requests cut.
-- `kept_through_seq` is the last message the compaction job loaded (the end
-- of the runs kept verbatim) and `kept_tool_result_max_chars` the length
-- tool results in `through_seq < seq <= kept_through_seq` are cut to. Both
-- NULL (every row before this migration, or written with the setting off):
-- nothing is cut. Recorded on the row, not read from the configuration, so
-- every request using one summary has the same shape (the cache stays warm).
--
-- Purely additive. An older binary ignores the columns (it sends the kept
-- runs whole), but the migrator refuses to start once this migration is
-- applied and missing from its sources: a rollback restores the backup.
ALTER TABLE conversation_compactions
    ADD COLUMN kept_through_seq INTEGER CHECK (kept_through_seq >= 1);
ALTER TABLE conversation_compactions
    ADD COLUMN kept_tool_result_max_chars INTEGER CHECK (kept_tool_result_max_chars >= 1);
