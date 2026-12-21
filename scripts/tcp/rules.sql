-- Each function is a bounded BIGINT L2S1 projection. Codes are local to this demo.
-- States: 0 LISTEN, 1 SYN_RCVD, 2 ESTABLISHED, 3 LAST_ACK, 4 CLOSED.
-- Events: 0 IGNORE, 1 BAD_HEADER, 2 SYN, 3 RESEND_SYN_ACK, 4 REPEAT_ACK,
--         5 OPEN, 6 ECHO, 7 FIN, 8 CLOSE.

-- Keep the flags of a supported segment, or zero for an invalid shape.
CREATE FUNCTION tcp_kind(f BIGINT, n BIGINT, ack_no BIGINT) AS CASE
    WHEN f=2 AND n=0 AND ack_no=0 THEN 2
    WHEN f=16 AND n=0 THEN 16
    WHEN f=24 AND n>0 THEN 24
    WHEN f=17 AND n=0 THEN 17
    ELSE 0 END USING LOOM;

-- Special cases before checking the normal sequence/acknowledgment pair.
CREATE FUNCTION tcp_special(st BIGINT, k BIGINT, seq_no BIGINT, cn BIGINT, after_syn BIGINT) AS CASE
    WHEN st=0 AND k=2 THEN 2
    WHEN st=1 AND k=2 AND after_syn=cn THEN 3
    WHEN st=2 AND k=24 AND seq_no<>cn THEN 4
    ELSE 0 END USING LOOM;

CREATE FUNCTION tcp_in_order(st BIGINT, k BIGINT) AS CASE
    WHEN st=1 AND k=16 THEN 5
    WHEN st=2 AND k=24 THEN 6
    WHEN st=2 AND k=17 THEN 7
    WHEN st=3 AND k=16 THEN 8
    ELSE 0 END USING LOOM;

CREATE FUNCTION tcp_event(src BIGINT, dst BIGINT, hdr BIGINT, special BIGINT,
                          seq_no BIGINT, cn BIGINT, ack_no BIGINT, sn BIGINT, normal BIGINT)
AS CASE
    WHEN src<>50000 OR dst<>8080 OR hdr<>80 THEN 1
    WHEN special<>0 THEN special
    WHEN seq_no<>cn OR ack_no<>sn THEN 0
    ELSE normal END USING LOOM;

CREATE FUNCTION tcp_phase(st BIGINT, ev BIGINT) AS CASE
    WHEN ev=2 THEN 1 WHEN ev=5 THEN 2 WHEN ev=7 THEN 3 WHEN ev=8 THEN 4
    ELSE st END USING LOOM;

-- Inputs are u32 fields and at most 1024 payload bytes. One wrap suffices.
CREATE FUNCTION tcp_wrap(v BIGINT) AS CASE
    WHEN v>=4294967296 THEN v-4294967296 ELSE v END USING LOOM;

CREATE FUNCTION tcp_advance(prev_seq BIGINT, base_seq BIGINT, n BIGINT, ev BIGINT) AS CASE
    WHEN ev=2 OR ev=7 THEN base_seq+1
    WHEN ev=6 THEN base_seq+n ELSE prev_seq END USING LOOM;

CREATE FUNCTION tcp_reply_seq(sn BIGINT, ev BIGINT) AS CASE
    WHEN ev=3 THEN sn-1 ELSE sn END USING LOOM;

CREATE FUNCTION tcp_reply_count(ev BIGINT) AS CASE
    WHEN ev=7 THEN 2 WHEN ev=2 OR ev=3 OR ev=4 OR ev=6 THEN 1
    ELSE 0 END USING LOOM;

CREATE FUNCTION tcp_reply_flags(ev BIGINT, slot_no BIGINT) AS CASE
    WHEN ev=7 AND slot_no=2 THEN 17
    WHEN slot_no<>1 THEN 0
    WHEN ev=2 OR ev=3 THEN 18
    WHEN ev=4 OR ev=7 THEN 16
    WHEN ev=6 THEN 24
    ELSE 0 END USING LOOM;

CREATE FUNCTION tcp_echo_bytes(ev BIGINT, n BIGINT) AS CASE
    WHEN ev=6 THEN n ELSE 0 END USING LOOM;
