meta:
  id: sensor
seq:
  - id: samples
    type: sample
    repeat: eos
types:
  sample:
    seq:
      - id: private_id
        type: s4le
      - id: reading
        type: s4le
