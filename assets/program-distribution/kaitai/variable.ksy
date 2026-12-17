meta:
  id: sensor
seq:
  - id: samples
    type: sample
    repeat: eos
types:
  sample:
    seq:
      - id: temperature
        type: s2le
        valid:
          min: -100
          max: 150
      - id: len_payload
        type: u1
      - id: payload
        size: len_payload
      - id: humidity
        type: u2be
        valid:
          max: 100
