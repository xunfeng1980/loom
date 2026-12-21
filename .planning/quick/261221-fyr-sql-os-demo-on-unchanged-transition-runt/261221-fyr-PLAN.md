# Quick 261221-fyr • SQL OS

Build a user-space toy kernel as one transition plan. Freeze the existing release
compiler and runtime at 957b362. No changes to Rust, LLVM, or runtime dispatch.

State os_mode,running_pid,p1,p2,p3,owner1,word1,owner2,word2 starts at nine zeros. Event op,pid,slot_id,arg. Output nine state words then action and one result. Modes 0 cold, 1 active, 2 halted. PID states 0 absent, 1 runnable (includes current), 2 blocked. IDs 1..3. Actions equal op on success, 0 DENY leaves state unchanged. Result only for successful READ, otherwise 0. 1 BOOT cold only, 11 HALT active with all absent, 12 TICK requires current, all three use pid 0. All except BOOT require active. 2 CREATE absent or 5 WAKE blocked target, run target when idle, no preemption. 3 YIELD, 4 BLOCK, 6 ALLOC, 7 FREE, 8 WRITE, 9 READ, 10 EXIT require current nonzero PID. Only ops 6..9 use slot 1 or 2, elsewhere slot 0. Only WRITE uses arg (any signed i64), elsewhere arg 0. Fixed single-word slots ALLOC free only, FREE/WRITE/READ owner only. Zero on free, exit and allocation. EXIT releases all owned slots. TICK/YIELD/BLOCK/EXIT choose next runnable cyclic after current, wrap incl self, idle 0 if none. All invalid inputs DENY incl after HALT.

1. Compile scripts/sql-os/kernel.sql with loom compile --transition, store os.substrait.
2. Add reproducible events and a framing/logging adapter with no kernel decisions.
3. Compare runtime traces with an independent test oracle. Check malformed frames,
   revoked actions, budgets, deterministic rebuild and unchanged binary hashes.
4. Document standalone replay, trust boundary and simulation scope.
