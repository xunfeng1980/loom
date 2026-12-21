-- One bound datagram per step. Only the SQL transition chooses reply flags
-- and payload. The host appends at most 64 rows for one loopback peer.
INSERT INTO history
WITH prev AS (FROM history ORDER BY step DESC LIMIT 1),
wire AS (SELECT hex(?::BLOB) AS h),
packet AS (
    SELECT starts_with(h,'C3501F90') AND substr(h,25,2)='50' AS valid,
           word32(h,9) AS seq_no, word32(h,17) AS ack_no,
           ('0x'||substr(h,27,2))::BIGINT AS flags, unhex(substr(h,41)) AS payload
    FROM wire
),
decision AS (
    SELECT step, phase, cn, sn, seq_no, flags, payload, n, CASE
        WHEN NOT valid THEN 'BAD_HEADER'
        WHEN phase='LISTEN' AND flags=2 AND n=0 AND ack_no=0 THEN 'SYN'
        WHEN phase='SYN_RCVD' AND flags=2 AND n=0 AND ack_no=0
             AND advance_seq(seq_no,0,2)=cn THEN 'RESEND_SYN_ACK'
        WHEN phase='LISTEN' THEN 'IGNORE'
        WHEN phase='ESTABLISHED' AND flags=24 AND n>0 AND seq_no<>cn THEN 'REPEAT_ACK'
        WHEN ack_no<>sn OR seq_no<>cn THEN 'IGNORE'
        WHEN phase='SYN_RCVD' AND flags=16 AND n=0 THEN 'OPEN'
        WHEN phase='ESTABLISHED' AND flags=24 AND n>0 THEN 'ECHO'
        WHEN phase='ESTABLISHED' AND flags=17 AND n=0 THEN 'FIN'
        WHEN phase='LAST_ACK' AND flags=16 AND n=0 THEN 'CLOSE'
        ELSE 'IGNORE' END AS action
    FROM prev CROSS JOIN packet CROSS JOIN LATERAL (SELECT octet_length(payload) AS n)
)
SELECT step+1, action,
    CASE action WHEN 'SYN' THEN 'SYN_RCVD' WHEN 'OPEN' THEN 'ESTABLISHED'
        WHEN 'FIN' THEN 'LAST_ACK' WHEN 'CLOSE' THEN 'CLOSED' ELSE phase END,
    CASE WHEN action IN ('SYN','ECHO','FIN') THEN advance_seq(seq_no,n,flags) ELSE cn END,
    CASE WHEN action IN ('SYN','ECHO','FIN') THEN advance_seq(sn,n,flags) ELSE sn END,
    CASE WHEN action='RESEND_SYN_ACK' THEN sn-1 ELSE sn END,
    CASE action WHEN 'SYN' THEN [18] WHEN 'RESEND_SYN_ACK' THEN [18]
        WHEN 'ECHO' THEN [24] WHEN 'REPEAT_ACK' THEN [16] WHEN 'FIN' THEN [16,17] ELSE [] END,
    CASE WHEN action='ECHO' THEN payload ELSE ''::BLOB END
FROM decision
RETURNING event, phase, cn, sn, reply_seq, reply_flags, chunk;
