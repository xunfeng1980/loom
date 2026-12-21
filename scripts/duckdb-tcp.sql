-- Run from the repository root with a JIT build:
-- .tools/duckdb -no-init -unsigned -bail < scripts/duckdb-tcp.sql
-- Offline observer of one scripted connection. No sockets, checksum validation,
-- options, retransmission scheduler or out-of-order buffer. Only 20-byte headers.
LOAD 'target/udf-jit/loom.duckdb_extension';

CREATE FUNCTION tcp_u32(hi BIGINT, lo BIGINT) AS hi * 65536 + lo USING LOOM;
CREATE FUNCTION tcp_next(s BIGINT, n BIGINT, syn BIGINT, fin BIGINT)
AS s + n + syn + fin USING LOOM;

CREATE MACRO word32(h, pos) AS tcp_u32(
    ('0x'||substr(h,pos,4))::BIGINT, ('0x'||substr(h,pos+4,4))::BIGINT);
CREATE MACRO advance_seq(s,n,flags) AS
    tcp_next(s,n,(flags & 2) >> 1,flags & 1) % 4294967296;

-- Hex TCP segments. Client port 50000, server port 8080. The network drops
-- the first "Hello". " Loom" arrives ahead of it. Both are retransmitted.
CREATE TEMP TABLE packets AS
WITH wire(i, delivery, h) AS (VALUES
 (1, 'rx',  'C3501F9000000064000000005002FFFF00000000'),
 (2, 'rx',  '1F90C350000001F4000000655012FFFF00000000'),
 (3, 'rx',  'C3501F9000000065000001F45010FFFF00000000'), -- invalid ACK
 (4, 'rx',  'C3501F9000000065000001F55010FFFF00000000'),
 (5, 'lost','C3501F9000000065000001F55018FFFF0000000048656C6C6F'),
 (6, 'rx',  'C3501F900000006A000001F55018FFFF00000000204C6F6F6D'),
 (7, 'rx',  '1F90C350000001F5000000655010FFFF00000000'),
 (8, 'rx',  'C3501F9000000065000001F55018FFFF0000000048656C6C6F'),
 (9, 'rx',  'C3501F9000000065000001F55018FFFF0000000048656C6C6F'), -- duplicate
 (10,'rx',  '1F90C350000001F50000006A5010FFFF00000000'),
 (11,'rx',  'C3501F900000006A000001F55018FFFF00000000204C6F6F6D'),
 (12,'rx',  '1F90C350000001F50000006F5010FFFF00000000'),
 (13,'rx',  'C3501F900000006F000001F55011FFFF00000000'),
 (14,'rx',  '1F90C350000001F5000000705010FFFF00000000'),
 (15,'rx',  '1F90C350000001F5000000705011FFFF00000000'),
 (16,'rx',  'C3501F9000000070000001F55010FFFF00000000'), -- stale final ACK
 (17,'rx',  'C3501F9000000070000001F65010FFFF00000000'),
 (18,'2MSL',NULL)
)
SELECT i, delivery, CASE WHEN delivery='2MSL' THEN 'timer'
       WHEN octet_length(unhex(h)) < 20 OR substr(h,25,2)<>'50' THEN error('bad header')
       WHEN starts_with(h,'C3501F90') THEN 'client'
       WHEN starts_with(h,'1F90C350') THEN 'server' ELSE error('bad ports') END AS src,
       word32(h,9) AS seq_no, word32(h,17) AS ack_no,
       ('0x'||substr(h,27,2))::BIGINT AS flags, unhex(substr(h,41)) AS payload
FROM wire;

-- cn and sn are the next sequence numbers expected FROM client and server.
-- The fixture uses small sequence numbers, so ordinary ordering detects gaps.
CREATE TEMP TABLE trace AS
WITH RECURSIVE flow(i,client,server,cn,sn,body,event) AS (
 SELECT 0,'CLOSED','LISTEN',0::BIGINT,0::BIGINT,''::BLOB,'START'
 UNION ALL
 SELECT p.i,
   CASE action WHEN 'SYN' THEN 'SYN_SENT' WHEN 'SYN_ACK' THEN 'ESTABLISHED'
     WHEN 'CLIENT_FIN' THEN 'FIN_WAIT_1' WHEN 'FIN_ACK' THEN 'FIN_WAIT_2'
     WHEN 'SERVER_FIN' THEN 'TIME_WAIT' WHEN 'EXPIRE' THEN 'CLOSED' ELSE client END,
   CASE action WHEN 'SYN' THEN 'SYN_RCVD' WHEN 'OPEN' THEN 'ESTABLISHED'
     WHEN 'CLIENT_FIN' THEN 'CLOSE_WAIT' WHEN 'SERVER_FIN' THEN 'LAST_ACK'
     WHEN 'FINAL_ACK' THEN 'CLOSED' ELSE server END,
   CASE WHEN action IN ('SYN','DATA','CLIENT_FIN') THEN next_seq ELSE cn END,
   CASE WHEN action IN ('SYN_ACK','SERVER_FIN') THEN next_seq ELSE sn END,
   CASE WHEN action='DATA' THEN body||payload ELSE body END, action
 FROM flow f JOIN packets p ON p.i=f.i+1
 CROSS JOIN LATERAL (SELECT src='client' AS from_client, octet_length(payload) AS n,
   CASE WHEN src='client' THEN cn ELSE sn END AS expected_seq,
   CASE WHEN src='client' THEN sn ELSE cn END AS expected_ack) a
 CROSS JOIN LATERAL (SELECT advance_seq(seq_no,n,flags) AS next_seq, CASE
   WHEN delivery='lost' THEN 'LOSS'
   WHEN src='timer' AND client='TIME_WAIT' AND server='CLOSED' THEN 'EXPIRE'
   WHEN from_client AND server='LISTEN' AND flags=2 AND n=0 THEN 'SYN'
   WHEN ack_no<>expected_ack THEN 'BAD_ACK'
   WHEN src='server' AND client='SYN_SENT' AND flags=18 AND n=0 THEN 'SYN_ACK'
   WHEN seq_no<expected_seq THEN 'DUPLICATE'
   WHEN seq_no>expected_seq THEN 'GAP'
   WHEN from_client AND client='ESTABLISHED' AND server='SYN_RCVD' AND flags=16 AND n=0 THEN 'OPEN'
   WHEN client='ESTABLISHED' AND server='ESTABLISHED' THEN CASE
     WHEN from_client AND flags=24 AND n>0 THEN 'DATA'
     WHEN from_client AND flags=17 AND n=0 THEN 'CLIENT_FIN'
     WHEN src='server' AND flags=16 AND n=0 THEN 'ACK'
     ELSE 'UNEXPECTED' END
   WHEN src='server' AND client='FIN_WAIT_1' AND flags=16 AND n=0 THEN 'FIN_ACK'
   WHEN src='server' AND client='FIN_WAIT_2' AND flags=17 AND n=0 THEN 'SERVER_FIN'
   WHEN from_client AND server='LAST_ACK' AND flags=16 AND n=0 THEN 'FINAL_ACK'
   ELSE 'UNEXPECTED' END AS action) b
)
SELECT * FROM flow;

SELECT i, event, client, server, cn, sn, decode(body) AS received FROM trace ORDER BY i;

-- Independent trace expectations, including non-advancing failure paths.
SELECT CASE WHEN count(*)=19
 AND count(sn)=19 AND count(client)=19 AND count(server)=19 AND count(body)=19
 AND list(event ORDER BY i)=[
 'START','SYN','SYN_ACK','BAD_ACK','OPEN','LOSS','GAP','ACK','DATA','DUPLICATE',
 'ACK','DATA','ACK','CLIENT_FIN','FIN_ACK','SERVER_FIN','BAD_ACK','FINAL_ACK','EXPIRE']
 AND list(cn ORDER BY i)=[0,101,101,101,101,101,101,101,106,106,106,111,111,112,112,112,112,112,112]
 AND bool_and(sn=CASE WHEN i<2 THEN 0 WHEN i<15 THEN 501 ELSE 502 END)
 AND bool_and(client=CASE WHEN i IN (0,18) THEN 'CLOSED' WHEN i=1 THEN 'SYN_SENT'
    WHEN i<13 THEN 'ESTABLISHED' WHEN i=13 THEN 'FIN_WAIT_1' WHEN i=14 THEN 'FIN_WAIT_2' ELSE 'TIME_WAIT' END)
 AND bool_and(server=CASE WHEN i=0 THEN 'LISTEN' WHEN i<4 THEN 'SYN_RCVD'
    WHEN i<13 THEN 'ESTABLISHED' WHEN i<15 THEN 'CLOSE_WAIT' WHEN i<17 THEN 'LAST_ACK' ELSE 'CLOSED' END)
 AND bool_and(decode(body)=CASE WHEN i<8 THEN '' WHEN i<11 THEN 'Hello' ELSE 'Hello Loom' END)
 AND advance_seq(4294967295,0,2)=0 AND advance_seq(4294967294,3,16)=1
 THEN 'PASS' ELSE error('TCP replay mismatch') END AS replay FROM trace;
