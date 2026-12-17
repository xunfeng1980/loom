// loom_extension.cpp — Loom DuckDB extension
//
// Exports: loom_duckdb_cpp_init (via DUCKDB_CPP_EXTENSION_ENTRY macro)
// Registers loom_plan, loom_compile, loom_query, loom_scan, loom_apply, the SQL service controls and optionally loom_apply_jit.
//
// A verified physical plan streams projected windows into DuckDB vectors.
// Nonphysical Kernel plans use the Arrow interpreter at bind time.
//
// Failed binds raise SQL errors. A diagnostic must never be counted as data.
// The optional scalar JIT links LLVM separately from the Rust scan runtime.
//
// Scans own their bind and global state. Scalar UDF plans are immutable.

#define DUCKDB_EXTENSION_MAIN
#include "duckdb.hpp"
#include "loom_sql.hpp"
#include "audit/bound.hpp"
#ifdef LOOM_UDF_JIT
#include "loom_decode_jit.hpp"
#endif

extern "C" {
#include "loom.h"
}

#include <atomic>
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

static bool IsLocalPath(const string &path) {
    return !path.empty() && path.find('\0') == string::npos && !FileSystem::IsRemoteFile(path);
}

// Replace the table function in the active binder. DuckDB's system query()
// callback parses exactly one SELECT, preserving the caller's transaction,
// temporary catalog and permissions without executing a nested query.
static unique_ptr<TableRef> PlanBindReplace(ClientContext &context, TableFunctionBindInput &input) {
    if (input.inputs.empty() || input.inputs[0].IsNull()) {
        throw BinderException("Loom requires a non-null plan");
    }
    const bool in_memory = input.inputs[0].type().id() == LogicalTypeId::BLOB;
    const auto &source = StringValue::Get(input.inputs[0]);
    vector<const char *> tables;
    const char *host = nullptr;
    uint64_t root = 0;
    for (auto &arg : input.named_parameters) {
        if (arg.second.IsNull()) {
            throw BinderException("loom_plan requires a non-null %s", arg.first);
        }
        if (StringUtil::CIEquals(arg.first, "tables")) {
            for (auto &name : ListValue::GetChildren(arg.second)) {
                if (name.IsNull() || StringValue::Get(name).empty() ||
                    StringValue::Get(name).find('\0') != string::npos) {
                    throw BinderException("loom_plan requires non-empty table names without NULs");
                }
                tables.push_back(StringValue::Get(name).c_str());
            }
        } else if (StringUtil::CIEquals(arg.first, "input")) {
            // The actual read, if present, goes through loom_scan's host checks.
            if (!IsLocalPath(StringValue::Get(arg.second))) {
                throw BinderException("loom_plan requires a local input path");
            }
            host = StringValue::Get(arg.second).c_str();
        } else if (StringUtil::CIEquals(arg.first, "root")) {
            root = arg.second.GetValue<uint64_t>();
        }
    }
    vector<uint8_t> bytes;
    auto data = reinterpret_cast<const uint8_t *>(source.data());
    auto size = source.size();
    if (!in_memory) {
        if (!IsLocalPath(source)) throw BinderException("loom_plan requires a local plan path");
        auto &fs = FileSystem::GetFileSystem(context);
        auto file = fs.OpenFile(source, FileFlags::FILE_FLAGS_READ);
        if (file->GetType() != FileType::FILE_TYPE_REGULAR) {
            throw BinderException("loom_plan requires a regular plan file");
        }
        size = file->GetFileSize();
        if (size && size <= LOOM_PLAN_MAX_BYTES) {
            bytes.resize(size);
            file->Read(bytes.data(), size, 0);
            data = bytes.data();
        }
    }
    if (!size || size > LOOM_PLAN_MAX_BYTES) {
        throw BinderException("loom_plan requires a non-empty plan of at most 1 MiB");
    }
    char *text = nullptr;
    auto rc = loom_plan_compile(data, size, tables.data(), tables.size(), host, root, &text);
    std::unique_ptr<char, decltype(&loom_free_cstr)> result(text, &loom_free_cstr);
    if (rc || !result) {
        throw BinderException("loom_plan rejected the plan (code %d): %s", rc, CStringOrEmpty(text));
    }

    return BindLoomSelect(context, input, text);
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

// Physical scans own an Arrow C schema and immutable plan. Nonphysical Kernels
// instead own the schema and a materialized Arrow array.
struct ScanSource {
    LoomScanPlan *plan = nullptr;
    LoomIndex *index = nullptr;
    ArrowSchema schema {};
    ArrowArray array {};
#ifdef LOOM_UDF_JIT
    std::unique_ptr<LoomDecodeJit> decode;
#endif
    ScanSource() = default;
    ~ScanSource() {
        loom_index_close(index);
        loom_scan_close(plan);
        if (array.release) {
            array.release(&array);
        }
        if (schema.release) {
            schema.release(&schema);
        }
    }
    ScanSource(const ScanSource &) = delete;
    ScanSource &operator=(const ScanSource &) = delete;
};

// Map an Arrow C Data Interface format string to a DuckDB LogicalType.
// Covers the types the Loom interpreter currently emits.
static bool ArrowFormatToLogicalType(const ArrowSchema &schema, LogicalType &out) {
    auto format = schema.format;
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
    if (f == "z") { out = LogicalType::BLOB; return true; }
    if (f.rfind("+w:", 0) == 0 && schema.n_children == 1) {
        LogicalType item;
        if (!ArrowFormatToLogicalType(*schema.children[0], item)) return false;
        out = LogicalType::ARRAY(item, std::stoull(f.substr(3)));
        return true;
    }
    return false;
}

struct SidecarBindData : TableFunctionData {
    string file_path;
    shared_ptr<ScanSource> decoded;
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

static constexpr idx_t PARTITION_ROWS = 32768;

struct SidecarScanState : GlobalTableFunctionState {
    std::atomic<idx_t> next {0};
    vector<column_t> columns;
    idx_t partitions;

    idx_t MaxThreads() const override {
        return partitions;
    }
};

struct SidecarLocalState : LocalTableFunctionState {
    idx_t pos = 0;
    idx_t end = 0;
    idx_t batch_index = 0;
    int32_t previous = 0;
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
    case LogicalTypeId::ARRAY: {
        const auto dim = ArrayType::GetSize(type);
        FillVector(ArrayVector::GetEntry(vec), ArrayType::GetChildType(type),
                   child->children[0], base * dim, n * dim);
        mark_nulls();
        break;
    }
    case LogicalTypeId::BLOB:
    case LogicalTypeId::VARCHAR: {
        auto offsets = static_cast<const int32_t *>(child->buffers[1]);
        auto chars = static_cast<const char *>(child->buffers[2]);
        auto dst = FlatVector::GetData<string_t>(vec);
        for (idx_t i = 0; i < n; i++) {
            int64_t k = base + static_cast<int64_t>(i);
            int32_t start = offsets[k];
            int32_t end = offsets[k + 1];
            dst[i] = StringVector::AddStringOrBlob(vec, end == start ? "" : chars + start,
                                                   static_cast<idx_t>(end - start));
        }
        mark_nulls();
        break;
    }
    default:
        throw InternalException("loom_scan cannot materialize type %s", type.ToString());
    }
}

// A bound Kernel or IndexedScan uses the same validation and execution path
// whether the caller supplied its location or DuckDB discovered it.
static shared_ptr<ScanSource> OpenBoundPlan(const string &path, uint64_t version,
                                            const uint8_t *overlay_bytes, uintptr_t overlay_len,
                                            uint64_t &rows) {
    auto decoded = make_shared_ptr<ScanSource>();
    int32_t rc = loom_index_open(path.c_str(), version, overlay_bytes, overlay_len,
                                 &decoded->index, &rows, &decoded->schema);
    if (rc == 0 && !decoded->index) {
        rc = loom_scan_open(path.c_str(), overlay_bytes, overlay_len,
                            &decoded->plan, &rows, &decoded->schema);
    }
    if (rc == 2) {
        throw IOException("loom_scan[host/read-failed]: cannot read '%s'", path);
    }
    if (rc == 6) {
        throw BinderException("loom_scan[verification/HashMismatch]: invalid IR or host binding for '%s'",
                              path);
    }
    if (rc != 0) {
        throw BinderException("loom_scan[plan/failed]: code %d for '%s'", rc, path);
    }
    if (!decoded->plan && !decoded->index) {
        std::vector<uint8_t> host;
        if (!ReadFileBytes(path, host)) {
            throw IOException("loom_scan[host/read-failed]: cannot read '%s'", path);
        }
        const uint8_t *host_ptr = host.empty() ? nullptr : host.data();
        uintptr_t host_len = host.size();

        int32_t decode_rc = loom_decode_carray(overlay_bytes, overlay_len, host_ptr, host_len,
                                             &decoded->schema, &decoded->array);
        if (decode_rc != 0 || !decoded->schema.release || !decoded->array.release) {
            const char *decision_json = nullptr;
            loom_route(overlay_bytes, overlay_len, host_ptr, host_len, &decision_json);
            std::unique_ptr<char, decltype(&loom_free_cstr)> decision(
                const_cast<char *>(decision_json), &loom_free_cstr);
            throw BinderException("loom_scan[decode/failed]: code %d for '%s'. %s",
                                  decode_rc, path, CStringOrEmpty(decision.get()));
        }

        rows = static_cast<uint64_t>(decoded->array.length);
    }
    return decoded;
}

static shared_ptr<ScanSource> OpenEmbedded(const string &path, uint64_t &rows) {
    uint8_t *bytes = nullptr;
    uintptr_t len = 0;
    int32_t rc = loom_extract(path.c_str(), &bytes, &len);
    auto release = [len](uint8_t *ptr) { loom_free_bytes(ptr, len); };
    std::unique_ptr<uint8_t, decltype(release)> owned(bytes, release);
    if (rc == 5) {
        throw BinderException("loom_scan[sidecar/NoSidecar]: no Substrait plan for '%s'. "
                              "Use DuckDB's native reader for this file.", path);
    }
    if (rc != 0 || !owned || !len) {
        throw BinderException("loom_scan[sidecar/extract-failed]: code %d for '%s'", rc, path);
    }
    return OpenBoundPlan(path, 0, bytes, len, rows);
}

static shared_ptr<ScanSource> OpenSubstrait(ClientContext &context, const string &path, uint64_t version,
                                           const string &plan_path, bool explicit_path,
                                           const string *plan_bytes, uint64_t &rows) {
    if (!IsLocalPath(path) || (!plan_bytes && !IsLocalPath(plan_path))) {
        throw BinderException("loom_scan requires local file paths");
    }
    // Enforce DuckDB access policy on the plan and host for both lookup modes.
    auto &fs = FileSystem::GetFileSystem(context);
    const bool dataset = fs.DirectoryExists(path);
    const auto optional_read = FileFlags::FILE_FLAGS_READ | FileFlags::FILE_FLAGS_NULL_IF_NOT_EXISTS;
    auto host = dataset ? nullptr : fs.OpenFile(path, optional_read);
    if (!dataset && !host) {
        throw IOException("loom_scan[host/read-failed]: cannot read '%s'", path);
    }
    if (host && host->GetType() != FileType::FILE_TYPE_REGULAR) {
        throw BinderException("loom_scan requires a regular file or Lance dataset");
    }
    // A BLOB supplies the same wire bytes as a sidecar. It never triggers
    // discovery and does not bypass host, schema, digest or version checks.
    unique_ptr<FileHandle> plan;
    if (!plan_bytes) {
        plan = fs.OpenFile(plan_path, explicit_path ? FileFlags::FILE_FLAGS_READ : optional_read);
        if (!plan) {
            // Missing implicit paths alone permit probing Parquet metadata.
            if (explicit_path || dataset || version) {
                throw BinderException("loom_scan[sidecar/NoSidecar]: no Substrait plan at '%s'", plan_path);
            }
            return OpenEmbedded(path, rows);
        }
        if (plan->GetType() != FileType::FILE_TYPE_REGULAR) {
            throw BinderException("loom_scan requires a regular plan file");
        }
    }
    const auto size = plan_bytes ? plan_bytes->size() : plan->GetFileSize();
    if (!size || size > 128 * 1024 * 1024) {
        throw BinderException("loom_scan[substrait/rejected]: invalid plan size");
    }
    std::vector<uint8_t> buffer;
    if (plan) {
        buffer.resize(size);
        plan->Read(buffer.data(), size, 0);
    }
    const auto *bytes = plan_bytes ? reinterpret_cast<const uint8_t *>(plan_bytes->data()) : buffer.data();
    if (loom_substrait_is_bound(bytes, size)) {
        return OpenBoundPlan(path, version, bytes, size, rows);
    }
    if (version || dataset) {
        throw BinderException("loom_scan requires a file without version for this Substrait profile");
    }
    if (size > 64 * 1024) {
        throw BinderException("loom_scan[substrait/rejected]: compact plan exceeds 64 KiB");
    }
    auto decoded = make_shared_ptr<ScanSource>();
    auto rc = loom_substrait_open(path.c_str(), bytes, size, &decoded->index, &rows, &decoded->schema);
    // Only a schema/profile rejection can select the other typed reader.
    // Host failures never fall through to an alternate execution path.
    if (rc == 3) {
        LoomDecodeProgram program {};
        if (loom_decode_verify(bytes, size, &program) == 0) {
#ifdef LOOM_UDF_JIT
            if (host->GetFileSize() != program.size) {
                throw BinderException("loom_scan[verification/size]: compressed input length mismatch");
            }
            std::vector<uint8_t> stream(program.size);
            host->Read(stream.data(), program.size, 0);
            if (!loom_decode_matches(&program, stream.data(), stream.size())) {
                throw BinderException("loom_scan[verification/HashMismatch]: compressed input changed");
            }
            decoded->decode = std::make_unique<LoomDecodeJit>(program, std::move(stream));
            rows = program.rows;
            return decoded;
#else
            throw BinderException("loom_scan[decode/jit-required]: build with LOOM_UDF_JIT=ON");
#endif
        }
    }
    if (rc == 2) {
        throw IOException("loom_scan[host/read-failed]: cannot read '%s'", path);
    }
    if (rc == 6) {
        throw BinderException("loom_scan[verification/HashMismatch]: invalid host binding for '%s'", path);
    }
    if (rc != 0 || !decoded->index) {
        throw BinderException("loom_scan[substrait/rejected]: invalid or unsupported plan '%s'", plan_path);
    }
    return decoded;
}

static unique_ptr<FunctionData> SidecarBind(
    ClientContext &context,
    TableFunctionBindInput &input,
    vector<LogicalType> &return_types,
    vector<string> &names)
{
    if (input.inputs.empty() || input.inputs[0].IsNull()) {
        throw BinderException("loom_scan requires a non-null file path");
    }

    auto bind_data = make_uniq<SidecarBindData>();
    bind_data->file_path = input.inputs[0].GetValue<string>();

    auto &path = bind_data->file_path;
    while (path.size() > 1 && path.back() == '/') path.pop_back();
    uint64_t version = 0;
    auto arg = input.named_parameters.find("version");
    if (arg != input.named_parameters.end()) {
        if (arg->second.IsNull() || !(version = arg->second.GetValue<uint64_t>())) {
            throw BinderException("loom_scan requires a positive snapshot version");
        }
    }
    uint64_t rows = 0;
    auto substrait = input.named_parameters.find("substrait");
    auto blob = input.named_parameters.find("substrait_bytes");
    bool explicit_path = substrait != input.named_parameters.end();
    bool explicit_bytes = blob != input.named_parameters.end();
    if (explicit_path && explicit_bytes) {
        throw BinderException("loom_scan cannot combine substrait and substrait_bytes");
    }
    if ((explicit_path && substrait->second.IsNull()) || (explicit_bytes && blob->second.IsNull())) {
        throw BinderException("loom_scan requires a non-null Substrait plan");
    }
    auto plan_path = explicit_path ? substrait->second.GetValue<string>()
                                   : path + (version ? ".v" + std::to_string(version) : "") + ".substrait";
    auto plan_bytes = explicit_bytes ? &StringValue::Get(blob->second) : nullptr;
    auto decoded = OpenSubstrait(context, path, version, explicit_bytes ? "<BLOB>" : plan_path,
                                 explicit_path, plan_bytes, rows);

#ifdef LOOM_UDF_JIT
    if (decoded->decode) {
        bind_data->col_types.push_back(LogicalType::INTEGER);
        return_types.push_back(LogicalType::INTEGER);
        names.emplace_back("value");
    }
#endif
    // The exported struct array's children are the output columns of Arrow scans.
    int64_t n_children = decoded->schema.n_children;
    for (int64_t c = 0; c < n_children; c++) {
        const ArrowSchema *child = decoded->schema.children[c];
        LogicalType type;
        if (!ArrowFormatToLogicalType(*child, type)) {
            throw BinderException("loom_scan[decode/unsupported-type]: column '%s' has Arrow format '%s'",
                                  CStringOrEmpty(child->name), CStringOrEmpty(child->format));
        }
        bind_data->col_types.push_back(type);
        return_types.push_back(type);
        names.push_back(child->name != nullptr ? string(child->name)
                                               : ("col" + std::to_string(c)));
    }

    bind_data->row_count = rows;
    bind_data->decoded = decoded;
    return std::move(bind_data);
}

static unique_ptr<GlobalTableFunctionState> SidecarInit(
    ClientContext & /*ctx*/,
    TableFunctionInitInput &input)
{
    auto state = make_uniq<SidecarScanState>();
    auto &bind = input.bind_data->Cast<SidecarBindData>();
    state->columns = input.column_ids;
    // Stateful decode programs use a single ordered worker across all partitions.
    state->partitions = bind.row_count && (bind.decoded->plan || bind.decoded->index)
        ? (bind.row_count + PARTITION_ROWS - 1) / PARTITION_ROWS : 1;
    return std::move(state);
}

static unique_ptr<LocalTableFunctionState> SidecarLocalInit(
    ExecutionContext &, TableFunctionInitInput &, GlobalTableFunctionState *) {
    return make_uniq<SidecarLocalState>();
}

static void SidecarScan(ClientContext &, TableFunctionInput &data, DataChunk &output) {
    auto &state = data.global_state->Cast<SidecarScanState>();
    auto &local = data.local_state->Cast<SidecarLocalState>();
    auto &bind = data.bind_data->Cast<SidecarBindData>();
    auto &source = *bind.decoded;

    if (local.pos == local.end) {
        local.pos = state.next.fetch_add(PARTITION_ROWS);
        if (local.pos >= bind.row_count) {
            output.SetCardinality(0);
            return;
        }
        local.batch_index = local.pos / PARTITION_ROWS;
        local.end = MinValue<idx_t>(local.pos + PARTITION_ROWS, bind.row_count);
    }
    idx_t n = MinValue<idx_t>(local.end - local.pos, STANDARD_VECTOR_SIZE);
#ifdef LOOM_UDF_JIT
    if (source.decode) {
        int32_t scratch[STANDARD_VECTOR_SIZE];
        int32_t *values = scratch;
        for (idx_t c = 0; c < state.columns.size(); ++c) {
            auto id = state.columns[c];
            if (id == 0) {
                values = FlatVector::GetData<int32_t>(output.data[c]);
            } else if (id == COLUMN_IDENTIFIER_ROW_ID) {
                output.data[c].Sequence(local.pos, 1, n);
            } else if (id != COLUMN_IDENTIFIER_EMPTY) {
                throw InternalException("invalid stream projection");
            }
        }
        // Advance even when only ordinality was requested.
        if (!source.decode->Read(local.pos, n, local.previous, values)) {
            throw OutOfRangeException("loom_scan[decode/overflow]: INTEGER overflow");
        }
        local.previous = values[n - 1];
        output.SetCardinality(n);
        local.pos += n;
        return;
    }
#endif
    for (idx_t c = 0; c < state.columns.size(); ++c) {
        auto id = state.columns[c];
        auto &vec = output.data[c];
        if (id == COLUMN_IDENTIFIER_ROW_ID) {
            vec.Sequence(local.pos, 1, n);
        } else if (id == COLUMN_IDENTIFIER_EMPTY) {
            continue;
        } else if (id >= bind.col_types.size()) {
            throw InternalException("loom_scan invalid projected column");
        } else if (source.index) {
            ArrowArray array {};
            auto rc = loom_index_read(source.index, id, local.pos, n, &array);
            if (rc != 0 || !array.release) {
                throw IOException("loom_scan[index/read-failed]: '%s' (code %d)", bind.file_path, rc);
            }
            auto release = [](ArrowArray *a) { a->release(a); };
            std::unique_ptr<ArrowArray, decltype(release)> guard(&array, release);
            FillVector(vec, bind.col_types[id], &array, 0, n);
        } else if (source.plan) {
            auto bytes = n * GetTypeIdSize(vec.GetType().InternalType());
            auto rc = loom_scan_read(source.plan, id, local.pos, n, FlatVector::GetData(vec), bytes);
            if (rc != 0) {
                throw IOException("loom_scan[host/read-failed]: changed or unreadable file '%s' (code %d)",
                                  bind.file_path, rc);
            }
        } else {
            FillVector(vec, bind.col_types[id], source.array.children[id], local.pos, n);
        }
    }
    output.SetCardinality(n);
    local.pos += n;
}

void RegisterLoomUdf(ExtensionLoader &loader);
void RegisterLoomService(ExtensionLoader &loader);

static void LoadInternal(ExtensionLoader &loader) {
    RegisterLoomUdf(loader);
    RegisterLoomService(loader);
    RegisterLoomSql(loader);
    RegisterLoomAudit(loader);
    TableFunction plan("loom_plan", {LogicalType::VARCHAR}, nullptr);
    plan.named_parameters["tables"] = LogicalType::LIST(LogicalType::VARCHAR);
    plan.named_parameters["input"] = LogicalType::VARCHAR;
    plan.named_parameters["root"] = LogicalType::UBIGINT;
    plan.bind_replace = PlanBindReplace;
    loader.RegisterFunction(plan);
    // A plan-only host need not enable filesystem access or grant an input path.
    TableFunction plan_bytes("loom_plan_bytes", {LogicalType::BLOB}, nullptr);
    plan_bytes.named_parameters["tables"] = LogicalType::LIST(LogicalType::VARCHAR);
    plan_bytes.bind_replace = PlanBindReplace;
    loader.RegisterFunction(plan_bytes);
    TableFunction fn("loom_scan", {LogicalType::VARCHAR}, SidecarScan, SidecarBind,
                     SidecarInit, SidecarLocalInit);
    fn.projection_pushdown = true;
    fn.named_parameters["substrait"] = LogicalType::VARCHAR;
    fn.named_parameters["substrait_bytes"] = LogicalType::BLOB;
    fn.named_parameters["version"] = LogicalType::UBIGINT;
#ifdef LOOM_UDF_JIT
    fn.to_string = [](TableFunctionToStringInput &input) {
        InsertionOrderPreservingMap<string> result;
        result["Function"] = "LOOM_SCAN";
        if (input.bind_data && input.bind_data->Cast<SidecarBindData>().decoded->decode) {
            result["Decoder"] = "LLVM JIT";
        }
        return result;
    };
#endif
    fn.cardinality = [](ClientContext &, const FunctionData *data) {
        return make_uniq<NodeStatistics>(data->Cast<SidecarBindData>().row_count);
    };
    fn.get_partition_data = [](ClientContext &, TableFunctionGetPartitionInput &input) {
        return OperatorPartitionData(input.local_state->Cast<SidecarLocalState>().batch_index);
    };
    loader.RegisterFunction(fn);
}

// Extension entry point — exported C symbol looked up by DuckDB v1.5.3.
extern "C" {
DUCKDB_CPP_EXTENSION_ENTRY(loom, loader) {
    LoadInternal(loader);
}
}  // extern "C"
