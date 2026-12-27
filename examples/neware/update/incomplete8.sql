-- Diagnostic only. No measurement values will be returned.
SELECT 'INCOMPLETE' AS status, record_index AS last_complete_id,
       next_record AS next_id, available AS bytes_present, 59 AS bytes_required
FROM neware
WHERE next_record IS NOT NULL;
