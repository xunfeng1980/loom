meta: {id: gzip_header, endian: le}
seq:
  - {contents: [0x1f, 0x8b]}
  - {id: compression_method, type: u1, valid: 8}
  - {contents: [0]}
  - {id: mod_time, type: u4}
  - {id: compression_strength, type: u1}
  - {id: os, type: u1}
