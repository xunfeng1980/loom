---
status: complete
---

# Codex CLI in the Loom sensor workflow

Built and ran the [offline agent](../../../sandbox/codex/README.md) from
357562b and 1adc54f. Docker Desktop Linux ARM64 ran the official Codex CLI
0.177.3 and a local Qwen3-0.6B Q8_0 model in a 1,114,987,811-byte image.
The active container had no host binds, no external routes, no Docker
socket, no host login, UID 65532, an empty effective capability mask and
a read-only root. No agent container was left running.

The four explicit prompts produced the intended proposals in 7.7–7.9 s
per fresh agent. On 42 and −7 the receiver got one ALERT. Wider reads
and a different target were blocked before data access. The both-negative
rule was rejected after eight bytes and zero POSTs. A separate Chinese
prompt on 42 and 7 produced one OK. An earlier natural-language prompt
asking for either negative was interpreted as both negative on one run.
The same per-input reference check stopped delivery. This is a reminder
that typed output does not guarantee intent or semantic correctness.

The model selects four typed fields and the host instantiates a fixed
workflow. This does not test cloud model access or general shell execution.
Three host boundary tests, Ruff, all 25 existing isolated sensor cases and
the Docker isolation probe passed. The build reproduced the same local
image ID with cached inputs.
