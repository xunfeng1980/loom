# Standalone demo runs

- aa8e998 implements the closed Qwen3.5-0.8B text profile using cumulatively metered tensor and scalar JIT kernels, bounded per-generation histories and greedy decoding.
- 412de22 binds the pinned SafeTensors and tokenizer in the Rust host, dispatches binary TCP replay through the existing transition session, and adds the plans, packet fixture and CLI tests.
- cfe2f00 documents usage, resource accounting and model preparation.

Both commands ran on macOS ARM64. The Qwen CLI reproduced the prior DuckDB English and Chinese token IDs and the English FP64 logits. With PATH unset for executable discovery, the greeting finished on token 248046. File and stdin replay returned Hello Loom and CLOSED. Full release tests for CLI, runner, runtime, SQL and JIT passed 213/213 including ignored tests. Clippy, formatting, no-default-feature checks and the production dependency check passed.

These are two exact plan profiles. The model weights are external and the TCP recording uses explicit framing. This work does not provide an arbitrary model executor, PCAP reader or network stack.
