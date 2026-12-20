// loom_extension.cpp — Loom DuckDB extension
//
// Exports: loom_duckdb_cpp_init (via DUCKDB_CPP_EXTENSION_ENTRY macro)
// Registers loom_plan, loom_compile, loom_query, loom_scan, loom_apply, the SQL service controls and optionally loom_apply_jit/loom_scan_jit.
//
// Verified Indexed plans stream projected windows into DuckDB vectors.
// Bounded DecodeScan programs use the typed decoder path.
//
// Failed binds raise SQL errors. Unsupported physical plans are rejected before
// scans. The execution provider publishes independent input-chunk windows and
// never retries native SQL after an execution error.
// Optional JIT scans share the Rust L2S1 code generator and ORC runtime.
//
// Scans own their bind and global state. Scalar UDF plans are immutable.

#define DUCKDB_EXTENSION_MAIN
#include "duckdb.hpp"
#include "loom_arrow.hpp"
#include "loom_sql.hpp"
#include "audit/bound.hpp"
#ifdef LOOM_UDF_JIT
#include "loom_decode_jit.hpp"
#include "loom_execution_provider.hpp"
#endif

extern "C" {
#include "loom.h"
}

#include <atomic>
#include <cstdint>
#include <cstddef>
#include <cstring>
#include <memory>
#include <mutex>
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

    return BindLoomSelectOrJit(context, input, data, size, text);
}

// Typed scans own an Arrow C schema and immutable Indexed reader.
struct ScanSource {
    LoomIndex *index = nullptr;
    ArrowSchema schema {};
#ifdef LOOM_UDF_JIT
    std::unique_ptr<LoomDecodeJit> decode;
#endif
    ScanSource() = default;
    ~ScanSource() {
        loom_index_close(index);
        if (schema.release) {
            schema.release(&schema);
        }
    }
    ScanSource(const ScanSource &) = delete;
    ScanSource &operator=(const ScanSource &) = delete;
};

// Map an Arrow C Data Interface format string to a DuckDB LogicalType.
// Covers the types the Loom interpreter currently emits.
bool ArrowFormatToLogicalType(const ArrowSchema &schema, LogicalType &out) {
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

static LoomRunLimits ScanJitLimits() {
    return LoomRunLimits {
        8 * 1024 * 1024,
        64ULL * 1024 * 1024,
        1ULL << 20,
        128ULL * 1024 * 1024,
        128ULL * 1024 * 1024,
    };
}

struct SidecarBindData : TableFunctionData {
    string file_path;
    shared_ptr<ScanSource> decoded;
    vector<LogicalType> col_types;
    idx_t row_count = 0;
    bool jit = false;
    LoomRunLimits jit_limits = ScanJitLimits();

    unique_ptr<FunctionData> Copy() const override {
        auto copy = make_uniq<SidecarBindData>();
        copy->file_path = file_path;
        copy->decoded = decoded;  // shared ownership
        copy->col_types = col_types;
        copy->row_count = row_count;
        copy->jit = jit;
        copy->jit_limits = jit_limits;
        return std::move(copy);
    }

    bool Equals(const FunctionData &other_p) const override {
        auto &other = other_p.Cast<SidecarBindData>();
        return file_path == other.file_path && decoded == other.decoded &&
               jit_limits.max_steps == other.jit_limits.max_steps &&
               jit_limits.max_input_bytes == other.jit_limits.max_input_bytes &&
               jit_limits.max_output_cells == other.jit_limits.max_output_cells &&
               jit_limits.max_output_bytes == other.jit_limits.max_output_bytes &&
               jit_limits.max_scratch_bytes == other.jit_limits.max_scratch_bytes;
    }
};

static constexpr idx_t PARTITION_ROWS = 32768;

struct SidecarScanState : GlobalTableFunctionState {
    std::atomic<idx_t> next {0};
    vector<column_t> columns;
    idx_t partitions;
    std::atomic<bool> jit_poisoned {false};
    std::mutex jit_budget_mutex;
    LoomRunLimits jit_remaining = ScanJitLimits();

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
void FillVector(Vector &vec, const LogicalType &type, const ArrowArray *child,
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

// A bound IndexedScan uses the same validation and execution path whether the
// caller supplied its location or DuckDB discovered it. Every other bound
// profile, including unregistered physical types, is a bind error.
static shared_ptr<ScanSource> OpenBoundPlan(const string &path, uint64_t version,
                                            const uint8_t *overlay_bytes, uintptr_t overlay_len,
                                            uint64_t &rows, const uint8_t *execution_bytes = nullptr,
                                            uintptr_t execution_len = 0) {
    const bool jit = execution_bytes != nullptr;
    const char *entry = jit ? "loom_scan_jit" : "loom_scan";
    auto decoded = make_shared_ptr<ScanSource>();
    int32_t rc = jit ? loom_index_open_jit(path.c_str(), version, overlay_bytes, overlay_len,
                                           execution_bytes, execution_len, &decoded->index, &rows,
                                           &decoded->schema)
                     : loom_index_open(path.c_str(), version, overlay_bytes, overlay_len,
                                       &decoded->index, &rows, &decoded->schema);
    if (rc == 2) {
        throw IOException("%s[host/read-failed]: cannot read '%s'", entry, path);
    }
    if (rc == 6) {
        throw BinderException("%s[verification/HashMismatch]: invalid Indexed plan or host binding for '%s'",
                              entry, path);
    }
    if (jit && rc == 7) {
        throw BinderException("%s[backend/unsupported]: explicit JIT rejected the plan (code %d)", entry, rc);
    }
    if (rc != 0 || !decoded->index) {
        throw BinderException("%s[plan/failed]: code %d for '%s'", entry, rc, path);
    }
    return decoded;
}

static shared_ptr<ScanSource> OpenEmbedded(const string &path, uint64_t &rows,
                                           const uint8_t *execution_bytes = nullptr,
                                           uintptr_t execution_len = 0) {
    uint8_t *bytes = nullptr;
    uintptr_t len = 0;
    int32_t rc = loom_extract(path.c_str(), &bytes, &len);
    auto release = [len](uint8_t *ptr) { loom_free_bytes(ptr, len); };
    std::unique_ptr<uint8_t, decltype(release)> owned(bytes, release);
    const bool jit = execution_bytes != nullptr;
    const char *entry = jit ? "loom_scan_jit" : "loom_scan";
    if (rc == 5) {
        if (jit) {
            throw BinderException("%s[sidecar/NoSidecar]: no bound Indexed plan for '%s'", entry, path);
        }
        throw BinderException("loom_scan[sidecar/NoSidecar]: no Substrait plan for '%s'. "
                              "Use DuckDB's native reader for this file.", path);
    }
    if (rc != 0 || !owned || !len) {
        throw BinderException("%s[sidecar/extract-failed]: code %d for '%s'", entry, rc, path);
    }
    return OpenBoundPlan(path, 0, bytes, len, rows, execution_bytes, execution_len);
}

static shared_ptr<ScanSource> OpenSubstrait(ClientContext &context, const string &path, uint64_t version,
                                           const string &plan_path, bool explicit_path,
                                           const string *plan_bytes, uint64_t &rows,
                                           const uint8_t *execution_bytes = nullptr,
                                           uintptr_t execution_len = 0) {
    const bool jit = execution_bytes != nullptr;
    const char *entry = jit ? "loom_scan_jit" : "loom_scan";
    if (!IsLocalPath(path) || (!plan_bytes && !IsLocalPath(plan_path))) {
        throw BinderException("%s requires local file paths", entry);
    }
    // Enforce DuckDB access policy on the plan and host for both lookup modes.
    auto &fs = FileSystem::GetFileSystem(context);
    const bool dataset = fs.DirectoryExists(path);
    const auto optional_read = FileFlags::FILE_FLAGS_READ | FileFlags::FILE_FLAGS_NULL_IF_NOT_EXISTS;
    auto host = dataset ? nullptr : fs.OpenFile(path, optional_read);
    if (!dataset && !host) {
        throw IOException("%s[host/read-failed]: cannot read '%s'", entry, path);
    }
    if (host && host->GetType() != FileType::FILE_TYPE_REGULAR) {
        throw BinderException("%s requires a regular file or Lance dataset", entry);
    }
    // A BLOB supplies the same wire bytes as a sidecar. It never triggers
    // discovery and does not bypass host, schema, digest or version checks.
    unique_ptr<FileHandle> plan;
    if (!plan_bytes) {
        plan = fs.OpenFile(plan_path, explicit_path ? FileFlags::FILE_FLAGS_READ : optional_read);
        if (!plan) {
            // Missing implicit paths alone permit probing Parquet metadata.
            if (explicit_path || dataset || version) {
                throw BinderException("%s[sidecar/NoSidecar]: no Substrait plan at '%s'", entry, plan_path);
            }
            return OpenEmbedded(path, rows, execution_bytes, execution_len);
        }
        if (plan->GetType() != FileType::FILE_TYPE_REGULAR) {
            throw BinderException("%s requires a regular plan file", entry);
        }
    }
    const auto size = plan_bytes ? plan_bytes->size() : plan->GetFileSize();
    if (!size || size > 128 * 1024 * 1024) {
        throw BinderException("%s[substrait/rejected]: invalid plan size", entry);
    }
    std::vector<uint8_t> buffer;
    if (plan) {
        buffer.resize(size);
        plan->Read(buffer.data(), size, 0);
    }
    const auto *bytes = plan_bytes ? reinterpret_cast<const uint8_t *>(plan_bytes->data()) : buffer.data();
    if (loom_substrait_is_bound(bytes, size)) {
        return OpenBoundPlan(path, version, bytes, size, rows, execution_bytes, execution_len);
    }
    if (jit) {
        throw BinderException("loom_scan_jit[substrait/rejected]: a bound Indexed sidecar is required");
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
            decoded->decode = std::make_unique<LoomDecodeJit>(program, bytes, size, stream.data(), stream.size());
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

static unique_ptr<FunctionData> SidecarBindImpl(
    ClientContext &context,
    TableFunctionBindInput &input,
    vector<LogicalType> &return_types,
    vector<string> &names,
    bool jit)
{
    const char *entry = jit ? "loom_scan_jit" : "loom_scan";
    if (input.inputs.empty() || input.inputs[0].IsNull()) {
        throw BinderException("%s requires a non-null file path", entry);
    }
    if (jit && (input.inputs.size() != 2 || input.inputs[1].IsNull() ||
                input.inputs[1].type().id() != LogicalTypeId::BLOB)) {
        throw BinderException("loom_scan_jit requires a non-null execution Plan BLOB");
    }

    auto bind_data = make_uniq<SidecarBindData>();
    bind_data->jit = jit;
    bind_data->file_path = input.inputs[0].GetValue<string>();
    if (jit) {
        auto set_limit = [&](const char *name, uint64_t LoomRunLimits::*field) {
            auto entry = input.named_parameters.find(name);
            if (entry == input.named_parameters.end()) {
                return;
            }
            if (entry->second.IsNull()) {
                throw BinderException("loom_scan_jit requires a non-null %s", name);
            }
            bind_data->jit_limits.*field = entry->second.GetValue<uint64_t>();
        };
        set_limit("jit_max_steps", &LoomRunLimits::max_steps);
        set_limit("jit_max_input_bytes", &LoomRunLimits::max_input_bytes);
        set_limit("jit_max_output_cells", &LoomRunLimits::max_output_cells);
        set_limit("jit_max_output_bytes", &LoomRunLimits::max_output_bytes);
        set_limit("jit_max_scratch_bytes", &LoomRunLimits::max_scratch_bytes);
    }

    auto &path = bind_data->file_path;
    while (path.size() > 1 && path.back() == '/') path.pop_back();
    uint64_t version = 0;
    auto arg = input.named_parameters.find("version");
    if (arg != input.named_parameters.end()) {
        if (arg->second.IsNull() || !(version = arg->second.GetValue<uint64_t>())) {
            throw BinderException("%s requires a positive snapshot version", entry);
        }
    }
    uint64_t rows = 0;
    auto substrait = input.named_parameters.find("substrait");
    auto blob = input.named_parameters.find("substrait_bytes");
    bool explicit_path = substrait != input.named_parameters.end();
    bool explicit_bytes = blob != input.named_parameters.end();
    if (explicit_path && explicit_bytes) {
        throw BinderException("%s cannot combine substrait and substrait_bytes", entry);
    }
    if ((explicit_path && substrait->second.IsNull()) || (explicit_bytes && blob->second.IsNull())) {
        throw BinderException("%s requires a non-null Substrait plan", entry);
    }
    auto plan_path = explicit_path ? substrait->second.GetValue<string>()
                                   : path + (version ? ".v" + std::to_string(version) : "") + ".substrait";
    auto plan_bytes = explicit_bytes ? &StringValue::Get(blob->second) : nullptr;
    const string *execution = jit ? &StringValue::Get(input.inputs[1]) : nullptr;
    auto execution_bytes = execution ? reinterpret_cast<const uint8_t *>(execution->data()) : nullptr;
    auto decoded = OpenSubstrait(context, path, version, explicit_bytes ? "<BLOB>" : plan_path,
                                 explicit_path, plan_bytes, rows, execution_bytes,
                                 execution ? execution->size() : 0);

#ifdef LOOM_UDF_JIT
    if (decoded->decode) {
        bind_data->col_types.push_back(LogicalType::INTEGER);
        return_types.push_back(LogicalType::INTEGER);
        names.emplace_back("value");
    }
#endif
    // The Arrow schema's children are the output columns of Indexed scans.
    int64_t n_children = decoded->schema.n_children;
    for (int64_t c = 0; c < n_children; c++) {
        const ArrowSchema *child = decoded->schema.children[c];
        LogicalType type;
        if (!ArrowFormatToLogicalType(*child, type)) {
            throw BinderException("%s[decode/unsupported-type]: column '%s' has Arrow format '%s'",
                                  entry, CStringOrEmpty(child->name), CStringOrEmpty(child->format));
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

static unique_ptr<FunctionData> SidecarBind(ClientContext &context, TableFunctionBindInput &input,
                                            vector<LogicalType> &return_types, vector<string> &names) {
    return SidecarBindImpl(context, input, return_types, names, false);
}

static unique_ptr<FunctionData> SidecarJitBind(ClientContext &context, TableFunctionBindInput &input,
                                               vector<LogicalType> &return_types, vector<string> &names) {
    return SidecarBindImpl(context, input, return_types, names, true);
}

static unique_ptr<GlobalTableFunctionState> SidecarInit(
    ClientContext & /*ctx*/,
    TableFunctionInitInput &input)
{
    auto state = make_uniq<SidecarScanState>();
    auto &bind = input.bind_data->Cast<SidecarBindData>();
    state->columns = input.column_ids;
    if (bind.jit) {
        state->jit_remaining = bind.jit_limits;
        for (auto id : state->columns) {
            if (id == COLUMN_IDENTIFIER_ROW_ID) {
                throw BinderException("loom_scan_jit does not support WITH ORDINALITY on filtered windows");
            }
        }
    }
    // Stateful decode programs use a single ordered worker across all partitions.
    state->partitions = bind.row_count && bind.decoded->index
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
        } else {
            throw InternalException("loom_scan has no typed execution source");
        }
    }
    output.SetCardinality(n);
    local.pos += n;
}

struct OwnedScanJitResult {
    ArrowArray array {};
    ArrowSchema schema {};
    ~OwnedScanJitResult() {
        loom_l2s1_free_carray(&array, &schema);
    }
};

static void ValidateScanJitResult(const SidecarBindData &bind, const OwnedScanJitResult &result,
                                  idx_t input_rows) {
    auto &array = result.array;
    auto &schema = result.schema;
    if (!array.release || !schema.release || !schema.format || string(schema.format) != "+s" ||
        array.offset != 0 || array.length < 0 || static_cast<uint64_t>(array.length) > input_rows ||
        array.null_count != 0 || array.n_children != schema.n_children ||
        schema.n_children != static_cast<int64_t>(bind.col_types.size()) || !array.children ||
        !schema.children || array.n_buffers < 1 || !array.buffers) {
        throw IOException("loom_scan_jit[execution/invalid-result]: invalid Arrow struct result");
    }
    for (int64_t c = 0; c < array.n_children; c++) {
        auto child = array.children[c];
        auto child_schema = schema.children[c];
        auto expected = bind.decoded->schema.children[c];
        if (!child || !child_schema || !expected || !child->release || !child_schema->release ||
            !child_schema->format || !expected->format ||
            string(child_schema->format) != string(expected->format) ||
            CStringOrEmpty(child_schema->name) != CStringOrEmpty(expected->name) ||
            child->n_children != 0 || child_schema->n_children != 0 || child->offset != 0 ||
            child->length != array.length || child->null_count < -1 || child->null_count > child->length ||
            child->n_buffers < 2 || !child->buffers ||
            (array.length > 0 && !child->buffers[1]) ||
            (child->null_count > 0 && !child->buffers[0])) {
            throw IOException("loom_scan_jit[execution/invalid-result]: invalid Arrow column %llu",
                              static_cast<unsigned long long>(c));
        }
    }
}

static string ScanJitProgressDetail(const LoomPublicationProgress &progress) {
    auto current = [](bool known, uint64_t rows) {
        return known ? std::to_string(rows) : "unknown";
    };
    return "published_input_rows=" + std::to_string(progress.published_input_rows) +
           ", published_output_rows=" + std::to_string(progress.published_output_rows) +
           ", current_window_input_rows=" +
           current(progress.current_window_input_known, progress.current_window_input_rows) +
           ", current_window_output_rows=" +
           current(progress.current_window_output_known, progress.current_window_output_rows);
}

static void ChargeScanJitUsage(LoomRunLimits &remaining, const LoomIndexJitUsage &usage,
                               const LoomPublicationProgress &progress) {
    auto charge = [&](uint64_t &available, uint64_t used, const char *name) {
        if (used > available) {
            throw IOException("loom_scan_jit[limits/usage]: %s exceeds the remaining scan budget; %s",
                              name, ScanJitProgressDetail(progress));
        }
        available -= used;
    };
    charge(remaining.max_steps, usage.steps, "steps");
    charge(remaining.max_input_bytes, usage.input_bytes, "input bytes");
    charge(remaining.max_output_cells, usage.output_cells, "output cells");
    charge(remaining.max_output_bytes, usage.output_bytes, "output bytes");
    charge(remaining.max_scratch_bytes, usage.scratch_bytes, "scratch bytes");
}

static void SidecarJitScan(ClientContext &, TableFunctionInput &data, DataChunk &output) {
    auto &state = data.global_state->Cast<SidecarScanState>();
    auto &local = data.local_state->Cast<SidecarLocalState>();
    auto &bind = data.bind_data->Cast<SidecarBindData>();
    try {
        while (true) {
            if (state.jit_poisoned.load()) {
                throw IOException("loom_scan_jit[execution/failed]: scan is poisoned");
            }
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
            OwnedScanJitResult result;
            LoomPublicationProgress progress {};
            {
                std::lock_guard<std::mutex> guard(state.jit_budget_mutex);
                try {
                    if (state.jit_poisoned.load()) {
                        throw IOException("loom_scan_jit[execution/failed]: scan is poisoned");
                    }
                    LoomIndexJitUsage usage {};
                    auto rc = loom_index_read_jit_usage_progress(
                        bind.decoded->index, local.pos, n, &state.jit_remaining, &result.array,
                        &result.schema, &usage, &progress);
                    if (rc != 0) {
                        if (rc == 2) {
                            throw IOException("loom_scan_jit[host/read-failed]: '%s'; %s", bind.file_path,
                                              ScanJitProgressDetail(progress));
                        }
                        if (rc == 6) {
                            throw IOException("loom_scan_jit[verification/failed]: '%s'; %s", bind.file_path,
                                              ScanJitProgressDetail(progress));
                        }
                        throw IOException("loom_scan_jit[execution/failed]: '%s' (code %d); %s",
                                          bind.file_path, rc, ScanJitProgressDetail(progress));
                    }
                    ChargeScanJitUsage(state.jit_remaining, usage, progress);
                } catch (...) {
                    state.jit_poisoned = true;
                    throw;
                }
            }
            try {
                ValidateScanJitResult(bind, result, n);
            } catch (const std::exception &error) {
                throw IOException("%s; %s", error.what(), ScanJitProgressDetail(progress));
            }
            local.pos += n;
            auto count = static_cast<idx_t>(result.array.length);
            if (count == 0) {
                continue;
            }
            for (idx_t c = 0; c < state.columns.size(); ++c) {
                auto id = state.columns[c];
                if (id == COLUMN_IDENTIFIER_EMPTY) {
                    continue;
                }
                if (id == COLUMN_IDENTIFIER_ROW_ID || id >= bind.col_types.size()) {
                    throw InternalException("loom_scan_jit invalid projected column");
                }
                FillVector(output.data[c], bind.col_types[id], result.array.children[id], 0, count);
            }
            output.SetCardinality(count);
            return;
        }
    } catch (...) {
        state.jit_poisoned = true;
        throw;
    }
}

void RegisterLoomUdf(ExtensionLoader &loader);
void RegisterLoomService(ExtensionLoader &loader);

static void LoadInternal(ExtensionLoader &loader) {
    RegisterLoomUdf(loader);
    RegisterLoomService(loader);
    RegisterLoomSql(loader);
    RegisterLoomAudit(loader);
#ifdef LOOM_UDF_JIT
    RegisterLoomExecutionProvider(loader);
#endif
    TableFunction plan("loom_plan", {LogicalType::VARCHAR}, nullptr);
    plan.named_parameters["tables"] = LogicalType::LIST(LogicalType::VARCHAR);
    plan.named_parameters["input"] = LogicalType::VARCHAR;
    plan.named_parameters["root"] = LogicalType::UBIGINT;
#ifdef LOOM_UDF_JIT
    RegisterLoomJitLimitParameters(plan);
#endif
    plan.bind_replace = PlanBindReplace;
    loader.RegisterFunction(plan);
    // A plan-only host need not enable filesystem access or grant an input path.
    TableFunction plan_bytes("loom_plan_bytes", {LogicalType::BLOB}, nullptr);
    plan_bytes.named_parameters["tables"] = LogicalType::LIST(LogicalType::VARCHAR);
#ifdef LOOM_UDF_JIT
    RegisterLoomJitLimitParameters(plan_bytes);
#endif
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
#ifdef LOOM_UDF_JIT
    TableFunction jit("loom_scan_jit", {LogicalType::VARCHAR, LogicalType::BLOB},
                      SidecarJitScan, SidecarJitBind, SidecarInit, SidecarLocalInit);
    jit.projection_pushdown = true;
    jit.named_parameters["substrait"] = LogicalType::VARCHAR;
    jit.named_parameters["substrait_bytes"] = LogicalType::BLOB;
    jit.named_parameters["version"] = LogicalType::UBIGINT;
    jit.named_parameters["jit_max_steps"] = LogicalType::UBIGINT;
    jit.named_parameters["jit_max_input_bytes"] = LogicalType::UBIGINT;
    jit.named_parameters["jit_max_output_cells"] = LogicalType::UBIGINT;
    jit.named_parameters["jit_max_output_bytes"] = LogicalType::UBIGINT;
    jit.named_parameters["jit_max_scratch_bytes"] = LogicalType::UBIGINT;
    jit.to_string = [](TableFunctionToStringInput &) {
        InsertionOrderPreservingMap<string> result;
        result["Function"] = "LOOM_SCAN_JIT";
        result["Backend"] = "L2S1_JIT";
        return result;
    };
    jit.get_partition_data = [](ClientContext &, TableFunctionGetPartitionInput &input) {
        return OperatorPartitionData(input.local_state->Cast<SidecarLocalState>().batch_index);
    };
    loader.RegisterFunction(jit);
#endif
}

// Extension entry point — exported C symbol looked up by DuckDB v1.5.3.
extern "C" {
DUCKDB_CPP_EXTENSION_ENTRY(loom, loader) {
    LoadInternal(loader);
}
}  // extern "C"
