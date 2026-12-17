meta: {id: zip_local_file, endian: le}
seq:
  - {contents: [80, 75, 3, 4]}
  - {id: version, type: u2}
  - {contents: [0, 0]}
  - {id: compression_method, type: u2}
  - {id: mod_time, type: u2}
  - {id: mod_date, type: u2}
  - {id: crc32, type: u4}
  - {id: len_body_compressed, type: u4}
  - {id: len_body_uncompressed, type: u4}
  - {id: len_file_name, type: u2}
  - {id: len_extra, type: u2}
  - {id: file_name, type: str, encoding: ASCII, size: len_file_name}
  - {id: extra, size: len_extra}
  - {id: body, size: len_body_compressed}
