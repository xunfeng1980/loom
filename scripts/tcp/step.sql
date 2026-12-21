-- DuckDB binds and unpacks the segment, connects scalar programs and stores
-- their outputs. All protocol branches are in rules.sql.
INSERT INTO history
WITH prev AS (FROM history ORDER BY step DESC LIMIT 1),
wire AS (SELECT hex(?::BLOB) AS h),
packet AS (
    SELECT ('0x'||substr(h,1,4))::BIGINT AS src, ('0x'||substr(h,5,4))::BIGINT AS dst,
           ('0x'||substr(h,25,2))::BIGINT AS hdr, ('0x'||substr(h,27,2))::BIGINT AS flags,
           word32(h,9) AS seq_no, word32(h,17) AS ack_no,
           substr(h,41) AS payload_hex, length(payload_hex)//2 AS n,
           tcp_kind(flags,n,ack_no) AS kind
    FROM wire
),
decision AS (
    SELECT step, phase, cn, sn, seq_no, payload_hex, n,
           tcp_event(src,dst,hdr,
                     tcp_special(phase,kind,seq_no,cn,tcp_wrap(tcp_next(seq_no,0,1,0))),
                     seq_no,cn,ack_no,sn,tcp_in_order(phase,kind)) AS ev
    FROM prev CROSS JOIN packet
)
SELECT step+1, ev, tcp_phase(phase,ev),
       tcp_wrap(tcp_advance(cn,seq_no,n,ev)), tcp_wrap(tcp_advance(sn,sn,n,ev)),
       tcp_reply_seq(sn,ev),
       [tcp_reply_flags(ev,1),tcp_reply_flags(ev,2)][:tcp_reply_count(ev)],
       unhex(substr(payload_hex,1,2*tcp_echo_bytes(ev,n)))
FROM decision
RETURNING event, phase, cn, sn, reply_seq, reply_flags, chunk;
