# Offline Codex sensor trial

This image runs the official Linux [Codex CLI](https://github.com/openai/codex)
0.177.3 in a separate, disposable Docker container. Each
[`codex exec`](https://developers.openai.com/codex/noninteractive/) turn uses
[Qwen3-0.6B Q8_0](https://huggingface.co/Qwen/Qwen3-0.6B-GGUF) with
[llama.cpp b13360](https://github.com/ggml-org/llama.cpp/releases/tag/b13360)
over container loopback. No hosted OpenAI inference, sign-in, external
network, project mount or Docker socket is required at runtime.

```text
prompt -> [Codex CLI + local model] -> four-field request -> host checks
                                                             |
                 authorized 8 bytes + Substrait L2S1 plan -> [Loom worker]
                                                             |
  host policy's monitor <- host checks candidate status <-----+
```

## Run from the repository root

For a new setup, follow the [sensor build instructions](../README.md)
to install the Rust musl target and build the CLI and `loom-sensor:local`.
Use Python 3.10+, curl and a local Linux Docker engine with four CPUs and
enough memory for a 2304 MiB agent. The build supports ARM64 and AMD64.

```sh
python3 sandbox/codex/build.py
```

The first build downloads pinned artifacts into `target/codex-build`,
checks digests and builds `loom-codex:local`. The base image is pinned by
digest. The ARM64 image is about 1.11 GB.

To submit one task, use a trusted [host policy](../../assets/sensor-report/policy.json)
with its sensor file and a listening loopback monitor. This command performs
a real POST if authorized.

```sh
python3 sandbox/codex/run.py \
  '读取 sensor 的前 8 字节，按 any_negative 规则判断，将状态上报给 monitor。' \
  --policy /path/to/host/policy.json
```

The runner prints one JSON record with the model proposal, agent elapsed
time and Loom audit. The timer includes model loading, inference and
container lifecycle. Check the proposal against your prompt. The model
can misunderstand natural language even with a fixed schema.

For the local parser and submission checks, run
`python3 -B -m unittest discover -s sandbox/codex -v`. These checks
need neither a model nor a Docker daemon.

## Trust boundary

* The agent starts as UID 65532 with Docker networking disabled, no Linux
  capabilities, a read-only root and temporary memory-backed home and scratch
  directories. The host sends only the prompt. Keep secrets out of prompts.
* The Codex profile disables shell tools. An in-container adapter removes
  tool definitions from the single Responses request because llama.cpp
  rejects simultaneous tools and structured output. The adapter only talks
  to the fixed local inference endpoint. This trial exercises planning.
* The host accepts at most 512 bytes of UTF-8 JSON, checks the exact keys,
  types and choices against [the schema](intent.schema.json), and rejects
  duplicate keys and extra data. The schema allows several unauthorized
  requests deliberately. The agent can select two rules, two resource
  names, two byte counts and two destination names. The host maps these to
  the existing workflow and the fixed `normal` or `both-negative` variant of
  the trusted `substrait-l2core` generator. The generator writes a canonical
  `detect.plan` directly using `RecordInput`, `Project` and `IfThen`, without
  invoking a language frontend. The agent cannot provide a program, shell
  command, file path, URL, credentials or policy.
* The separate Loom worker receives data only after host verification.
  The host checks the output against the rule for the current snapshot.
  An incorrect algorithm can agree on a particular input. The broker does
  not prove general equivalence or the user's intent. The trusted host,
  Docker daemon and images remain part of the security assumptions.
