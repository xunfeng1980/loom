// Each adapter reads the *original* Kaitai parser. Prefix lengths and sliced
// inputs apply only to the independently authored layouts in projections/.
const assert = require('node:assert/strict')

module.exports = {
  'network/udp_datagram': { full: f => [f] },
  'network/tcp_segment': {
    // A missing conditional field is a nullable column, not an empty payload.
    full: ({ options, body, ...header }) => [{ ...header, options: options ?? null, body }],
    project: f => [{
      srcPort: f.srcPort, dstPort: f.dstPort, seqNum: f.seqNum, ackNum: f.ackNum,
      dataOffset: f.dataOffset, reserved: f.reserved, ...f.flags,
      windowSize: f.windowSize, checksum: f.checksum, urgentPointer: f.urgentPointer,
      options: f.options ?? new Uint8Array(), body: f.body,
    }],
  },
  'network/dns_packet': {
    prefix: 12,
    project: f => [{
      transactionId: f.transactionId, flags: f.flags.flag, qdcount: f.qdcount,
      ancount: f.ancount, nscount: f.nscount, arcount: f.arcount,
    }],
  },
  'network/pcap': {
    project: f => f.packets.map(p => ({ ...f.hdr, ...p })),
  },
  'archive/gzip': {
    // A byte removed from the end just shortens the raw DEFLATE span in
    // this schema. Cut inside the fixed header to exercise a genuine EOF.
    truncateAt: 9,
    full: f => {
      const entries = f.extras?.subfields.entries ?? []
      assert(entries.length <= 4)
      const subfields = {}
      for (let i = 0; i < 4; i++) {
        const entry = entries[i]
        subfields['entries_' + i] = {
          id: entry?.id ?? null, lenData: entry?.lenData ?? null, data: entry?.data ?? null,
        }
      }
      return [{
        magic: f.magic, compressionMethod: f.compressionMethod, flags: f.flags, modTime: f.modTime,
        extraFlagsDeflate: { compressionStrength: f.extraFlags?.compressionStrength ?? null },
        os: f.os, extras: { lenSubfields: f.extras?.lenSubfields ?? null, subfields },
        name: f.name ?? null, comment: f.comment ?? null, headerCrc16: f.headerCrc16 ?? null,
        body: f.body, bodyCrc32: f.bodyCrc32, lenUncompressed: f.lenUncompressed,
      }]
    },
    prefix: 10,
    project: f => [{
      compressionMethod: f.compressionMethod, modTime: f.modTime,
      compressionStrength: f.extraFlags.compressionStrength, os: f.os,
    }],
  },
  'archive/zip': {
    // One local file, no directory. Compute the boundary from the known fixture.
    prefix: 30 + 'hello.txt'.length + 'hello, Loom!\n'.length,
    project: f => {
      const { header: h, body } = f.sections[0].body
      const { time, date } = h.fileModTime
      return [{
        version: h.version, compressionMethod: h.compressionMethod,
        modTime: (time.hour << 11) | (time.minute << 5) | time.secondDiv2,
        modDate: (date.yearMinus1980 << 9) | (date.month << 5) | date.day,
        crc32: h.crc32, lenBodyCompressed: h.lenBodyCompressed,
        lenBodyUncompressed: h.lenBodyUncompressed, lenFileName: h.lenFileName,
        lenExtra: h.lenExtra, fileName: h.fileName, extra: h._raw_extra, body,
      }]
    },
  },
  'database/sqlite3': {
    prefix: 100,
    project: ({ magic, rootPage, ...header }) => [header],
  },
  'executable/elf': {
    prefix: 64,
    project: ({ magic, pad, header, ...ident }) => [{ ...ident, ...header }],
  },
  'image/png': {
    project: f => f.chunks.map(c => ({
      ihdrLen: f.ihdrLen, ...f.ihdr, ihdrCrc: f.ihdrCrc, ...c,
    })),
  },
  'image/bmp': {
    prefix: 30,
    project: f => {
      const { fileType, ...file } = f.fileHdr
      const { bitmapInfoExt, ...header } = f.dibInfo.header
      return [{ ...file, ...header }]
    },
  },
  'image/gif': {
    prefix: 13,
    project: f => [{ version: f.hdr.version, ...f.logicalScreenDescriptor }],
  },
  'media/au': {
    // The upstream sequence ends at ofs_data. Its payload is not consumed,
    // so strict whole-input execution must reject the four trailing bytes.
    unconsumed: 4,
    truncateAt: 27,
    full: f => [{ magic: f.magic, ofsData: f.ofsData, header: f.header, lenData: f.lenData }],
    prefix: 28,
    project: f => [{ ofsData: f.ofsData, ...f.header }],
  },
  'media/stl': {
    full: f => f.triangles.map(t => ({ header: f.header, numTriangles: f.numTriangles, ...t })),
  },
  'media/wav': {
    project: f => {
      const [fmt, pcm] = f.subchunks
      const h = fmt.chunkData
      return [{
        len: f.chunk.len, lenFmt: fmt.chunk.len, format: h.wFormatTag, channels: h.nChannels,
        sampleRate: h.nSamplesPerSec, byteRate: h.nAvgBytesPerSec, blockAlign: h.nBlockAlign,
        bitsPerSample: h.wBitsPerSample, lenData: pcm.chunk.len, data: pcm.chunkData.data,
      }]
    },
  },
  'serialization/bson': {
    oracle: f => {
      const [field] = f.fields.elements
      assert.deepEqual([field.name.str, field.content], ['x', 42])
    },
  },
  'serialization/msgpack': {
    oracle: f => {
      const [field] = f.mapElements
      assert.deepEqual([field.key.strValue, field.value.intValue], ['x', 42])
    },
  },
  'ml/gguf': {
    prefix: 24,
    project: ({ body: b }) => [{
      version: b.version, numTensorInfos: b.numTensorInfos, numKvPairs: b.numKvPairs,
    }],
  },
  'geospatial/shapefile_index': {
    full: f => {
      // The JS backend drops the underscore before a digit in unused_field_1, etc.
      const header = Object.fromEntries(Object.entries(f.header).map(([key, value]) =>
        [key.replace(/^unusedField(\d+)$/, 'unusedField_$1'), value]))
      return f.records.map(r => ({ header, ...r }))
    },
  },
  'log/glibc_utmp': { full: f => f.records },
}
