meta:
  id: sensor
seq:
  - id: samples
    type: sample
    repeat: eos
types:
  sample:
    seq:
      - id: timestamp
        type: s8le
      - id: device_id
        type: u4be
      - id: temperature
        type: s2le
        valid:
          min: -100
          max: 150
      - id: humidity
        type: u2be
