"""Bounded L2S1 execution through the native Arrow C Data ABI."""

import json
import os
import stat
import sys
from dataclasses import dataclass, fields
from functools import cache
from pathlib import Path


class LoomError(RuntimeError):
    """The native runtime rejected a plan, binding, input or resource budget."""


@dataclass(frozen=True)
class Limits:
    """Per-invocation grants, in the field order of LoomRunLimits in loom.h."""

    max_steps: int = 8_388_608
    max_input_bytes: int = 64 << 20
    max_output_cells: int = 1 << 20
    max_output_bytes: int = 128 << 20
    max_scratch_bytes: int = 128 << 20

    def __post_init__(self):
        for field in fields(self):
            value = getattr(self, field.name)
            if type(value) is not int or not 0 <= value < 1 << 64:
                raise ValueError(f"{field.name} must be an unsigned 64-bit integer")


@dataclass(frozen=True)
class Policy:
    """Optional host allowlists. Omitted lists allow the portable profile."""

    capabilities: tuple[str, ...] | None = None
    functions: tuple[str, ...] | None = None
    columns: tuple[str, ...] | None = None

    def encode(self):
        return json.dumps(
            {k: v for k, v in vars(self).items() if v is not None}
        ).encode()


@dataclass(frozen=True)
class Stream:
    """Global record aggregates only. No early output windows."""

    chunk_bytes: int = 65536
    max_record_bytes: int = 1 << 20

    def __post_init__(self):
        for key, cap in (("chunk_bytes", 16 << 20), ("max_record_bytes", 64 << 20)):
            value = getattr(self, key)
            if type(value) is not int or not 1 <= value <= cap:
                raise ValueError(f"{key} must be between 1 and {cap}")


_JIT = 1
_PLAN_CAP = 64 << 10


def _library_path():
    configured = os.environ.get("LOOM_FFI_LIBRARY")
    if configured:
        path = Path(configured)
        if not path.is_absolute():
            raise ValueError("LOOM_FFI_LIBRARY must be an absolute path")
        return path
    # Only use a source checkout relative to this module, never the caller's cwd.
    here = Path(__file__).resolve()
    if here.parent.parent.parent.name == "pandas-ext":
        name = "libloom_ffi.dylib" if sys.platform == "darwin" else "libloom_ffi.so"
        return here.parents[4] / "target" / "release" / name
    raise LoomError(
        "Set LOOM_FFI_LIBRARY to the absolute path of the JIT-enabled library"
    )


@cache
def _native(path):
    # Cache the library, never a grant or data buffer. Keep release callbacks
    # alive after the plan handle closes and the caller takes the Arrow batch.
    from cffi import FFI
    from pyarrow.cffi import ffi as arrow

    ffi = FFI()
    ffi.include(arrow)
    ffi.cdef("""
        typedef struct LoomL2S1Handle LoomL2S1Handle;
        typedef struct {
            uint64_t max_steps, max_input_bytes, max_output_cells,
                     max_output_bytes, max_scratch_bytes;
        } LoomRunLimits;
        uint32_t loom_l2s1_abi_version(void);
        const char *loom_l2s1_last_error(void);
        LoomL2S1Handle *loom_l2s1_load(const uint8_t *, uintptr_t);
        LoomL2S1Handle *loom_l2s1_load_with_policy(const uint8_t *, uintptr_t, const uint8_t *, uintptr_t);
        typedef struct LoomL2S1StreamHandle LoomL2S1StreamHandle;
        typedef struct LoomStreamEvent LoomStreamEvent;
        typedef struct { uint64_t chunk_bytes, max_record_bytes, max_input_bytes, window_rows; } LoomStreamOptions;
        typedef intptr_t (*LoomDatasetRead)(void *, uint8_t *, uintptr_t);
        typedef struct {
            LoomDatasetRead read;
            void *context;
            LoomRunLimits limits;
            const LoomStreamOptions *stream;
            const uint8_t *policy_bytes;
            uintptr_t policy_len;
        } LoomDatasetSource;
        typedef struct LoomDatasetBinding LoomDatasetBinding;
        int32_t loom_l2s1_dataset_run_carray(
            const LoomDatasetSource *, const LoomDatasetBinding *, struct ArrowArray *, struct ArrowSchema *);
        typedef int32_t (*LoomStreamEmit)(void *, const LoomStreamEvent *);
        int32_t loom_l2s1_stream_open(const LoomL2S1Handle *,const char *, const LoomRunLimits *, const LoomStreamOptions *, int, LoomL2S1StreamHandle **);
        int32_t loom_l2s1_stream_push(const LoomL2S1StreamHandle *, const uint8_t *, uintptr_t, LoomStreamEmit, void *);
        int32_t loom_l2s1_stream_finish_carray(LoomL2S1StreamHandle *, struct ArrowArray *, struct ArrowSchema *);
        void loom_l2s1_stream_close(LoomL2S1StreamHandle *);
        void loom_l2s1_close(LoomL2S1Handle *);
        int32_t loom_l2s1_preflight_buffer(const LoomL2S1Handle *, uint64_t *);
        int32_t loom_l2s1_preflight(const LoomL2S1Handle *, const char *, int, int *);
        int32_t loom_l2s1_run_carray_backend(
            const LoomL2S1Handle *, const char *, const uint8_t *, uintptr_t,
            int, const LoomRunLimits *, struct ArrowArray *, struct ArrowSchema *, int *);
        int32_t loom_l2s1_free_carray(struct ArrowArray *, struct ArrowSchema *);
    """)
    try:
        lib = ffi.dlopen(str(path))
        if lib.loom_l2s1_abi_version() != 1 or not hasattr(
            lib, "loom_l2s1_load_with_policy"
        ):
            raise LoomError(
                "Incompatible Loom ABI. Rebuild loom-ffi with --features jit"
            )
    except (OSError, AttributeError) as exc:
        raise LoomError(f"Cannot load Loom runtime at {path}: {exc}") from exc
    return ffi, lib


def _read(source, cap, label):
    if isinstance(source, bytes):
        data = source
    else:
        # Reject pipes and devices without blocking on a writer. Check the
        # opened descriptor and bound the read even if a regular file grows.
        flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0)
        with os.fdopen(os.open(Path(source), flags), "rb") as f:
            info = os.fstat(f.fileno())
            if not stat.S_ISREG(info.st_mode):
                raise LoomError(f"{label} requires a regular file")
            if info.st_size > cap:
                raise LoomError(f"{label} exceeds {cap} bytes")
            data = f.read(info.st_size + 1)
            if len(data) != info.st_size:
                raise LoomError(f"{label} size changed while reading")
    if len(data) > cap:
        raise LoomError(f"{label} exceeds {cap} bytes")
    return data


def _chunks(source, size, cap):
    if isinstance(source, bytes):
        if len(source) > cap:
            raise LoomError("input_budget exceeded")
        for start in range(0, len(source), size):
            yield source[start : start + size]
        return
    flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0)
    with os.fdopen(os.open(Path(source), flags), "rb") as f:
        info = os.fstat(f.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise LoomError("stream input requires a regular file")
        if info.st_size > cap:
            raise LoomError("input_budget exceeded")
        remaining = info.st_size
        while remaining:
            data = f.read(min(size, remaining))
            if not data:
                raise LoomError("input size changed while reading")
            remaining -= len(data)
            yield data
        if f.read(1):
            raise LoomError("input size changed while reading")


def _dataset(ffi, lib, path, stream, grants, policy, array, schema, error):
    if not hasattr(lib, "loom_l2s1_dataset_run_carray"):
        raise LoomError("Dataset support requires rebuilding loom-ffi")
    options = ffi.NULL
    if stream is not None:
        if not isinstance(stream, Stream):
            raise ValueError("expected a loom.Stream")
        options = ffi.new(
            "LoomStreamOptions *",
            [stream.chunk_bytes, stream.max_record_bytes, grants.max_input_bytes, 0],
        )

    # Only the native reader knows the framing. Do not prefetch any payload
    # while it is still validating the decoder, grants or declared length.
    flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0)
    with os.fdopen(os.open(path, flags), "rb", buffering=0) as f:
        info = os.fstat(f.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise LoomError("dataset requires a regular file")
        failure = None

        @ffi.callback("LoomDatasetRead", error=-1)
        def read(_ctx, dest, size):
            nonlocal failure
            try:
                return f.readinto(ffi.buffer(dest, size))
            except BaseException as exc:
                # Propagate only after Rust has unwound the read request.
                failure = exc
                return -1

        restriction = ffi.from_buffer("const uint8_t[]", policy) if policy else ffi.NULL
        source = ffi.new(
            "LoomDatasetSource *",
            [read, ffi.NULL, grants[0], options, restriction, len(policy)],
        )
        rc = lib.loom_l2s1_dataset_run_carray(source, ffi.NULL, array, schema)
        if failure is not None:
            raise failure
        if rc:
            raise error()
        if os.fstat(f.fileno()).st_size != info.st_size:
            raise LoomError("dataset size changed while reading")


def _import_batch(ffi, array, schema):
    import pyarrow as pa

    batch = pa.RecordBatch._import_from_c(
        int(ffi.cast("uintptr_t", array)), int(ffi.cast("uintptr_t", schema))
    )
    return pa.Table.from_batches([batch])


def _execute(
    plan, source, limits, *, table=None, policy=None, stream=None, verify=False
):
    if not isinstance(limits, Limits):
        raise TypeError("limits must be a loom.Limits instance")
    dataset = not isinstance(plan, bytes) and str(Path(plan)).endswith(".loom.tar")
    ffi, lib = _native(_library_path())

    def error():
        ptr = lib.loom_l2s1_last_error()
        return LoomError(
            ffi.string(ptr).decode("utf-8", "replace") if ptr else "Loom failed"
        )

    name = ffi.NULL if table is None else table.encode("utf-8")
    grants = ffi.new("LoomRunLimits *", vars(limits))
    actual = ffi.new("int *")
    array, schema = ffi.new("struct ArrowArray *"), ffi.new("struct ArrowSchema *")
    if policy is not None and not isinstance(policy, Policy):
        raise TypeError("policy must be a loom.Policy")
    restriction = b"" if policy is None else policy.encode()
    if dataset:
        if source is not None or table is not None or verify:
            raise ValueError("a dataset supplies its own input")
        try:
            _dataset(ffi, lib, plan, stream, grants, restriction, array, schema, error)
            return _import_batch(ffi, array, schema)
        finally:
            lib.loom_l2s1_free_carray(array, schema)

    payload = _read(plan, _PLAN_CAP, "plan")
    handle = lib.loom_l2s1_load_with_policy(
        payload, len(payload), restriction or ffi.NULL, len(restriction)
    )
    if handle == ffi.NULL:
        raise error()
    try:
        cap = min(limits.max_input_bytes, 64 << 20)
        if source is not None and table is None:
            ceiling = ffi.new("uint64_t *")
            if lib.loom_l2s1_preflight_buffer(handle, ceiling):
                raise error()
            cap = min(cap, ceiling[0])
        elif lib.loom_l2s1_preflight(handle, name, _JIT, actual):
            raise error()
        if verify:
            return "Verified L2S1 JIT plan and current input binding"
        if stream is not None:
            if not isinstance(stream, Stream) or table is not None or source is None:
                raise ValueError("expected a loom.Stream and an anonymous input")
            session = ffi.new("LoomL2S1StreamHandle **")
            options = ffi.new(
                "LoomStreamOptions *",
                [
                    stream.chunk_bytes,
                    stream.max_record_bytes,
                    limits.max_input_bytes,
                    0,
                ],
            )
            # Any unexpected early publication poisons the request.
            reject = ffi.callback("LoomStreamEmit", lambda _ctx, _event: 1, error=1)
            if lib.loom_l2s1_stream_open(handle, name, grants, options, _JIT, session):
                raise error()
            try:
                for chunk in _chunks(
                    source, stream.chunk_bytes, limits.max_input_bytes
                ):
                    if lib.loom_l2s1_stream_push(
                        session[0], chunk, len(chunk), reject, ffi.NULL
                    ):
                        raise error()
            except BaseException:
                lib.loom_l2s1_stream_close(session[0])
                raise
            if lib.loom_l2s1_stream_finish_carray(session[0], array, schema):
                raise error()
        else:
            if table is None:
                data = None if source is None else _read(source, cap, "input_budget")
            else:
                # Only the internal NamedTable adapter supplies this packer.
                data = source(cap)
            # A present empty buffer is distinct from an absent binding.
            buf = ffi.NULL if data is None else ffi.from_buffer("const uint8_t[]", data)
            if lib.loom_l2s1_run_carray_backend(
                handle,
                name,
                buf,
                len(buf) if data is not None else 0,
                _JIT,
                grants,
                array,
                schema,
                actual,
            ):
                raise error()
        try:
            if stream is None and actual[0] != _JIT:
                raise LoomError("Unexpected execution backend")
            return _import_batch(ffi, array, schema)
        finally:
            # A successful import clears both release pointers. The ABI
            # releases only unmoved roots if an import fails partway.
            lib.loom_l2s1_free_carray(array, schema)
    finally:
        lib.loom_l2s1_close(handle)


def run_arrow(plan, input=None, *, limits=Limits(), policy=None, stream=None):
    """Read one .loom.tar path or a plan and optional input (paths or bytes)."""
    return _execute(plan, input, limits, policy=policy, stream=stream)


def _pandas(result):
    import pandas as pd

    return result.to_pandas(types_mapper=pd.ArrowDtype)


def run(plan, input=None, *, limits=Limits(), policy=None, stream=None):
    """Run L2S1 on the native JIT and return an Arrow-backed pandas DataFrame."""
    return _pandas(run_arrow(plan, input, limits=limits, policy=policy, stream=stream))
