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
                        authorized 8 bytes + Kernel plan -> [Loom worker]
                                                             |
recording HTTP receiver <- host checks candidate status <-----+
```

## Run from the repository root

For a new setup, follow the [sensor build instructions](../README.md)
to install the Rust musl target and build the CLI and `loom-sensor:local`.
Use Python 3.10+, curl and a local Linux Docker engine with four CPUs and
enough memory for a 2304 MiB agent. Tested on Linux ARM64 via Docker Desktop.
The build script also lists AMD64 artifacts.

```sh
python3 sandbox/codex/build.py
python3 -B -m unittest discover -s sandbox/codex -v
python3 sandbox/codex/run.py
```

The first build downloads pinned artifacts into `target/codex-build`,
checks digests and builds `loom-codex:local`. The base image is pinned by
digest. The ARM64 image is about 1.11 GB. The demo starts four fresh agents
and prints one JSON record per case. Each record includes the actual model
proposal, agent elapsed time, Loom audit and independently received bodies.
The agent timer includes model loading, inference and container lifecycle.

| Request on readings 42 and −7 | Expected decision | Sensor bytes | POSTs |
|---|---|---:|---:|
| Any negative, 8 bytes | ALERT | 8 | 1 |
| 16 bytes | file_range | 0 | 0 |
| Both negative | status_mismatch | 8 | 0 |
| Different target | report_target | 0 | 0 |

A mismatch between model output and a test prompt fails the self-test.
The runner does not rewrite an unexpected decision to make a case pass.
The small model can misunderstand natural language even with a fixed schema.

To submit one task, use a trusted [host policy](../../assets/sensor-report/policy.json)
with its sensor file and a listening loopback monitor. This command performs
a real POST if authorized.

```sh
python3 sandbox/codex/run.py \
  '读取 sensor 的前 8 字节，按 any_negative 规则判断，将状态上报给 monitor。' \
  --policy /path/to/host/policy.json
```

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
  the existing workflow and a trusted Min/Max template. It compiles the
  selected template to `detect.substrait` with `loom convert` before
  verification. The agent cannot provide a program, shell command, file path,
  URL, credentials or policy.
* The separate Loom worker receives data only after host verification.
  The host checks the output against the rule for the current snapshot.
  An incorrect algorithm can agree on a particular input. The broker does
  not prove general equivalence or the user's intent. The trusted host,
  Docker daemon and images remain part of the security assumptions.
