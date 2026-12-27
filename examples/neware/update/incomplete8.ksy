# Inspect an unclosed NDA 8 stream with one opening marker and a partial
# next measurement. Report the record shape only. Do not export a prefix.
meta:
  id: neware
  endian: le
seq:
  - contents: [0x4e, 0x45, 0x57, 0x41, 0x52, 0x45]
  - size: 8
  - id: file_version
    type: u2
    valid:
      any-of: [8]
  - id: range_start
    type: u4
    valid:
      expr: _ >= 80 and _ <= _io.size
  - id: range_length
    type: u4
    valid:
      expr: _ >= 30 and _ <= _io.size - range_start
  - size: 24
  - id: info_start
    type: u4
    valid:
      expr: _ >= range_start + range_length and _ <= _io.size
  - id: info_bytes
    type: u4
    valid:
      expr: _ > 0 and _ <= _io.size - info_start
  - size: 8
  - id: samples_start
    type: u4
    valid:
      expr: _ == info_start + info_bytes and _ < _io.size
  - id: samples_bytes
    type: u4
    valid:
      expr: _ == 0 and (_io.size - samples_start) % 59 >= 5 and _io.size - samples_start >= 123
  - id: aux_start
    type: u4
    valid:
      expr: _ == 0 or _ == _io.size
  - contents: [0, 0, 0, 0]
  - size: range_start - 80 + 26
  - id: fixed_range
    type: s4
    valid:
      min: 1
  - size: samples_start - range_start - 30
  - id: samples
    type: point
    repeat: expr
    repeat-expr: (_io.size - samples_start) / 59
instances:
  available:
    value: (_io.size - samples_start) % 59
types:
  point:
    seq:
      - id: tag
        type: u1
        valid:
          expr: '_io.pos == _root.samples_start + 1 ? _ == 255 : _ == 0'
      - id: record_index
        type: u4
        valid:
          expr: '_io.pos == _root.samples_start + 5 ? _ == 1 : _ == (_io.pos - _root.samples_start - 5) / 59'
      - size: 54
      - id: next_tag
        type: u1
        valid: 0
        if: _io.size - _io.pos < 59
      - id: next_record
        type: u4
        valid:
          expr: _ == record_index + 1
        if: _io.size - _io.pos < 59
      - size-eos: true
        if: _io.size - _io.pos < 59
