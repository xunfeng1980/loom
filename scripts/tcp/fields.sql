CREATE FUNCTION tcp_u32(hi BIGINT, lo BIGINT) AS hi * 65536 + lo USING LOOM;
CREATE FUNCTION tcp_next(s BIGINT, n BIGINT, syn BIGINT, fin BIGINT)
AS s + n + syn + fin USING LOOM;

CREATE MACRO word32(h, pos) AS tcp_u32(
    ('0x'||substr(h,pos,4))::BIGINT, ('0x'||substr(h,pos+4,4))::BIGINT);
CREATE MACRO advance_seq(s,n,flags) AS
    tcp_next(s,n,(flags & 2) >> 1,flags & 1) % 4294967296;
