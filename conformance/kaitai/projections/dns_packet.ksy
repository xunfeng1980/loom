meta: {id: dns_header, endian: be}
seq:
  - {id: transaction_id, type: u2}
  - {id: flags, type: u2}
  - {id: qdcount, type: u2}
  - {id: ancount, type: u2}
  - {id: nscount, type: u2}
  - {id: arcount, type: u2}
