#!/bin/sh
# Optional fixture for duckdb-qwen35.sql. Download only three BF16 slices.
set -eu
cd "$(dirname "$0")/.."
url='https://huggingface.co/Qwen/Qwen3.5-0.8B/resolve/2fc06364715b967f1860aea9cf38778875588b17/model.safetensors-00001-of-00001.safetensors'
mkdir -p target/qwen35
fetch() {
    path="target/qwen35/$1.bf16"
    size="$2"
    start="$3"
    end=$((start + size - 1))
    status=$(curl -fsSL --retry 3 --retry-all-errors --max-time 45 --max-filesize "$size" \
        --range "$start-$end" -w '%{http_code}' "$url" -o "$path.tmp")
    test "$status" = 206 && test "$(wc -c < "$path.tmp")" -eq "$size" || exit 1
    mv "$path.tmp" "$path"
}
# Offsets in the pinned SafeTensors file start after 8 + 59840 header bytes.
# model.language_model.embed_tokens.weight[0], layers.0.input_layernorm.weight
# and layers.0.linear_attn.in_proj_a.weight.
fetch embedding0 2048 $((59848 + 10368))
fetch norm 2048 $((59848 + 508569728))
fetch in_proj_a 32768 $((59848 + 508620960))
