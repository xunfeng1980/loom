# Neware finished files only. One main block with no trailing auxiliary block.
meta:
  id: neware
  endian: le
seq:
  - contents: [0x4e, 0x45, 0x57, 0x41, 0x52, 0x45]
  - size: 8
  - id: file_version
    type: u2
    valid:
      any-of: [22, 23, 26, 29]
  - id: range_start
    type: u4
    valid:
      expr: _ >= 196 and _ <= _io.size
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
      expr: _ >= info_start + info_bytes and _ < _io.size
  - id: samples_bytes
    type: u4
    valid:
      expr: _ == _io.size - samples_start and _ % 86 == 0 and _ >= 172
  - id: aux_start
    type: u4
    valid:
      expr: _ == 0 or _ == _io.size
  - contents: [0, 0, 0, 0]
  - size: 108
  # Optional block between test information and the first point.
  - id: extension_start
    type: u4
    valid:
      expr: _ == info_start + info_bytes
  - id: extension_bytes
    type: u4
    valid:
      expr: _ == samples_start - extension_start
  - size: range_start - 196 + 26
  - id: fixed_range
    type: s4
    valid:
      min: 1
  - size: samples_start - range_start - 30
  - id: samples
    type: point
    repeat: expr
    repeat-expr: (_io.size - samples_start) / 86
types:
  point:
    seq:
      - id: tag
        type: u2
        valid:
          expr: '_io.pos == _root.samples_start + 2 ? _ == 170 : (_ == 85 or _ == 170)'
      - id: record_index
        type: u4
        valid:
          expr: _ > 0 and _ <= _root.samples_bytes / 86 and (_io.pos != _root.samples_start + 6 or _ == 1)
      - size: 16
      - id: voltage_raw
        type: s4
      - id: current_raw
        type: s4
      - size: 48
      - id: row_range
        type: s4
        valid:
          expr: tag != 85 or _ >= 0
      - size: 4
