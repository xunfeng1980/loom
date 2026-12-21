# Standalone demos

Build the developer CLI and the smaller runtime from the repository root
with LLVM available. Both support the same `run` commands below.

```sh
cargo build --release --locked -p loom-cli -p loom-runner --features jit
loom=target/release/loom
```

The plans and the short TCP recording are in [assets/demos](../assets/demos).
The runners recognize these two profiles by exact plan contents. The filename
can change. Use an explicit plan with `run`; automatic adjacent-file discovery
is disabled for these profiles. Neither demo launches Python, DuckDB or a
network service.

A third example, [SQL OS](../scripts/sql-os/README.md), runs a user-space
kernel simulation through the generic `loom-runtime transition` command.
It accepts an ordinary SQL projection plan without a dedicated `run` profile.

## Replay TCP segments

```sh
"$loom" run assets/demos/tcp.substrait --input assets/demos/packets.bin
target/release/loom-runtime run assets/demos/tcp.substrait --input - < assets/demos/packets.bin
```

Expect `delivered` equal to `Hello Loom` and state `[4,112,512]`. The five
client segments open a connection, send ten bytes and close it. The trace
reports reply flags and sequence numbers. `delivered_hex` preserves binary
data even when `delivered` is null for invalid UTF-8.

Each record starts with a two-byte big-endian length excluding the length
itself. Next come a fixed 20-byte TCP header and up to 1024 payload bytes.
The demo accepts at most 64 segments from one simulated client on port 50000
to port 8080. It uses the [existing transition](transitions.md) with initial
state `[0,0,500]`. No IP envelope, PCAP, options, checksums or live sockets
are involved. The whole recording is buffered. To deny echo, append
`--allow-actions '[0,1,2,3,4,5,7,8]'`. This rejects the batch without stdout.
All nine local action IDs are enabled by default for offline replay.

## Generate text with Qwen3.5-0.8B

Use the two original files from [the DuckDB demo](../scripts/qwen35/README.md).
If they are already in `target/qwen35`, skip this download. Otherwise the
following fetches about 1.76 GB from the pinned model revision.

```sh
base=https://huggingface.co/Qwen/Qwen3.5-0.8B/resolve/2fc06364715b967f1860aea9cf38778875588b17
mkdir -p target/qwen35
curl -fL "$base/model.safetensors-00001-of-00001.safetensors" -o target/qwen35/model.safetensors
curl -fL "$base/tokenizer.json" -o target/qwen35/tokenizer.json
```

```sh
"$loom" run assets/demos/qwen.substrait --input '你好'
"$loom" run assets/demos/qwen.substrait --input 'The capital of France is' --raw --max-new-tokens 2
target/release/loom-runtime run assets/demos/qwen.substrait --input '中国的首都是哪里？' --max-new-tokens 6
```

The JSON result contains the completion, prompt IDs, generated IDs, winning
logits and a flag for invalid or truncated UTF-8. The English continuation
is ` Paris.` with tokens 11751 and 13. Chat mode wraps a single user turn
without thinking. `--raw` requests plain continuation. Text input supports
1–256 UTF-8 bytes without consecutive whitespace. Generation defaults to
16 new tokens and stops early on an end token. The limit is 64 tokens
including the chat wrapper, prompt and generation budget.

Use `--model-dir DIR` to select a directory containing `model.safetensors`
and `tokenizer.json`. The host pins both lengths and SHA-256 digests and
reads the entire checkpoint into memory. `inspect` reports the expected
digests. `verify` checks graph and grants without opening those files.
There is no automatic download or Parquet preparation.

### Execution boundary

The specialized `extension:loom:functions_qwen35_08b_v1` graph contains the
embedding, 18 delta attention and six full attention blocks, 24 feed-forward
blocks and the tied greedy head. The runtime accepts only this canonical
graph. Its fixed lowering composes Loom FP64 tensor kernels and a checked
scalar residual. Rust manages tile conversion, history, top-1 selection,
tokenization and the bounded generation loop. The frame is per invocation
and holds token position, hidden vector, convolution, recurrent and KV
histories. The text-only path has no vision input, arbitrary graphs or
cross-request state.

Each tensor and residual invocation consumes a shared numeric work budget.
Input bytes include both pinned files, the prompt and repeated numeric operands.
The model profile defaults to 256 Gi work units, 512 GiB logical input,
64 Mi cells, 512 MiB numeric output and 12 GiB cumulative kernel scratch.
These counters measure cumulative work. Resident memory is tracked separately by the OS. Host-side
tokenization, caches and JSON formatting are outside kernel scratch accounting.
The usual CLI limit flags override the defaults.

## Reproduce the plans and checks

```sh
work=$(mktemp -d)
"$loom" compile --qwen35 -o "$work/qwen.substrait"
"$loom" compile scripts/tcp/transition.sql --functions scripts/tcp/rules.sql \
    --transition phase,cn,sn,src,dst,hdr,flags,seq_no,ack_no,n -o "$work/tcp.substrait"
cmp "$work/qwen.substrait" assets/demos/qwen.substrait
cmp "$work/tcp.substrait" assets/demos/tcp.substrait
cargo test --release --locked -p loom-cli --features jit --test demos
# Include the full model comparison once the two pinned files are available.
cargo test --release --locked -p loom-cli --features jit --test demos -- --include-ignored
```
