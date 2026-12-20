#!/usr/bin/env bash
set -euo pipefail

SPARK_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SPARK_DIR}/../.." && pwd)"
BUILD_DIR="${LOOM_SPARK_BUILD_DIR:-${SPARK_DIR}/build/native}"

for tool in cargo cmake nm; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "required tool not found: ${tool}" >&2
        exit 1
    fi
done

java17_home=""
if [[ -n "${JAVA_HOME:-}" && -x "${JAVA_HOME}/bin/javac" ]]; then
    javac_version="$(${JAVA_HOME}/bin/javac -version 2>&1)"
    if [[ "${javac_version}" == javac\ 17.* ]]; then
        java17_home="${JAVA_HOME}"
    fi
fi
if [[ -z "${java17_home}" && -x /usr/libexec/java_home ]]; then
    java17_home="$(/usr/libexec/java_home -v 17 2>/dev/null || true)"
fi
if [[ -z "${java17_home}" && -d /usr/lib/jvm ]]; then
    for candidate in /usr/lib/jvm/*17*; do
        if [[ -x "${candidate}/bin/javac" ]]; then
            javac_version="$(${candidate}/bin/javac -version 2>&1)"
            if [[ "${javac_version}" == javac\ 17.* ]]; then
                java17_home="${candidate}"
                break
            fi
        fi
    done
fi
if [[ -z "${java17_home}" || ! -f "${java17_home}/include/jni.h" ]]; then
    echo "Java 17 with JNI headers is required; set JAVA_HOME to a Java 17 JDK" >&2
    exit 1
fi

cargo_build_args=(build --locked --release -p loom-ffi --no-default-features)
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
    cargo_build_args+=(--target-dir "${CARGO_TARGET_DIR}")
fi
(
    cd "${REPO_ROOT}"
    cargo "${cargo_build_args[@]}"
)

if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
    if [[ "${CARGO_TARGET_DIR}" = /* ]]; then
        cargo_target_dir="${CARGO_TARGET_DIR}"
    else
        cargo_target_dir="${REPO_ROOT}/${CARGO_TARGET_DIR}"
    fi
else
    cargo_target_dir="${REPO_ROOT}/target"
fi

case "$(uname -s)" in
    Darwin)
        library_suffix=dylib
        nm_args=(-gU)
        ;;
    Linux)
        library_suffix=so
        nm_args=(-D --defined-only)
        ;;
    *)
        echo "unsupported host: $(uname -s)" >&2
        exit 1
        ;;
esac

loom_ffi_library="${cargo_target_dir}/release/libloom_ffi.${library_suffix}"
if [[ ! -f "${loom_ffi_library}" ]]; then
    echo "Cargo did not produce the required dynamic library: ${loom_ffi_library}" >&2
    exit 1
fi

required_symbols=(
    loom_l2s1_abi_version
    loom_l2s1_load
    loom_l2s1_run
    loom_l2s1_run_backend
    loom_l2s1_preflight
    loom_l2s1_support
    loom_l2s1_run_carray
    loom_l2s1_run_carray_backend
    loom_l2s1_free_carray
    loom_l2s1_stream_open
    loom_l2s1_stream_push
    loom_l2s1_stream_push_progress
    loom_l2s1_stream_finish
    loom_l2s1_stream_finish_progress
    loom_l2s1_stream_close
    loom_l2s1_close
    loom_l2s1_last_error
    loom_l2s1_free_bytes
)
exported_symbols="$(nm "${nm_args[@]}" "${loom_ffi_library}")"
missing_symbols=()
for symbol in "${required_symbols[@]}"; do
    if [[ ! "${exported_symbols}" =~ (^|[[:space:]])_?${symbol}($|[[:space:]]) ]]; then
        missing_symbols+=("${symbol}")
    fi
done
if (( ${#missing_symbols[@]} != 0 )); then
    echo "libloom_ffi is missing required L2S1 exports: ${missing_symbols[*]}" >&2
    exit 1
fi

cmake \
    -S "${SPARK_DIR}/native" \
    -B "${BUILD_DIR}" \
    -DCMAKE_BUILD_TYPE=Release \
    -DJAVA_HOME:PATH="${java17_home}" \
    -DLOOM_FFI_LIBRARY:FILEPATH="${loom_ffi_library}"
cmake --build "${BUILD_DIR}" --parallel

jni_library="${BUILD_DIR}/libloom_spark_jni.${library_suffix}"
if [[ ! -f "${jni_library}" ]]; then
    echo "JNI library was not produced: ${jni_library}" >&2
    exit 1
fi

echo "Java 17: ${java17_home}"
echo "Loom FFI: ${loom_ffi_library}"
echo "Spark JNI: ${jni_library}"
