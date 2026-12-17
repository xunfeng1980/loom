# Input excludes both 8-byte magic sequences.
meta: {id: mcap_records, endian: le}
seq:
  - {id: records, type: record, repeat: eos}
types:
  record:
    seq:
      - {id: op, type: u1}
      - {id: len_body, type: u8}
      - {id: body, size: len_body}
