meta: {id: pcm_wave, endian: le}
seq:
  - {contents: RIFF}
  - {id: len, type: u4}
  - {contents: "WAVEfmt "}
  - {id: len_fmt, type: u4, valid: 16}
  - {id: format, type: u2, valid: 1}
  - {id: channels, type: u2}
  - {id: sample_rate, type: u4}
  - {id: byte_rate, type: u4}
  - {id: block_align, type: u2}
  - {id: bits_per_sample, type: u2}
  - {contents: data}
  - {id: len_data, type: u4}
  - {id: data, size: len_data}
