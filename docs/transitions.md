# Bounded state transitions

A host can give Loom a state and an event, then receive a new state and a
proposed action. The compiler combines the functions into one canonical
L2S1 plan. The standalone runtime checks the entire plan before the first
event and executes each transition as one LLVM kernel. It has no SQL parser,
DuckDB dependency or socket API for the plan.

## Try a three-step loop

Run these commands at the repository root with LLVM installed.

```sh
cargo build --release --locked -p loom-cli -p loom-runner --features jit
work=$(mktemp -d)
target/release/loom compile scripts/tcp/counter.sql \
  --transition current_value,goal -o "$work/counter.substrait"

printf '[3]\n' | target/release/loom-runtime transition "$work/counter.substrait" \
  --state '[0]' --allow-actions '[0,1]' --max-events 3 --until-action 1
```

The [counter](../scripts/tcp/counter.sql) increments the state and emits
action 1 when the state reaches the input goal. The host grants both action
IDs. The loop emits these rows after it reaches the stop action.

```jsonl
{"action":0,"args":[],"state":[1]}
{"action":0,"args":[],"state":[2]}
{"action":1,"args":[],"state":[3]}
```

Change the goal to 4 and keep the three-event limit. The process exits with
`event_budget` and emits no rows for that input. Each input line starts a new
loop using the previous committed state and the **remaining** session budget.
Omit `--until-action` to execute one transition per line.

## Run the TCP example

Use [binary replay](standalone-demos.md#replay-tcp-segments) to run a recorded session without Python.

The [six stages](../scripts/tcp/transition.sql) reuse the [11 functions](../scripts/tcp/rules.sql)
from the [DuckDB loopback demo](duckdb-udf.md#live-loopback-with-a-python-client).
Compile once and run the server with the resulting file.

```sh
target/release/loom compile scripts/tcp/transition.sql \
  --functions scripts/tcp/rules.sql \
  --transition phase,cn,sn,src,dst,hdr,flags,seq_no,ack_no,n \
  -o "$work/tcp.substrait"
python3 -S scripts/tcp/server.py --plan "$work/tcp.substrait"
```

In a second terminal run `python3 -S scripts/tcp/client.py --probe 'Hello Loom'`.
The server handles one connection. The two Python processes use only the
standard library. The server runs `target/release/loom-runtime` as a child.
It sends the seven integer header and length fields over stdin and keeps the
payload locally. The plan returns three state words, an action and five
arguments. The host restricts reply flags and payload length by action and
sends replies only to the same loopback peer. Omitting `--plan` selects the
separate DuckDB path at startup. Both use simplified segments over local UDP.

Run `python3 -S scripts/tcp/test_transition.py -v` for the standalone path.
The tests also deny ECHO after a successful handshake and reject out-of-policy
reply arguments. The [DuckDB tests](../scripts/tcp/test_loopback.py) use the
same client and expected traces.

## Replay SQL OS

The [SQL OS demo](../scripts/sql-os/README.md) uses the same transition command
for three simulated processes and two memory slots. Follow a denied read
through the event log, then revoke WRITE at the host to see how a session
stops. The entire scheduling and memory policy lives in [SQL](../scripts/sql-os/kernel.sql).

## Host contract

- Inputs and outputs are required signed 64-bit integers. The initial state
  defines a nonempty prefix on both sides. The remaining inputs are the
  event. The first output after the prefix is the action ID and any remaining
  outputs are its arguments. Check column order, state width and action
  meanings when binding an artifact. A valid plan can still describe the
  wrong business rule.
- The [SQL subset](../contrib/sql-ext/README.md#compile-one-transition)
  produces an ordered chain of Project relations over a single zero VALUES
  placeholder. Only the transition entry point replaces that row with live
  state and event words. Ordinary relational execution treats it as data.
  Grants and iteration limits always come from the host.
- The runner accepts one JSON integer array per line, at most 4096 bytes
  including the newline. It requires `--state`, `--allow-actions` and
  `--max-events` (1 through 65536). Even action 0 needs a grant. The default
  function capabilities are arithmetic, compare and boolean. Narrow them
  with `--allow-capabilities` or `--allow-functions`.
- `--max-steps`, `--max-input-bytes`, `--max-cells`, `--max-bytes` and
  `--max-scratch-bytes` apply cumulatively. Accounting includes all projection
  expressions, even inactive branches, numeric input and output words
  including the state, and per-step work buffers. It excludes JSON framing,
  compilation, host I/O and wall time. Bound those in the embedding host.
- [TransitionSession](../crates/loom-runtime/src/transition.rs) exposes
  `step`, `fold`, `fold_checked` and `repeat_until`. Each iteration
  checks program permissions, budgets and the proposed action. Use a pure
  predicate with `fold_checked` for argument constraints. Only perform I/O
  after the call succeeds. A failed batch leaves state at its last commit
  and poisons the session. Earlier successful calls and their external
  effects remain committed. There is no durable transaction across host I/O.
