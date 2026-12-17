meta: {id: png_chunks, endian: be}
seq:
  - {contents: [137, 80, 78, 71, 13, 10, 26, 10]}
  - {id: ihdr_len, type: u4, valid: 13}
  - {contents: IHDR}
  - {id: width, type: u4}
  - {id: height, type: u4}
  - {id: bit_depth, type: u1}
  - {id: color_type, type: u1}
  - {id: compression_method, type: u1}
  - {id: filter_method, type: u1}
  - {id: interlace_method, type: u1}
  - {id: ihdr_crc, type: u4}
  - {id: chunks, type: chunk, repeat: eos}
types:
  chunk:
    seq:
      - {id: len, type: u4}
      - {id: type_raw, size: 4}
      - {id: body, size: len}
      - {id: crc, type: u4}
