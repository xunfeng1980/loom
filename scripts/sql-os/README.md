# SQL OS

A small user-space simulation of a kernel. Three processes share a CPU and
two one-word memory slots. [Six SQL projections](kernel.sql) decide which
requests succeed, update process and slot state, and select the next PID.
The compiler turns them into [one L2S1 plan](os.substrait). The existing
[transition runtime](../../docs/transitions.md) validates the plan and
executes it with LLVM JIT. It needs no OS-specific operators.

## Replay

From the repository root, use a JIT-enabled `loom-runtime` and the two
checked-in files. Build instructions are in the [CLI guide](../../docs/standalone-demos.md).
This command needs no Python, SQL compiler, or DuckDB at execution time.

```sh
target/release/loom-runtime transition scripts/sql-os/os.substrait \
  --state '[0,0,0,0,0,0,0,0,0]' \
  --allow-actions '[0,1,2,3,4,5,6,7,8,9,10,11,12]' --max-events 100 \
  < scripts/sql-os/events.jsonl
```

For a readable trace of the same 25 events, the optional standard-library
adapter unpacks four little-endian signed 64-bit integers per binary record,
feeds the arrays to the same command, and formats the replies.

```sh
python3 -S scripts/sql-os/demo.py scripts/sql-os/events.bin
```

The trace includes a denied read followed by a successful owner read.

```text
06 WRITE pid=1 slot=1 value=42 | SCHED next_pid=1
07 TICK | SCHED next_pid=2
08 DENY READ pid=2 slot=1 | SCHED next_pid=2
09 BLOCK pid=2 | SCHED next_pid=3
10 YIELD pid=3 | SCHED next_pid=1
11 READ pid=1 slot=1 result=42 | SCHED next_pid=1
```

PID 1 then frees slot 1. PID 2 allocates it and reads zero. PID 2 writes
−7 to slot 2 and exits with both slots allocated. PID 3 reuses slot 2
and reads zero. The last event returns `[2,0,0,0,0,0,0,0,0]` as the state.

## Event and state contract

Each line of [events.jsonl](events.jsonl) holds `[op, pid, slot, value]`.
Use zero for unused fields. A successful action echoes the operation ID.
Only a successful READ returns the word in `args[0]`. All other results are zero.

| Operation | PID | Effect |
| --- | --- | --- |
| 1 BOOT | 0 | Start a cold session once |
| 2 CREATE, 5 WAKE | Target | Make an absent or blocked PID runnable, respectively. Dispatch if idle |
| 3 YIELD, 12 TICK | Current, 0 respectively | Rotate to the next runnable PID |
| 4 BLOCK, 10 EXIT | Current | Block or remove the PID and rotate. EXIT clears all its slots |
| 6 ALLOC, 7 FREE | Current | Claim an unowned slot or release an owned slot. Both zero the word |
| 8 WRITE, 9 READ | Current | Access an owned slot. Only WRITE takes a value |
| 11 HALT | 0 | Stop an active session with no remaining processes |

Slots are numbered 1 and 2. Round robin scans PIDs 1, 2, 3 cyclically
after the outgoing PID, skipping absent and blocked processes. It can return
to the same PID or select 0 when idle. Ticks are explicit input events.

The state is `[mode, current, p1, p2, p3, owner1, word1, owner2, word2]`.
Modes 0, 1, 2 mean cold, active, halted. Process states 0, 1, 2 mean
absent, runnable, blocked. Owner 0 means free.

## Two levels of enforcement

* The SQL rules return action 0 (DENY) for an invalid request, preserve
  the state and allow the next event. This includes events after HALT.
* The host grants action IDs and bounds the session. Remove 8 from
  `--allow-actions` to see `action_denied` at the first WRITE. The five
  preceding events remain committed. Malformed frames and exhausted
  budgets also stop execution.

The trusted host supplies the initial state and events and sees **all**
state words, including memory contents on denied requests. Keep raw JSON
inside the host. The PIDs are simulated labels. This example provides
neither caller authentication nor hardware memory isolation.

## Rebuild and test

```sh
work=$(mktemp -d)
target/release/loom compile scripts/sql-os/kernel.sql \
  --transition os_mode,running_pid,p1,p2,p3,owner1,word1,owner2,word2,op,pid,slot_id,arg \
  -o "$work/os.substrait"
cmp "$work/os.substrait" scripts/sql-os/os.substrait
python3 -S scripts/sql-os/test_os.py -v
```

The test suite compares every output with a separate Python model. It
explores all 1,067 reachable active states when stored values are restricted
to 0 and −1. Other cases exercise random inputs, signed 64-bit extremes,
host grants, budgets, and malformed frames.
