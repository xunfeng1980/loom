// loom_extension.cpp — Loom DuckDB extension
//
// Exports: loom_duckdb_cpp_init (via DUCKDB_CPP_EXTENSION_ENTRY macro)
// Registers: loom_scan(VARCHAR) — table function.
//
// loom_decode_carray verifies the IR and bindings, routes, and decodes the
// file through the L2Core interpreter. Only ask loom_route for diagnostics on
// failure so a successful query hashes the file once.
//
// Failed binds raise SQL errors. A diagnostic must never be counted as data.
// Links only libloom_ffi.a (JIT/LLVM excluded — see CMakeLists.txt).
//
// Thread-safety: each query creates fresh bind+global state; no shared mutable
// state is used in this extension.

#define DUCKDB_EXTENSION_MAIN
#include "vendor/duckdb-src/duckdb.hpp"  // DuckDB v1.5.3 amalgamated header

extern "C" {
#include "../../crates/loom-ffi/include/loom.h"
}

#include <cstdint>
#include <cstddef>
#include <cstring>
#include <fstream>
#include <memory>
#include <string>
#include <vector>

using namespace duckdb;

static string CStringOrEmpty(const char *value) {
    return value == nullptr ? string() : string(value);
}

// Read an entire file into a byte buffer. Returns false on failure.
static bool ReadFileBytes(const string &path, std::vector<uint8_t> &out) {
    std::ifstream in(path, std::ios::binary | std::ios::ate);
    if (!in) {
        return false;
    }
    std::streamsize size = in.tellg();
    if (size < 0) {
        return false;
    }
    in.seekg(0, std::ios::beg);
    out.resize(static_cast<size_t>(size));
    if (size == 0) {
        return true;
    }
    return static_cast<bool>(in.read(reinterpret_cast<char *>(out.data()), size));
}

// Owns a decoded Arrow C struct array (schema + array); releases both via their
// C Data Interface release callbacks on destruction.
struct DecodedArrow {
    ArrowSchema schema;
    ArrowArray array;

    DecodedArrow() {
        schema.release = nullptr;
        array.release = nullptr;
    }
    ~DecodedArrow() {
        if (array.release) {
            array.release(&array);
        }
        if (schema.release) {
            schema.release(&schema);
        }
    }
    DecodedArrow(const DecodedArrow &) = delete;
    DecodedArrow &operator=(const DecodedArrow &) = delete;
};

// Map an Arrow C Data Interface format string to a DuckDB LogicalType.
// Covers the types the Loom interpreter currently emits.
static bool ArrowFormatToLogicalType(const char *format, LogicalType &out) {
    if (format == nullptr) {
        return false;
    }
    string f(format);
    if (f == "i") { out = LogicalType::INTEGER; return true; }   // int32
    if (f == "l") { out = LogicalType::BIGINT; return true; }    // int64
    if (f == "f") { out = LogicalType::FLOAT; return true; }     // float32
    if (f == "g") { out = LogicalType::DOUBLE; return true; }    // float64
    if (f == "b") { out = LogicalType::BOOLEAN; return true; }   // bool
    if (f == "u") { out = LogicalType::VARCHAR; return true; }   // utf8
    return false;
}

struct SidecarBindData : TableFunctionData {
    string file_path;
    // Loom-native decoded columns.
    shared_ptr<DecodedArrow> decoded;
    vector<LogicalType> col_types;
    idx_t row_count = 0;

    unique_ptr<FunctionData> Copy() const override {
        auto copy = make_uniq<SidecarBindData>();
        copy->file_path = file_path;
        copy->decoded = decoded;  // shared ownership
        copy->col_types = col_types;
        copy->row_count = row_count;
        return std::move(copy);
    }

    bool Equals(const FunctionData &other_p) const override {
        auto &other = other_p.Cast<SidecarBindData>();
        return file_path == other.file_path && decoded == other.decoded;
    }
};

struct SidecarScanState : GlobalTableFunctionState {
    idx_t row_offset = 0;     // loom-native: next row to emit

    idx_t MaxThreads() const override {
        return 1;
    }
};

// Read a bit from an Arrow validity bitmap (1 = valid). Null bitmap => valid.
static inline bool ArrowBitSet(const uint8_t *bitmap, int64_t index) {
    if (bitmap == nullptr) {
        return true;
    }
    return (bitmap[index >> 3] >> (index & 7)) & 1;
}

// Materialize `n` rows starting at `src_row` from one Arrow child array into a
// DuckDB output vector of the given logical type.
static void FillVector(Vector &vec, const LogicalType &type, const ArrowArray *child,
                       int64_t src_row, idx_t n) {
    const int64_t base = child->offset + src_row;
    const uint8_t *validity =
        child->n_buffers > 0 ? static_cast<const uint8_t *>(child->buffers[0]) : nullptr;
    auto &out_validity = FlatVector::Validity(vec);

    auto mark_nulls = [&](void) {
        if (child->null_count == 0 || validity == nullptr) {
            return;
        }
        for (idx_t i = 0; i < n; i++) {
            if (!ArrowBitSet(validity, base + static_cast<int64_t>(i))) {
                out_validity.SetInvalid(i);
            }
        }
    };

    switch (type.id()) {
    case LogicalTypeId::INTEGER: {
        auto src = static_cast<const int32_t *>(child->buffers[1]);
        auto dst = FlatVector::GetData<int32_t>(vec);
        for (idx_t i = 0; i < n; i++) dst[i] = src[base + static_cast<int64_t>(i)];
        mark_nulls();
        break;
    }
    case LogicalTypeId::BIGINT: {
        auto src = static_cast<const int64_t *>(child->buffers[1]);
        auto dst = FlatVector::GetData<int64_t>(vec);
        for (idx_t i = 0; i < n; i++) dst[i] = src[base + static_cast<int64_t>(i)];
        mark_nulls();
        break;
    }
    case LogicalTypeId::FLOAT: {
        auto src = static_cast<const float *>(child->buffers[1]);
        auto dst = FlatVector::GetData<float>(vec);
        for (idx_t i = 0; i < n; i++) dst[i] = src[base + static_cast<int64_t>(i)];
        mark_nulls();
        break;
    }
    case LogicalTypeId::DOUBLE: {
        auto src = static_cast<const double *>(child->buffers[1]);
        auto dst = FlatVector::GetData<double>(vec);
        for (idx_t i = 0; i < n; i++) dst[i] = src[base + static_cast<int64_t>(i)];
        mark_nulls();
        break;
    }
    case LogicalTypeId::BOOLEAN: {
        auto src = static_cast<const uint8_t *>(child->buffers[1]);  // bit-packed
        auto dst = FlatVector::GetData<bool>(vec);
        for (idx_t i = 0; i < n; i++) {
            dst[i] = ArrowBitSet(src, base + static_cast<int64_t>(i));
        }
        mark_nulls();
        break;
    }
    case LogicalTypeId::VARCHAR: {
        auto offsets = static_cast<const int32_t *>(child->buffers[1]);
        auto chars = static_cast<const char *>(child->buffers[2]);
        auto dst = FlatVector::GetData<string_t>(vec);
        for (idx_t i = 0; i < n; i++) {
            int64_t k = base + static_cast<int64_t>(i);
            int32_t start = offsets[k];
            int32_t end = offsets[k + 1];
            dst[i] = StringVector::AddString(vec, chars + start,
                                             static_cast<idx_t>(end - start));
        }
        mark_nulls();
        break;
    }
    default:
        throw InternalException("loom_scan cannot materialize type %s", type.ToString());
    }
}

static unique_ptr<FunctionData> SidecarBind(
    ClientContext & /*ctx*/,
    TableFunctionBindInput &input,
    vector<LogicalType> &return_types,
    vector<string> &names)
{
    if (input.inputs.empty() || input.inputs[0].IsNull()) {
        throw BinderException("loom_scan requires a non-null file path");
    }

    auto bind_data = make_uniq<SidecarBindData>();
    bind_data->file_path = input.inputs[0].GetValue<string>();

    uint8_t *overlay_bytes = nullptr;
    uintptr_t overlay_len = 0;
    int32_t extract_rc = loom_extract(bind_data->file_path.c_str(),
                                              &overlay_bytes, &overlay_len);

    auto release_overlay = [overlay_len](uint8_t *ptr) { loom_free_bytes(ptr, overlay_len); };
    std::unique_ptr<uint8_t, decltype(release_overlay)> overlay(overlay_bytes, release_overlay);
    if (extract_rc == 5) {
        throw BinderException("loom_scan[sidecar/NoSidecar]: no Loom sidecar for '%s'. "
                              "Use DuckDB's native reader for this file.", bind_data->file_path);
    }
    if (extract_rc != 0 || !overlay || overlay_len == 0) {
        throw BinderException("loom_scan[sidecar/extract-failed]: code %d for '%s'",
                              extract_rc, bind_data->file_path);
    }

    std::vector<uint8_t> host;
    if (!ReadFileBytes(bind_data->file_path, host)) {
        throw IOException("loom_scan[host/read-failed]: cannot read '%s'", bind_data->file_path);
    }
    const uint8_t *host_ptr = host.empty() ? nullptr : host.data();
    uintptr_t host_len = host.size();

    auto decoded = make_shared_ptr<DecodedArrow>();
    int32_t decode_rc = loom_decode_carray(overlay_bytes, overlay_len, host_ptr, host_len,
                                         &decoded->schema, &decoded->array);
    if (decode_rc != 0 || !decoded->schema.release || !decoded->array.release) {
        const char *decision_json = nullptr;
        loom_route(overlay_bytes, overlay_len, host_ptr, host_len, &decision_json);
        std::unique_ptr<char, decltype(&loom_free_cstr)> decision(
            const_cast<char *>(decision_json), &loom_free_cstr);
        throw BinderException("loom_scan[decode/failed]: code %d for '%s'. %s",
                              decode_rc, bind_data->file_path, CStringOrEmpty(decision.get()));
    }

    // The exported struct array's children are the output columns.
    int64_t n_children = decoded->schema.n_children;
    for (int64_t c = 0; c < n_children; c++) {
        const ArrowSchema *child = decoded->schema.children[c];
        LogicalType type;
        if (!ArrowFormatToLogicalType(child->format, type)) {
            throw BinderException("loom_scan[decode/unsupported-type]: column '%s' has Arrow format '%s'",
                                  CStringOrEmpty(child->name), CStringOrEmpty(child->format));
        }
        bind_data->col_types.push_back(type);
        return_types.push_back(type);
        names.push_back(child->name != nullptr ? string(child->name)
                                               : ("col" + std::to_string(c)));
    }

    bind_data->row_count = static_cast<idx_t>(decoded->array.length);
    bind_data->decoded = decoded;
    return std::move(bind_data);
}

static unique_ptr<GlobalTableFunctionState> SidecarInit(
    ClientContext & /*ctx*/,
    TableFunctionInitInput & /*input*/)
{
    return make_uniq<SidecarScanState>();
}

static void SidecarScan(
    ClientContext & /*ctx*/,
    TableFunctionInput &data,
    DataChunk &output)
{
    auto &state = data.global_state->Cast<SidecarScanState>();
    auto &bind_data = data.bind_data->Cast<SidecarBindData>();

    // Loom-native: emit decoded rows in STANDARD_VECTOR_SIZE chunks.
    idx_t remaining = bind_data.row_count - state.row_offset;
    if (remaining == 0) {
        output.SetCardinality(0);
        return;
    }
    idx_t n = MinValue<idx_t>(remaining, STANDARD_VECTOR_SIZE);

    const ArrowArray &array = bind_data.decoded->array;
    for (idx_t c = 0; c < bind_data.col_types.size(); c++) {
        const ArrowArray *child = array.children[c];
        FillVector(output.data[c], bind_data.col_types[c], child,
                   static_cast<int64_t>(state.row_offset), n);
    }
    output.SetCardinality(n);
    state.row_offset += n;
}

static void LoadInternal(ExtensionLoader &loader) {
    TableFunction fn(
        "loom_scan",
        {LogicalType::VARCHAR},
        SidecarScan,
        SidecarBind,
        SidecarInit);
    fn.projection_pushdown = false;
    loader.RegisterFunction(fn);
}

// Extension entry point — exported C symbol looked up by DuckDB v1.5.3.
extern "C" {
DUCKDB_CPP_EXTENSION_ENTRY(loom, loader) {
    LoadInternal(loader);
}
}  // extern "C"
