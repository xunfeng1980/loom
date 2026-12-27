# Single contiguous Neware NDA 130 block with record and test layout 3.
# Preserve measurement IDs. Project only quantities with known semantics.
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
    valid: 3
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
      expr: _ >= 420 and _ <= _io.size - test_start
  - size: 32  # directory a
  - id: samples_start
    type: u8
    valid: 1024
  - id: samples_size
    type: u8
    valid:
      expr: _ >= 88 and _ % 88 == 0 and _ == metadata_start - samples_start and metadata_start <= _io.size
  - size: 16  # directory b
  # The section at byte 114 can be followed by another section at 146.
  - id: after_test_start
    type: u8
    valid:
      expr: _ >= test_start + test_size and _ <= _io.size
  - id: after_test_length
    type: u8
    valid:
      expr: _ > 0 and _ % 88 == 0 and _ <= _io.size - after_test_start
  - id: empty_section
    type: u8
    valid:
      expr: _ == after_test_start + after_test_length
  - contents: [0, 0, 0, 0, 0, 0, 0, 0]
  - id: final_start
    type: u8
    valid:
      expr: _ == empty_section and _ <= _io.size
  - id: final_size
    type: u8
    valid:
      expr: _ % 88 == 0 and _ == _io.size - final_start
  - size: 862  # rest of header
  - id: channel_tag
    type: u4
  - id: samples
    type: point
    repeat: expr
    repeat-expr: samples_size / 88
types:
  point:
    seq:
      - contents: [0x55]
      - size: 11  # point flags
      - id: record_index
        type: u4
        valid:
          expr: _ == (_io.pos - 1044) / 88 + 1
      - size: 16  # instrument and step time
      - id: voltage_volt
        type: f4
      - id: current_ma
        type: f4
      - size: 44  # channels clock and flags
      - id: next_tag
        type: u4
        valid:
          expr: _ == _root.channel_tag
        if: record_index < _root.samples_size / 88
      - size: _root.metadata_length  # metadata
        if: record_index == _root.samples_size / 88
      - contents: [0x03, 0x00]  # test info version
        if: record_index == _root.samples_size / 88
      - id: test_length
        type: u2
        valid:
          expr: _ == _root.test_size
        if: record_index == _root.samples_size / 88
      # This layout has text blocks 2,3,4 and a count in the test trailer.
      - id: test_mask
        type: u4
        valid:
          expr: (_ / 4) % 16 == 7 and (_ / 1073741824) % 2 == 1
        if: record_index == _root.samples_size / 88
      - size: 408  # test fields
        if: record_index == _root.samples_size / 88
      - id: declared_records
        type: u4
        valid:
          expr: _ == _root.samples_size / 88
        if: record_index == _root.samples_size / 88
      - size-eos: true  # trailing sections
        if: record_index == _root.samples_size / 88
