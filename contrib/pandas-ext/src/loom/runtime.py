"""Bounded, buffered L2S1 execution through the native Arrow C Data ABI."""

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
            lib, "loom_l2s1_preflight_buffer"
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


def _execute(plan, source, limits, *, table=None):
    import pyarrow as pa

    if not isinstance(limits, Limits):
        raise TypeError("limits must be a loom.Limits instance")
    payload = _read(plan, _PLAN_CAP, "plan")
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
    handle = lib.loom_l2s1_load(payload, len(payload))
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
            if actual[0] != _JIT:
                raise LoomError("Unexpected execution backend")
            batch = pa.RecordBatch._import_from_c(
                int(ffi.cast("uintptr_t", array)), int(ffi.cast("uintptr_t", schema))
            )
            return pa.Table.from_batches([batch])
        finally:
            # A successful import clears both release pointers. The ABI
            # releases only unmoved roots if an import fails partway.
            lib.loom_l2s1_free_carray(array, schema)
    finally:
        lib.loom_l2s1_close(handle)


def run_arrow(plan, input=None, *, limits=Limits()):
    """Return a PyArrow Table. Plan and optional input are paths or immutable bytes."""
    return _execute(plan, input, limits)


def _pandas(result):
    import pandas as pd

    return result.to_pandas(types_mapper=pd.ArrowDtype)


def run(plan, input=None, *, limits=Limits()):
    """Run L2S1 on the native JIT and return an Arrow-backed pandas DataFrame."""
    return _pandas(run_arrow(plan, input, limits=limits))
