-- Trusted example for one conventional MP4 with avc1 and mp4a tracks.
-- All box positions are zero-based and ends exclusive. BLOB slices are one-based.
WITH RECURSIVE src AS MATERIALIZED (
    SELECT content, octet_length(content) AS n FROM read_blob(getvariable('mp4'))
), boxes(kind, body, box_end, parent_end, track) AS (
    SELECT 'root', 0::BIGINT, n, n, 0::BIGINT FROM src
    UNION ALL
    -- Visit the first child of each known container and the next sibling of each box.
    SELECT decode(content[p+5:p+8]), p+8,
           CASE WHEN p+8 <= bound AND bytes BETWEEN 8 AND bound-p
                THEN p+bytes ELSE error('Invalid or unsupported MP4 box size') END,
           bound, track
    FROM (
        SELECT *, content[p+1:p+4]::BIT::UINTEGER AS bytes
        FROM (
            SELECT CASE WHEN down THEN body + CASE kind WHEN 'stsd' THEN 8
                                                       WHEN 'avc1' THEN 78 ELSE 0 END
                        ELSE box_end END AS p,
                   IF(down, box_end, parent_end) AS bound,
                   IF(down AND kind='trak', body, track) AS track
            FROM boxes CROSS JOIN (VALUES (true), (false)) AS edge(down)
            WHERE NOT down OR kind IN ('root','moov','trak','mdia','minf','stbl','edts','stsd','avc1')
        ) edges CROSS JOIN src
        WHERE p < bound
    ) headers
), fields AS MATERIALIZED (
    SELECT track, kind,
           CASE WHEN kind IN ('mvhd','tkhd','elst','mdhd') AND loom_u8(content, body::INTEGER) <> 0
                THEN error('Expected version 0 MP4 time fields')
                ELSE content[body+1:box_end] END AS b
    FROM boxes CROSS JOIN src
    WHERE kind IN ('mvhd','tkhd','elst','mdhd','avc1','mp4a','avcC',
                   'stco','stsc','stsz','stts','ctts','stss')
), tracks AS (
    -- Version 0 time fields and one normal-speed edit per track.
    SELECT track,
           max(CASE WHEN kind='tkhd' THEN b[13:16]::BIT::UINTEGER END) AS track_id,
           max(CASE WHEN kind='mdhd' THEN b[13:16]::BIT::UINTEGER END) AS timescale,
           max(CASE WHEN kind='elst' THEN
               CASE WHEN b[5:8]::BIT::UINTEGER=1 AND b[17:20]::BIT::UINTEGER=65536
                    THEN b[13:16]::BIT::INTEGER ELSE error('Expected one unit-rate edit') END
           END) AS media_start,
           max(CASE WHEN kind='elst' THEN b[9:12]::BIT::UINTEGER END) AS movie_ticks,
           max(CASE WHEN kind IN ('avc1','mp4a') THEN kind END) AS codec,
           max(CASE WHEN kind='avc1' THEN b[25:26]::BIT::USMALLINT END) AS width,
           max(CASE WHEN kind='avc1' THEN b[27:28]::BIT::USMALLINT END) AS height,
           max(CASE WHEN kind='mp4a' THEN b[17:18]::BIT::USMALLINT END) AS channels,
           max(CASE WHEN kind='mp4a' THEN b[25:26]::BIT::USMALLINT END) AS sample_rate,
           max(CASE WHEN kind='avcC' THEN b END) AS avcc,
           bool_or(kind='stss') AS has_sync
    FROM fields WHERE track <> 0 GROUP BY track
), sample_tables AS (
    -- Compact big-endian tables. stsz carries an extra default-size field.
    SELECT *, IF(kind='stsz', 12, 8) AS hdr,
           CASE kind WHEN 'stsc' THEN 12 WHEN 'stts' THEN 8 WHEN 'ctts' THEN 8 ELSE 4 END AS stride,
           b[hdr-3:hdr]::BIT::UINTEGER::BIGINT AS cnt
    FROM fields WHERE kind IN ('stco','stsc','stsz','stts','ctts','stss')
), entries AS MATERIALIZED (
    SELECT track, kind, i, b[p+1:p+4]::BIT::UINTEGER::BIGINT AS x,
           CASE WHEN stride >= 8 THEN b[p+5:p+8]::BIT::UINTEGER::BIGINT END AS y
    FROM (
        SELECT *, unnest(range(1, CASE WHEN loom_u8(b,0)=0 AND hdr+cnt*stride=octet_length(b)
                                         AND (kind<>'stsz' OR b[5:8]::BIT::UINTEGER=0)
                                       THEN cnt+1 ELSE error('Unsupported MP4 sample table') END)) AS i,
               hdr + (i-1)*stride AS p
        FROM sample_tables
    ) expanded
), chunks AS (
    -- stsc supplies the sample count for a run of chunks. stco locates each chunk.
    SELECT c.track, c.i AS chunk, c.x AS chunk_pos,
           sum(r.y) OVER (PARTITION BY c.track ORDER BY c.i) AS last_sample
    FROM (SELECT * FROM entries WHERE kind='stco') c
    ASOF JOIN (SELECT * FROM entries WHERE kind='stsc') r
      ON c.track=r.track AND c.i>=r.x
), runs AS (
    SELECT track, kind, sum(x) OVER (PARTITION BY track, kind ORDER BY i) AS last_sample, y AS ticks
    FROM entries WHERE kind IN ('stts','ctts')
), samples AS MATERIALIZED (
    -- Map each sample number to its chunk, decoding time and composition offset.
    SELECT s.track, s.i, s.x AS size_bytes, c.chunk_pos,
           (c.chunk_pos + sum(s.x) OVER (PARTITION BY s.track, c.chunk ORDER BY s.i) - s.x)::BIGINT AS pos,
           d.ticks AS duration, coalesce(o.ticks, 0) AS delay, k.x IS NOT NULL AS sync
    FROM (SELECT * FROM entries WHERE kind='stsz') s
    ASOF JOIN chunks c ON s.track=c.track AND s.i<=c.last_sample
    ASOF JOIN (SELECT * FROM runs WHERE kind='stts') d ON s.track=d.track AND s.i<=d.last_sample
    ASOF LEFT JOIN (SELECT * FROM runs WHERE kind='ctts') o ON s.track=o.track AND s.i<=o.last_sample
    LEFT JOIN (SELECT * FROM entries WHERE kind='stss') k ON s.track=k.track AND s.i=k.x
), chunk_data AS MATERIALIZED (
    -- Slice once per chunk to avoid copying a full file per packet.
    SELECT chunk_pos,
           CASE WHEN chunk_pos>=body AND chunk_end<=box_end
                THEN content[chunk_pos+1:chunk_end] ELSE error('Chunk outside mdat') END AS data
    FROM (SELECT chunk_pos, max(pos+size_bytes) AS chunk_end FROM samples GROUP BY chunk_pos)
    CROSS JOIN (
        SELECT CASE WHEN count(*)=1 THEN min(body) ELSE error('Expected one mdat') END AS body,
               max(box_end) AS box_end FROM boxes WHERE kind='mdat'
    ) CROSS JOIN src
), timeline AS (
    -- Convert media time to the edited timeline before computing display time.
    SELECT *, (sum(duration) OVER (PARTITION BY track ORDER BY i) - duration - media_start)::BIGINT AS dts
    FROM samples JOIN tracks USING (track)
)
SELECT track_id, codec, width, height, channels, sample_rate, i-1 AS packet_no,
       movie_ticks / (SELECT b[13:16]::BIT::UINTEGER FROM fields WHERE kind='mvhd') AS track_seconds,
       timescale, duration, dts, dts+delay AS pts, (dts+delay)/timescale AS pts_s,
       (NOT has_sync OR sync) AS is_sync, pos, size_bytes,
       IF(i=1, avcc, NULL) AS avcc,
       data[pos-chunk_pos+1:pos-chunk_pos+size_bytes] AS payload
FROM timeline JOIN chunk_data USING (chunk_pos);
