---
status: complete
---

# Sensor reporting through a trusted host

Added a narrow plan verifier and executor, [example inputs](../../../assets/sensor-report/README.md)
and a [recording receiver](../../../scripts/sensor-report.py) to the verifier suite. The plan and IR
come from the agent. Only the trusted host selects the policy and releases a status.

The ten original cases produced two accepted POSTs, seven denials before sensor access
and one rejection after reading eight bytes. Swapping Min for Max passed IR verification
but failed the reference check. Neither raw readings nor trailing private bytes reached the receiver.

All 25 cases matched their expected outcomes, including HTTP 307 and 503 responses with
one attempt each. CLI tests, the verifier script with Lean parity, the K cursor trace,
Clippy, Ruff and core invariants passed locally. These checks cover this workflow and
do not provide operating-system isolation or a general information-flow proof.
