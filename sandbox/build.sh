#!/bin/sh
# Build the static worker locally and send only that executable to Docker.
set -eu
if [ "$#" -ne 0 ]; then
  echo "Usage: $0" >&2
  exit 2
fi
cd "$(dirname "$0")/.."
case "$(docker version --format '{{.Server.Os}}/{{.Server.Arch}}')" in
  linux/arm64) arch=aarch64 ;;
  linux/amd64) arch=x86_64 ;;
  *) echo 'Expected a Linux ARM64 or AMD64 Docker engine' >&2; exit 1 ;;
esac
target="$arch-unknown-linux-musl"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
cargo build --locked --release --no-default-features -p loom-sensor --example detect
# Avoid a cross C compiler for BLAKE3.
cargo build --locked --release --no-default-features --target "$target" -p loom-ir-core --features blake3/pure -p loom-sensor
context="$(mktemp -d)"
trap 'rm -rf "$context"' EXIT
cp sandbox/Dockerfile "$context/"
cp "${CARGO_TARGET_DIR:-target}/$target/release/loom-sensor" "$context/worker"
docker build --network=none -t loom-sensor:local "$context"
