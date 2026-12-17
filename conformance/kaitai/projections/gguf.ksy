meta: {id: gguf_header, endian: le}
seq:
  - {contents: GGUF}
  - {id: version, type: u4, valid: {min: 2, max: 3}}
  - {id: num_tensor_infos, type: u8}
  - {id: num_kv_pairs, type: u8}
