meta: {id: au_header, endian: be}
seq:
  - {contents: ".snd"}
  - {id: ofs_data, type: u4}
  - {id: data_size, type: u4}
  - {id: encoding, type: u4}
  - {id: sample_rate, type: u4}
  - {id: num_channels, type: u4}
  - {id: comment, type: str, size: ofs_data - 24, encoding: ASCII, terminator: 0}
