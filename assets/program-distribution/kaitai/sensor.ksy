meta:
  id: sensor
  endian: be
  bit-endian: be
seq:
  - contents: [0x4c, 0x4d]
  - id: num_samples
    type: u2
    valid:
      max: 1000
  - id: samples
    type: sample
    repeat: expr
    repeat-expr: num_samples
types:
  sample:
    seq:
      - id: has_quality
        type: b1
      - id: station
        type: b7
      - id: temperature
        type: s2le
        valid:
          min: -100
          max: 150
      - id: quality
        type: u1
        if: has_quality
      - id: len_name
        type: u1
      - id: name
        type: str
        size: len_name
        encoding: UTF-8
    instances:
      tenths:
        value: temperature * 10
