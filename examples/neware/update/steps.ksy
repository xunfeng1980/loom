# Neware NDA 130, single BTS9 block, record 19 (52 or 56 bytes), test info 19.
# Check step codes for the complete section, including any unselected rows.
# This is a projection, not an importer for other metadata or auxiliary channels.
meta:
  id: neware
  endian: le
seq:
  - contents: [0x4e, 0x45, 0x57, 0x41, 0x52, 0x45]
  - size: 8  # release date
  - id: file_version
    type: u2
    valid: 130
  - id: layout_version
    type: u2
    valid: 19
  - id: metadata_start
    type: u8
  - id: metadata_length
    type: u8
  - id: test_start
    type: u8
    valid:
      expr: _ == metadata_start + metadata_length and _ <= _io.size
  - id: test_size
    type: u8
    valid:
      expr: _ >= 432 and _ <= _io.size - test_start
  - size: 32  # directory a
  - id: samples_start
    type: u8
    valid: 1024
  - id: samples_size
    type: u8
    valid:
      expr: _ >= 52 and (_ % 52 == 0 or _ % 56 == 0) and _ == metadata_start - samples_start and metadata_start <= _io.size
  - size: 261  # directory b
  - id: footer_position
    type: u8
    valid:
      min: test_start + test_size
      max: _io.size
  - id: footer_size
    type: u8
    valid:
      expr: _ > 0 and _ == _io.size - footer_position
  - size: 649  # rest of header
  # Read the first tag ahead of the repeated body. The next tag is
  # consumed only when another point follows, and must be identical.
  - id: point_tag
    type: u2
    valid:
      expr: '(_ == 0x0055 and samples_size % 52 == 0) or (_ == 0x0655 and samples_size % 56 == 0)'
  - id: samples
    type: point
    repeat: expr
    repeat-expr: samples_size / stride
instances:
  stride:
    value: 'point_tag == 0x0055 ? 52 : 56'
types:
  point:
    seq:
      - id: step_id
        type: u1
      - id: step_kind
        type: u1
        valid:
          min: 1
          max: 4
      - size: 4  # other tags
      - id: record_index
        type: u4
        valid:
          expr: _ == (_io.pos - 1036) / _root.stride + 1
      - id: elapsed_s
        type: u4
      - id: fractional_ns
        type: u4
        valid:
          max: 999999999
      - id: current_ma
        type: f4
      - id: voltage_volt
        type: f4
      - size: 8  # capacity and energy
      - id: cycle_index_zero_based
        type: u4
      - size: _root.stride - 40  # clock and extra channels
      - id: next_point_tag
        type: u2
        valid:
          expr: _ == _root.point_tag
        if: record_index < _root.samples_size / _root.stride
      # The test-info trailer follows the final point. Its count at byte
      # 428 must agree with both the section length and the point indices.
      - size: _root.metadata_length  # metadata
        if: record_index == _root.samples_size / _root.stride
      - id: test_version
        type: u2
        valid: 19
        if: record_index == _root.samples_size / _root.stride
      - size: 426  # test fields
        if: record_index == _root.samples_size / _root.stride
      - id: declared_records
        type: u4
        valid:
          expr: _ == _root.samples_size / _root.stride
        if: record_index == _root.samples_size / _root.stride
      - size-eos: true  # trailing sections
        if: record_index == _root.samples_size / _root.stride
