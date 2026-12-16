#!/bin/sh
# Build static binaries locally. Send only one executable at a time to Docker.
set -eu
cd "$(dirname "$0")/.."
case "$(docker version --format '{{.Server.Os}}/{{.Server.Arch}}')" in
  linux/arm64) arch=aarch64 ;;
  linux/amd64) arch=x86_64 ;;
  *) echo 'Expected a Linux ARM64 or AMD64 Docker engine' >&2; exit 1 ;;
esac
target="$arch-unknown-linux-musl"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
# Avoid a cross C compiler for BLAKE3.
cargo build --locked --release --target "$target" -p loom-ir-core --features blake3/pure -p loom-sensor
context="$(mktemp -d)"
trap 'rm -rf "$context"' EXIT
cp sandbox/Dockerfile "$context/"
cp "${CARGO_TARGET_DIR:-target}/$target/release/loom-sensor" "$context/worker"
docker build --network=none -t loom-sensor:local "$context"
if [ "${1:-}" = --probe ]; then
  cargo build --locked --release --target "$target" -p loom-ir-core --features blake3/pure -p loom-sensor --example probe
  cp "${CARGO_TARGET_DIR:-target}/$target/release/examples/probe" "$context/worker"
  docker build --network=none -t loom-sensor-probe:local "$context"
fi
