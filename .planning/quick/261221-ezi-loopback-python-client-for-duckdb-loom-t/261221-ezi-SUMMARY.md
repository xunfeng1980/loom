# External Python client

Commit 98726a3 adds a standard-library client and one-shot loopback server.
DuckDB runs a bound SQL transition per UDP datagram. Loom JIT fields and
sequence arithmetic are shared with the offline replay.

The documented two-terminal commands exchanged Hello Loom on port 18080 and
closed with 112/512. All three loopback tests and the offline replay passed.
Coverage includes UTF-8, maximum size, duplicate SYN and data, gap, bad ACKs,
malformed packets and sequence wrap. No raw sockets or kernel TCP compatibility.
