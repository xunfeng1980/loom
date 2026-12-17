meta: {id: raw_pcap, endian: le}
seq:
  - {contents: [0xd4, 0xc3, 0xb2, 0xa1]}
  - {id: version_major, type: u2, valid: 2}
  - {id: version_minor, type: u2, valid: 4}
  - {id: thiszone, type: s4}
  - {id: sigfigs, type: u4}
  - {id: snaplen, type: u4}
  - {id: network, type: u4, valid: 101}
  - {id: packets, type: packet, repeat: eos}
types:
  packet:
    seq:
      - {id: ts_sec, type: u4}
      - {id: ts_usec, type: u4}
      - {id: incl_len, type: u4}
      - {id: orig_len, type: u4}
      - {id: body, size: incl_len}
