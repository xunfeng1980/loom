meta:
  id: sensor
  endian: le
seq:
  - id: temperature
    type: s4
    repeat: eos
    valid:
      min: -100
      max: 150
