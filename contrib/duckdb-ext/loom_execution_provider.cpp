#include "loom_execution_provider.hpp"

#include "loom_arrow.hpp"
#include "loom_sql.hpp"
#include "duckdb/parser/expression/columnref_expression.hpp"
#include "duckdb/parser/expression/comparison_expression.hpp"
#include "duckdb/parser/expression/constant_expression.hpp"
#include "duckdb/parser/expression/function_expression.hpp"
#include "duckdb/parser/expression/subquery_expression.hpp"
#include "duckdb/parser/parser.hpp"
#include "duckdb/parser/statement/select_statement.hpp"
#include "duckdb/parser/tableref/table_function_ref.hpp"

extern "C" {
#include "loom_duckdb.h"

int32_t loom_l2s1_usage_upper(const LoomL2S1Handle *handle, const char *table_name,
                              const uint8_t *input_bytes, uintptr_t input_len, LoomBackend backend,
                              uint64_t *out_steps, uint64_t *out_output_cells, uint64_t *out_output_bytes);
int32_t loom_l2s1_run_carray_backend_usage(const LoomL2S1Handle *handle, const char *table_name,
                                           const uint8_t *input_bytes, uintptr_t input_len, LoomBackend backend,
                                           const LoomRunLimits *limits, ArrowArray *out_array,
                                           ArrowSchema *out_schema, LoomBackend *out_backend, uint64_t *out_steps,
                                           uint64_t *out_output_cells, uint64_t *out_output_bytes);
}

#include <exception>
#include <limits>
#include <mutex>

namespace duckdb {
namespace {

constexpr uint64_t MAX_INPUT_BYTES = 64ULL * 1024 * 1024;
constexpr const char *JIT_LIMIT_NAMES[] = {
    "jit_max_steps",
    "jit_max_input_bytes",
    "jit_max_output_cells",
    "jit_max_output_bytes",
    "jit_max_scratch_bytes",
};

string ErrorOrEmpty(const char *text) {
    return text ? string(text) : string();
}

struct JitProgram {
    LoomL2S1Handle *handle = nullptr;
    ~JitProgram() {
        if (handle) loom_l2s1_close(handle);
    }
};

struct ReleaseSchema {
    void operator()(ArrowSchema *schema) const {
        if (schema->release) {
            schema->release(schema);
        }
    }
};

struct FreePlanBytes {
    uintptr_t len;
    void operator()(uint8_t *bytes) const {
        if (bytes) {
            loom_free_bytes(bytes, len);
        }
    }
};

struct JitUsage {
    uint64_t steps = 0;
    uint64_t output_cells = 0;
    uint64_t output_bytes = 0;
};

struct JitRowCounts {
    uint64_t input = 0;
    uint64_t output = 0;
};

LoomRunLimits DefaultJitLimits() {
    return LoomRunLimits {
        8 * 1024 * 1024,
        MAX_INPUT_BYTES,
        1ULL << 20,
        128ULL * 1024 * 1024,
        128ULL * 1024 * 1024,
    };
}

struct JitBindData : TableFunctionData {
    shared_ptr<JitProgram> program;
    vector<LogicalType> input_types;
    vector<LogicalType> output_types;
    vector<LogicalType> physical_output_types;
    LoomRunLimits limits = DefaultJitLimits();
    bool whole_input = false;

    unique_ptr<FunctionData> Copy() const override {
        auto result = make_uniq<JitBindData>();
        result->program = program;
        result->input_types = input_types;
        result->output_types = output_types;
        result->physical_output_types = physical_output_types;
        result->limits = limits;
        result->whole_input = whole_input;
        return std::move(result);
    }

    bool Equals(const FunctionData &other_p) const override {
        auto &other = other_p.Cast<JitBindData>();
        return program == other.program && input_types == other.input_types && output_types == other.output_types &&
               physical_output_types == other.physical_output_types && limits.max_steps == other.limits.max_steps &&
               limits.max_input_bytes == other.limits.max_input_bytes &&
               limits.max_output_cells == other.limits.max_output_cells &&
               limits.max_output_bytes == other.limits.max_output_bytes &&
               limits.max_scratch_bytes == other.limits.max_scratch_bytes && whole_input == other.whole_input;
    }
};

struct OwnedCArray {
    ArrowArray array {};
    ArrowSchema schema {};
    ~OwnedCArray() {
        loom_l2s1_free_carray(&array, &schema);
    }
};

struct JitGlobalState : GlobalTableFunctionState {
    explicit JitGlobalState(const LoomRunLimits &limits)
        : remaining_steps(limits.max_steps), remaining_input_bytes(limits.max_input_bytes),
          remaining_output_cells(limits.max_output_cells), remaining_output_bytes(limits.max_output_bytes) {}

    std::mutex mutex;
    uint64_t remaining_steps;
    uint64_t remaining_input_bytes;
    uint64_t remaining_output_cells;
    uint64_t remaining_output_bytes;
    uint64_t published_input_rows = 0;
    uint64_t published_output_rows = 0;
    bool poisoned = false;
    vector<uint8_t> buffered_input;
    idx_t buffered_input_rows = 0;
    unique_ptr<OwnedCArray> final_result;
    idx_t final_result_offset = 0;
    bool final_finished = false;

    void CheckActive() {
        if (poisoned) {
            throw IOException("loom_jit[execution]: chunk session is poisoned");
        }
    }

    void ReserveInput(uint64_t bytes) {
        std::lock_guard<std::mutex> guard(mutex);
        CheckActive();
        if (bytes > remaining_input_bytes) {
            poisoned = true;
            throw OutOfRangeException(
                "loom_jit[resource_limit/input_bytes]: after %llu input rows and %llu output rows",
                published_input_rows, published_output_rows);
        }
        remaining_input_bytes -= bytes;
    }

    void ReserveUsage(const JitUsage &usage) {
        std::lock_guard<std::mutex> guard(mutex);
        CheckActive();
        if (usage.steps > remaining_steps || usage.output_cells > remaining_output_cells ||
            usage.output_bytes > remaining_output_bytes) {
            poisoned = true;
            if (usage.steps > remaining_steps) {
                throw OutOfRangeException("loom_jit[resource_limit/steps]: after %llu input rows and %llu output rows",
                                          published_input_rows, published_output_rows);
            }
            if (usage.output_cells > remaining_output_cells) {
                throw OutOfRangeException(
                    "loom_jit[resource_limit/output_cells]: after %llu input rows and %llu output rows",
                    published_input_rows, published_output_rows);
            }
            throw OutOfRangeException(
                "loom_jit[resource_limit/output_bytes]: after %llu input rows and %llu output rows",
                published_input_rows, published_output_rows);
        }
        remaining_steps -= usage.steps;
        remaining_output_cells -= usage.output_cells;
        remaining_output_bytes -= usage.output_bytes;
    }

    void AppendBufferedInput(const vector<uint8_t> &packed, idx_t rows) {
        std::lock_guard<std::mutex> guard(mutex);
        CheckActive();
        if (rows > std::numeric_limits<idx_t>::max() - buffered_input_rows ||
            packed.size() > buffered_input.max_size() - buffered_input.size()) {
            poisoned = true;
            throw OutOfRangeException("loom_jit[resource_limit/input_budget]: input size overflow");
        }
        buffered_input.insert(buffered_input.end(), packed.begin(), packed.end());
        buffered_input_rows += rows;
    }

    LoomRunLimits RemainingLimits(uint64_t input_bytes, uint64_t scratch_bytes) {
        std::lock_guard<std::mutex> guard(mutex);
        CheckActive();
        return LoomRunLimits {
            remaining_steps,
            input_bytes,
            remaining_output_cells,
            remaining_output_bytes,
            scratch_bytes,
        };
    }

    void PublishFinal(idx_t input_rows, idx_t output_rows) {
        std::lock_guard<std::mutex> guard(mutex);
        CheckActive();
        published_input_rows += input_rows;
        published_output_rows += output_rows;
    }

    void Publish(const JitUsage &reserved, const JitUsage &actual, idx_t input_rows, idx_t output_rows) {
        std::lock_guard<std::mutex> guard(mutex);
        CheckActive();
        if (actual.steps > reserved.steps || actual.output_cells > reserved.output_cells ||
            actual.output_bytes > reserved.output_bytes) {
            throw InternalException("loom_jit actual usage exceeded its reservation");
        }
        remaining_steps += reserved.steps - actual.steps;
        remaining_output_cells += reserved.output_cells - actual.output_cells;
        remaining_output_bytes += reserved.output_bytes - actual.output_bytes;
        published_input_rows += input_rows;
        published_output_rows += output_rows;
    }

    JitRowCounts PublishedRows() {
        std::lock_guard<std::mutex> guard(mutex);
        return JitRowCounts {published_input_rows, published_output_rows};
    }

    void Poison() {
        std::lock_guard<std::mutex> guard(mutex);
        poisoned = true;
    }
};

unique_ptr<FunctionData> JitBind(ClientContext &context, TableFunctionBindInput &input,
                                 vector<LogicalType> &return_types, vector<string> &names) {
    if (input.inputs.size() != 3 || input.inputs[1].IsNull() || input.inputs[2].IsNull() ||
        input.inputs[1].type().id() != LogicalTypeId::BLOB ||
        input.inputs[2].type().id() != LogicalTypeId::BLOB) {
        throw BinderException("__loom_jit requires normalized plan and output type BLOBs");
    }
    if (input.input_table_types.empty()) {
        throw BinderException("__loom_jit requires at least one input column");
    }
    for (auto &type : input.input_table_types) {
        if (type.id() != LogicalTypeId::INTEGER && type.id() != LogicalTypeId::BIGINT) {
            throw BinderException("__loom_jit requires fixed-width INTEGER or BIGINT input columns");
        }
    }

    vector<LogicalType> logical_output_types;
    auto descriptors = StringValue::Get(input.inputs[2]);
    idx_t start = 0;
    while (start <= descriptors.size()) {
        auto end = descriptors.find('\n', start);
        auto length = end == string::npos ? string::npos : end - start;
        auto name = descriptors.substr(start, length);
        if (name.empty()) {
            throw BinderException("loom_jit[schema]: empty output type descriptor");
        }
        logical_output_types.push_back(TransformStringToLogicalType(name, context));
        if (end == string::npos) {
            break;
        }
        start = end + 1;
    }

    auto data = make_uniq<JitBindData>();
    data->program = make_shared_ptr<JitProgram>();
    data->input_types = input.input_table_types;
    auto &limits = data->limits;
    uint64_t *fields[] = {&limits.max_steps, &limits.max_input_bytes, &limits.max_output_cells,
                          &limits.max_output_bytes, &limits.max_scratch_bytes};
    static_assert(std::size(fields) == std::size(JIT_LIMIT_NAMES));
    for (idx_t i = 0; i < std::size(fields); ++i) {
        auto entry = input.named_parameters.find(JIT_LIMIT_NAMES[i]);
        if (entry == input.named_parameters.end()) continue;
        if (entry->second.IsNull()) throw BinderException("__loom_jit requires a non-null %s", entry->first);
        *fields[i] = entry->second.GetValue<uint64_t>();
    }
    auto &plan = StringValue::Get(input.inputs[1]);
    data->program->handle = loom_l2s1_load(reinterpret_cast<const uint8_t *>(plan.data()), plan.size());
    if (!data->program->handle) {
        throw BinderException("loom_jit[plan]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
    }
    auto whole_input =
        loom_duckdb_jit_needs_finalization(reinterpret_cast<const uint8_t *>(plan.data()), plan.size());
    if (whole_input < 0) {
        throw BinderException("loom_jit[plan]: invalid normalized plan");
    }
    data->whole_input = whole_input == 1;

    ArrowSchema schema {};
    std::unique_ptr<ArrowSchema, ReleaseSchema> schema_guard(&schema);
    auto rc = loom_l2s1_export_schema(data->program->handle, &schema);
    if (rc != 0 || !schema.release) {
        throw BinderException("loom_jit[schema]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
    }
    if (schema.n_children <= 0 || !schema.children) {
        throw BinderException("loom_jit[schema]: empty result schema");
    }
    for (int64_t c = 0; c < schema.n_children; c++) {
        if (!schema.children[c]) {
            throw BinderException("loom_jit[schema]: missing result column");
        }
        LogicalType type;
        if (!ArrowFormatToLogicalType(*schema.children[c], type) ||
            (type.id() != LogicalTypeId::INTEGER && type.id() != LogicalTypeId::BIGINT)) {
            auto format = schema.children[c]->format;
            throw BinderException("loom_jit[schema]: unsupported Arrow format '%s'", format ? format : "");
        }
        data->physical_output_types.push_back(type);
        auto name = schema.children[c]->name;
        names.emplace_back(name ? name : "col" + std::to_string(c));
    }
    if (logical_output_types.size() != data->physical_output_types.size()) {
        throw BinderException("loom_jit[schema]: output type count mismatch");
    }
    for (idx_t c = 0; c < logical_output_types.size(); c++) {
        auto &logical = logical_output_types[c];
        auto &physical = data->physical_output_types[c];
        auto decimal = physical.id() == LogicalTypeId::BIGINT && logical.id() == LogicalTypeId::DECIMAL;
        auto date = physical.id() == LogicalTypeId::INTEGER && logical.id() == LogicalTypeId::DATE;
        if (logical != physical && !decimal && !date) {
            throw BinderException("loom_jit[schema]: unsupported output mapping %s -> %s",
                                  physical.ToString(), logical.ToString());
        }
        data->output_types.push_back(logical);
        return_types.push_back(logical);
    }
    return std::move(data);
}

unique_ptr<GlobalTableFunctionState> JitInitGlobal(ClientContext &, TableFunctionInitInput &input) {
    return make_uniq<JitGlobalState>(input.bind_data->Cast<JitBindData>().limits);
}

idx_t InputRowStride(const vector<LogicalType> &types) {
    idx_t stride = 0;
    for (auto &type : types) {
        switch (type.id()) {
        case LogicalTypeId::INTEGER: stride += sizeof(int32_t); break;
        case LogicalTypeId::BIGINT: stride += sizeof(int64_t); break;
        default: throw InternalException("loom_jit input type changed during execution");
        }
    }
    return stride;
}

vector<uint8_t> PackInput(DataChunk &input, const vector<LogicalType> &types) {
    vector<UnifiedVectorFormat> formats;
    formats.reserve(input.ColumnCount());
    for (idx_t c = 0; c < input.ColumnCount(); c++) {
        formats.emplace_back();
        input.data[c].ToUnifiedFormat(input.size(), formats.back());
    }
    auto stride = InputRowStride(types);
    vector<uint8_t> packed(input.size() * stride);
    for (idx_t row = 0; row < input.size(); row++) {
        idx_t at = row * stride;
        for (idx_t col = 0; col < input.ColumnCount(); col++) {
            auto &format = formats[col];
            auto source = format.sel->get_index(row);
            if (!format.validity.RowIsValid(source)) {
                throw InvalidInputException("loom_jit[bind_input]: nullable input is unsupported");
            }
            uint64_t value;
            idx_t width;
            if (types[col].id() == LogicalTypeId::INTEGER) {
                value = static_cast<uint32_t>(UnifiedVectorFormat::GetData<int32_t>(format)[source]);
                width = sizeof(int32_t);
            } else {
                value = static_cast<uint64_t>(UnifiedVectorFormat::GetData<int64_t>(format)[source]);
                width = sizeof(int64_t);
            }
            for (idx_t byte = 0; byte < width; byte++) {
                packed[at + byte] = static_cast<uint8_t>(value >> (byte * 8));
            }
            at += width;
        }
    }
    return packed;
}

void ValidateArrowResult(const OwnedCArray &result, const vector<LogicalType> &types, idx_t max_output_rows) {
    auto &array = result.array;
    auto &schema = result.schema;
    auto output_columns = types.size();
    if (!array.release || !schema.release || !schema.format || string(schema.format) != "+s" ||
        array.length < 0 || array.offset < 0 || array.null_count != 0 ||
        static_cast<uint64_t>(array.length) > max_output_rows || array.n_children != schema.n_children ||
        array.n_children != static_cast<int64_t>(output_columns) || !array.children || !schema.children ||
        array.n_buffers < 1 || !array.buffers) {
        throw InternalException("loom_jit returned an invalid Arrow struct result");
    }
    for (idx_t c = 0; c < output_columns; c++) {
        auto child = array.children[c];
        auto child_schema = schema.children[c];
        LogicalType type;
        const bool variable = types[c].id() == LogicalTypeId::VARCHAR || types[c].id() == LogicalTypeId::BLOB;
        if (!child || !child_schema || !child->release || !child_schema->release || !child_schema->format ||
            child->n_children != 0 || child_schema->n_children != 0 ||
            !ArrowFormatToLogicalType(*child_schema, type) || type != types[c] ||
            child->length < 0 || child->offset < 0 || child->offset > child->length ||
            child->null_count < -1 || child->null_count > child->length || child->n_buffers < (variable ? 3 : 2) ||
            !child->buffers) {
            throw InternalException("loom_jit returned an invalid Arrow child at column %llu", c);
        }
        if (array.offset > child->length - child->offset ||
            array.length > child->length - child->offset - array.offset ||
            (array.length > 0 && !child->buffers[1]) || (child->null_count > 0 && !child->buffers[0])) {
            throw InternalException("loom_jit returned an invalid Arrow child window at column %llu", c);
        }
        if (variable && array.length && !child->buffers[2]) {
            auto offsets = static_cast<const int32_t *>(child->buffers[1]) + child->offset + array.offset;
            if (offsets[array.length] != offsets[0]) {
                throw InternalException("loom_jit returned missing Arrow string data at column %llu", c);
            }
        }
    }
}

void ValidateResult(const OwnedCArray &result, const JitBindData &bind, idx_t input_rows) {
    ValidateArrowResult(result, bind.physical_output_types, bind.whole_input ? MaxValue<idx_t>(input_rows, 1) : input_rows);
}

unique_ptr<OwnedCArray> RunJit(const JitBindData &bind, JitGlobalState &global, const vector<uint8_t> &input,
                               const JitUsage &reserved, idx_t input_rows, JitUsage &usage) {
    static const uint8_t empty_input = 0;
    auto bytes = input.empty() ? &empty_input : input.data();
    const LoomRunLimits limits {
        reserved.steps,
        input.size(),
        reserved.output_cells,
        reserved.output_bytes,
        bind.limits.max_scratch_bytes,
    };
    auto result = make_uniq<OwnedCArray>();
    LoomBackend actual = LOOM_BACKEND_INTERP;
    auto rc = loom_l2s1_run_carray_backend_usage(bind.program->handle, nullptr, bytes, input.size(),
                                                 LOOM_BACKEND_JIT, &limits, &result->array, &result->schema,
                                                 &actual, &usage.steps, &usage.output_cells, &usage.output_bytes);
    if (rc != 0) {
        auto published = global.PublishedRows();
        throw IOException("loom_jit[execution]: after %llu input rows and %llu output rows: %s",
                          published.input, published.output, ErrorOrEmpty(loom_l2s1_last_error()));
    }
    if (actual != LOOM_BACKEND_JIT) {
        throw InternalException("loom_jit explicit backend returned a different executor");
    }
    ValidateResult(*result, bind, input_rows);
    return result;
}

unique_ptr<OwnedCArray> RunBufferedJit(const JitBindData &bind, JitGlobalState &global,
                                        const vector<uint8_t> &input, idx_t input_rows) {
    static const uint8_t empty_input = 0;
    auto bytes = input.empty() ? &empty_input : input.data();
    auto limits = global.RemainingLimits(input.size(), bind.limits.max_scratch_bytes);
    auto result = make_uniq<OwnedCArray>();
    LoomBackend actual = LOOM_BACKEND_INTERP;
    auto rc = loom_l2s1_run_carray_backend(bind.program->handle, nullptr, bytes, input.size(), LOOM_BACKEND_JIT,
                                           &limits, &result->array, &result->schema, &actual);
    if (rc != 0) {
        auto published = global.PublishedRows();
        throw IOException("loom_jit[execution]: after %llu input rows and %llu output rows: %s",
                          published.input, published.output, ErrorOrEmpty(loom_l2s1_last_error()));
    }
    if (actual != LOOM_BACKEND_JIT) {
        throw InternalException("loom_jit explicit backend returned a different executor");
    }
    ValidateResult(*result, bind, input_rows);
    return result;
}

unique_ptr<OwnedCArray> ReserveAndRun(const JitBindData &bind, JitGlobalState &global,
                                      const vector<uint8_t> &input, idx_t input_rows, JitUsage &reserved,
                                      JitUsage &actual) {
    static const uint8_t empty_input = 0;
    auto bytes = input.empty() ? &empty_input : input.data();
    auto rc = loom_l2s1_usage_upper(bind.program->handle, nullptr, bytes, input.size(), LOOM_BACKEND_JIT,
                                    &reserved.steps, &reserved.output_cells, &reserved.output_bytes);
    if (rc != 0) {
        throw IOException("loom_jit[preflight]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
    }
    global.ReserveUsage(reserved);
    return RunJit(bind, global, input, reserved, input_rows, actual);
}

void FillMappedVector(Vector &vec, const LogicalType &logical, const LogicalType &physical,
                      const ArrowArray *child, int64_t src_row, idx_t count) {
    if (logical == physical) {
        FillVector(vec, physical, child, src_row, count);
        return;
    }
    auto base = child->offset + src_row;
    auto validity = child->n_buffers > 0 ? static_cast<const uint8_t *>(child->buffers[0]) : nullptr;
    auto valid = [&](idx_t row) {
        if (!validity) {
            return true;
        }
        auto index = base + static_cast<int64_t>(row);
        return ((validity[index >> 3] >> (index & 7)) & 1) != 0;
    };
    auto &out_validity = FlatVector::Validity(vec);
    if (logical.id() == LogicalTypeId::DATE && physical.id() == LogicalTypeId::INTEGER) {
        auto source = static_cast<const int32_t *>(child->buffers[1]);
        auto target = FlatVector::GetData<date_t>(vec);
        for (idx_t row = 0; row < count; row++) {
            if (valid(row)) {
                target[row] = date_t(source[base + static_cast<int64_t>(row)]);
            } else {
                out_validity.SetInvalid(row);
            }
        }
        return;
    }
    if (logical.id() == LogicalTypeId::DECIMAL && physical.id() == LogicalTypeId::BIGINT) {
        auto source = static_cast<const int64_t *>(child->buffers[1]);
        for (idx_t row = 0; row < count; row++) {
            if (!valid(row)) {
                out_validity.SetInvalid(row);
                continue;
            }
            auto value = source[base + static_cast<int64_t>(row)];
            switch (logical.InternalType()) {
            case PhysicalType::INT16: FlatVector::GetData<int16_t>(vec)[row] = static_cast<int16_t>(value); break;
            case PhysicalType::INT32: FlatVector::GetData<int32_t>(vec)[row] = static_cast<int32_t>(value); break;
            case PhysicalType::INT64: FlatVector::GetData<int64_t>(vec)[row] = value; break;
            case PhysicalType::INT128: FlatVector::GetData<hugeint_t>(vec)[row] = hugeint_t(value); break;
            default: throw InternalException("loom_jit invalid DECIMAL physical type");
            }
        }
        return;
    }
    throw InternalException("loom_jit invalid output type mapping");
}

void EmitResult(const JitBindData &bind, const OwnedCArray &result, idx_t offset, idx_t count, DataChunk &output) {
    for (idx_t c = 0; c < output.ColumnCount(); c++) {
        FillMappedVector(output.data[c], bind.output_types[c], bind.physical_output_types[c],
                         result.array.children[c], result.array.offset + offset, count);
    }
    output.SetCardinality(count);
}

OperatorResultType JitExecute(ExecutionContext &, TableFunctionInput &data, DataChunk &input, DataChunk &output) {
    auto &bind = data.bind_data->Cast<JitBindData>();
    auto &global = data.global_state->Cast<JitGlobalState>();
    try {
        if (input.ColumnCount() != bind.input_types.size() || output.ColumnCount() != bind.output_types.size()) {
            throw InternalException("loom_jit schema changed during execution");
        }
        if (input.size() == 0) {
            output.SetCardinality(0);
            return OperatorResultType::NEED_MORE_INPUT;
        }
        auto stride = InputRowStride(bind.input_types);
        if (stride > std::numeric_limits<size_t>::max() / input.size()) {
            throw OutOfRangeException("loom_jit[resource_limit/input_budget]: input size overflow");
        }
        auto chunk_bytes = input.size() * stride;
        global.ReserveInput(chunk_bytes);
        auto packed = PackInput(input, bind.input_types);
        if (bind.whole_input) {
            global.AppendBufferedInput(packed, input.size());
            output.SetCardinality(0);
            return OperatorResultType::NEED_MORE_INPUT;
        }
        JitUsage reserved;
        JitUsage actual;
        auto result = ReserveAndRun(bind, global, packed, input.size(), reserved, actual);
        EmitResult(bind, *result, 0, result->array.length, output);
        global.Publish(reserved, actual, input.size(), output.size());
        return OperatorResultType::NEED_MORE_INPUT;
    } catch (...) {
        global.Poison();
        throw;
    }
}

OperatorFinalizeResultType JitFinalize(ExecutionContext &, TableFunctionInput &data, DataChunk &output) {
    auto &bind = data.bind_data->Cast<JitBindData>();
    auto &global = data.global_state->Cast<JitGlobalState>();
    if (!bind.whole_input || global.final_finished) {
        output.SetCardinality(0);
        return OperatorFinalizeResultType::FINISHED;
    }
    try {
        if (output.ColumnCount() != bind.output_types.size()) {
            throw InternalException("loom_jit schema changed during finalization");
        }
        if (!global.final_result) {
            global.final_result =
                RunBufferedJit(bind, global, global.buffered_input, global.buffered_input_rows);
        }
        auto &result = *global.final_result;
        auto remaining = static_cast<idx_t>(result.array.length) - global.final_result_offset;
        auto count = MinValue<idx_t>(remaining, STANDARD_VECTOR_SIZE);
        EmitResult(bind, result, global.final_result_offset, count, output);
        global.final_result_offset += count;
        if (global.final_result_offset < static_cast<idx_t>(result.array.length)) {
            return OperatorFinalizeResultType::HAVE_MORE_OUTPUT;
        }
        global.PublishFinal(global.buffered_input_rows, result.array.length);
        global.final_finished = true;
        return OperatorFinalizeResultType::FINISHED;
    } catch (...) {
        global.Poison();
        throw;
    }
}

// Direct host for a canonical anonymous-input or virtual L2S1 plan. The SQL provider
// above normalizes DuckDB plans. Here the supplied bytes go straight to Rust.
constexpr const char *RUN_LIMIT_NAMES[] = {
    "max_steps", "max_input_bytes", "max_output_cells", "max_output_bytes", "max_scratch_bytes",
};
constexpr idx_t RUN_PLAN_LIMIT = 64 * 1024;

struct RunBindData : TableFunctionData {
    shared_ptr<JitProgram> program;
    shared_ptr<LoomDatasetBinding> dataset;
    string plan_path, input_path;
    bool has_input = false;
    bool stream = false;
    LoomStreamOptions options {64 * 1024, 1 << 20, MAX_INPUT_BYTES, 0};
    vector<uint8_t> plan;
    vector<LogicalType> types;
    LoomRunLimits limits = DefaultJitLimits();

    unique_ptr<FunctionData> Copy() const override {
        return make_uniq<RunBindData>(*this);
    }

    bool Equals(const FunctionData &other_p) const override {
        // Only copies of this binding share the immutable handle or pins.
        const auto &other = other_p.Cast<RunBindData>();
        return program == other.program && dataset == other.dataset;
    }
};

struct RunState : GlobalTableFunctionState {
    OwnedCArray result;
    idx_t offset = 0;
};

unique_ptr<FileHandle> OpenRunFile(ClientContext &context, const string &path, const char *kind) {
    // Use the calling connection's filesystem so the external access and
    // allowed-path checks apply on every execution, including prepared SQL.
    if (path.empty() || path.find('\0') != string::npos || path.find("://") != string::npos ||
        FileSystem::IsRemoteFile(path) || FileSystem::HasGlob(path)) {
        throw InvalidInputException("loom_run[%s] requires a local regular file", kind);
    }
    auto &fs = FileSystem::GetFileSystem(context);
    if (!fs.FileExists(path)) throw IOException("loom_run[%s] requires an existing regular file", kind);
    auto file = fs.OpenFile(path, FileFlags::FILE_FLAGS_READ);
    if (file->GetType() != FileType::FILE_TYPE_REGULAR) {
        throw IOException("loom_run[%s] requires a local regular file", kind);
    }
    return file;
}

vector<uint8_t> ReadRunFile(ClientContext &context, const string &path, idx_t limit, const char *kind) {
    auto file = OpenRunFile(context, path, kind);
    auto size = file->GetFileSize();
    if (size > limit) throw IOException("loom_run[%s] exceeds byte budget of %llu", kind, limit);
    vector<uint8_t> bytes(size);
    if (size) file->Read(bytes.data(), size, 0);
    if (file->GetFileSize() != size) throw IOException("loom_run[%s] size changed during read", kind);
    return bytes;
}

// The connection owns access to the file. Rust decides when and how many
// bytes to request and does all framing, admission, checksums and execution.
struct DatasetFile {
    ClientContext &context;
    unique_ptr<FileHandle> file;
    const idx_t size;
    idx_t offset = 0;
    std::exception_ptr failure;
    LoomDatasetSource source;

    DatasetFile(ClientContext &context, const RunBindData &bind)
        : context(context), file(OpenRunFile(context, bind.plan_path, "dataset")), size(file->GetFileSize()),
          source {Read, this, bind.limits, bind.stream ? &bind.options : nullptr, nullptr, 0} {}

    static intptr_t Read(void *opaque, uint8_t *dest, uintptr_t capacity) noexcept {
        auto &reader = *static_cast<DatasetFile *>(opaque);
        try {
            if (reader.context.IsInterrupted()) throw InterruptException();
            auto count = MinValue<idx_t>(capacity, reader.size - reader.offset);
            if (count) reader.file->Read(dest, count, reader.offset);
            reader.offset += count;
            return static_cast<intptr_t>(count);
        } catch (...) {
            // Never let a C++ exception cross the Rust callback boundary.
            reader.failure = std::current_exception();
            return -1;
        }
    }

    void Check(int32_t rc) {
        if (failure) std::rethrow_exception(failure);
        if (rc != LOOM_L2S1_OK) {
            throw IOException("loom_run[dataset]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
        }
        if (file->GetFileSize() != size) throw IOException("loom_run[dataset] size changed during read");
    }
};

using RunStream = std::unique_ptr<LoomL2S1StreamHandle, decltype(&loom_l2s1_stream_close)>;

RunStream OpenRunStream(const RunBindData &bind) {
    LoomL2S1StreamHandle *handle = nullptr;
    auto rc = loom_l2s1_stream_open(bind.program->handle, nullptr, &bind.limits, &bind.options,
                                    LOOM_BACKEND_JIT, &handle);
    if (rc != LOOM_L2S1_OK) {
        throw BinderException("loom_run[stream/preflight]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
    }
    return RunStream(handle, &loom_l2s1_stream_close);
}

void StreamRunFile(ClientContext &context, const RunBindData &bind, OwnedCArray &result) {
    auto stream = OpenRunStream(bind);
    auto file = OpenRunFile(context, bind.input_path, "input");
    auto size = file->GetFileSize();
    if (size > bind.limits.max_input_bytes) {
        throw IOException("loom_run[input] exceeds byte budget of %llu", bind.limits.max_input_bytes);
    }
    // Open validates chunk_bytes and disables windows. Any unexpected event
    // during push must abort the session before DuckDB can publish a result.
    auto reject = [](void *, const LoomStreamEvent *) -> int32_t { return LOOM_L2S1_RUN_ERROR; };
    vector<uint8_t> bytes(MinValue<idx_t>(bind.options.chunk_bytes, size));
    for (idx_t offset = 0; offset < size;) {
        if (context.IsInterrupted()) throw InterruptException();
        auto count = MinValue<idx_t>(bytes.size(), size - offset);
        file->Read(bytes.data(), count, offset);
        if (loom_l2s1_stream_push(stream.get(), bytes.data(), count, reject, nullptr) != LOOM_L2S1_OK) {
            throw IOException("loom_run[stream/push]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
        }
        offset += count;
    }
    if (file->GetFileSize() != size) throw IOException("loom_run[input] size changed during read");
    // Finish consumes the token on every return path. Earlier errors close it via RAII.
    if (loom_l2s1_stream_finish_carray(stream.release(), &result.array, &result.schema) != LOOM_L2S1_OK) {
        throw IOException("loom_run[stream/finish]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
    }
}

unique_ptr<FunctionData> RunBind(ClientContext &context, TableFunctionBindInput &input,
                                 vector<LogicalType> &return_types, vector<string> &names) {
    if (input.inputs[0].IsNull() || (input.inputs.size() == 2 && input.inputs[1].IsNull())) {
        throw BinderException("loom_run requires non-null paths");
    }
    auto data = make_uniq<RunBindData>();
    data->plan_path = StringValue::Get(input.inputs[0]);
    data->has_input = input.inputs.size() == 2;
    if (StringUtil::EndsWith(data->plan_path, ".loom.tar")) {
        if (data->has_input) throw BinderException("loom_run dataset already supplies its input");
        data->dataset = make_shared_ptr<LoomDatasetBinding>();
    }
    if (data->has_input) data->input_path = StringValue::Get(input.inputs[1]);
    auto &limits = data->limits;
    uint64_t *fields[] = {&limits.max_steps, &limits.max_input_bytes, &limits.max_output_cells,
                          &limits.max_output_bytes, &limits.max_scratch_bytes};
    for (idx_t i = 0; i < sizeof(fields) / sizeof(fields[0]); ++i) {
        auto entry = input.named_parameters.find(RUN_LIMIT_NAMES[i]);
        if (entry == input.named_parameters.end()) continue;
        if (entry->second.IsNull()) throw BinderException("loom_run requires a non-null %s", entry->first);
        *fields[i] = entry->second.GetValue<uint64_t>();
    }
    auto stream = input.named_parameters.find("stream");
    if (stream != input.named_parameters.end()) {
        if (stream->second.IsNull()) throw BinderException("loom_run requires a non-null stream");
        data->stream = stream->second.GetValue<bool>();
    }
    if (data->stream && !data->has_input && !data->dataset) {
        throw BinderException("loom_run streaming requires an input path");
    }
    auto stream_option = [&](const char *name, uint64_t &value) {
        auto entry = input.named_parameters.find(name);
        if (entry == input.named_parameters.end()) return;
        if (!data->stream) throw BinderException("loom_run %s requires stream := true", name);
        if (entry->second.IsNull()) throw BinderException("loom_run requires a non-null %s", name);
        value = entry->second.GetValue<uint64_t>();
    };
    stream_option("chunk_bytes", data->options.chunk_bytes);
    stream_option("max_record_bytes", data->options.max_record_bytes);
    data->options.max_input_bytes = limits.max_input_bytes;
    ArrowSchema schema {};
    std::unique_ptr<ArrowSchema, ReleaseSchema> guard(&schema);
    if (data->dataset) {
        DatasetFile reader(context, *data);
        reader.Check(loom_l2s1_dataset_schema(&reader.source, data->dataset.get(), &schema));
    } else {
        data->plan = ReadRunFile(context, data->plan_path, RUN_PLAN_LIMIT, "plan");
        data->program = make_shared_ptr<JitProgram>();
        auto &handle = data->program->handle;
        handle = loom_l2s1_load(data->plan.data(), data->plan.size());
        if (!handle) throw BinderException("loom_run[plan]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
        if (data->stream) {
            // Preflight without opening the input. Each execution gets a fresh session.
            OpenRunStream(*data);
        } else if (data->has_input) {
            uint64_t ceiling = 0;
            if (loom_l2s1_preflight_buffer(handle, &ceiling) != LOOM_L2S1_OK) {
                throw BinderException("loom_run[preflight]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
            }
            limits.max_input_bytes = MinValue<uint64_t>(limits.max_input_bytes, ceiling);
        } else if (loom_l2s1_preflight(handle, nullptr, LOOM_BACKEND_JIT, nullptr) != LOOM_L2S1_OK) {
            throw BinderException("loom_run[preflight]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
        }
        if (loom_l2s1_export_schema(handle, &schema) != LOOM_L2S1_OK) {
            throw BinderException("loom_run[schema]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
        }
    }
    if (!schema.release || schema.n_children <= 0 || !schema.children) {
        throw BinderException("loom_run requires a nonempty Arrow schema");
    }
    for (int64_t c = 0; c < schema.n_children; ++c) {
        const auto child = schema.children[c];
        LogicalType type;
        if (!child || !child->name || child->n_children != 0 || !ArrowFormatToLogicalType(*child, type)) {
            throw BinderException("loom_run unsupported Arrow field %lld", c);
        }
        return_types.push_back(type);
        names.emplace_back(child->name);
    }
    data->types = return_types;
    return std::move(data);
}

unique_ptr<GlobalTableFunctionState> RunInit(ClientContext &context, TableFunctionInitInput &input) {
    const auto &bind = input.bind_data->Cast<RunBindData>();
    if (!bind.dataset && ReadRunFile(context, bind.plan_path, RUN_PLAN_LIMIT, "plan") != bind.plan) {
        throw IOException("loom_run plan changed after binding");
    }
    auto state = make_uniq<RunState>();
    auto &result = state->result;
    if (bind.dataset) {
        DatasetFile reader(context, bind);
        reader.Check(loom_l2s1_dataset_run_carray(&reader.source, bind.dataset.get(), &result.array, &result.schema));
    } else if (bind.stream) {
        StreamRunFile(context, bind, result);
    } else {
        vector<uint8_t> bytes;
        const uint8_t *buffer = nullptr;
        if (bind.has_input) {
            bytes = ReadRunFile(context, bind.input_path, bind.limits.max_input_bytes, "input");
            // A non-null zero-length slice distinguishes an empty file from no grant.
            static const uint8_t empty = 0;
            buffer = bytes.empty() ? &empty : bytes.data();
        }
        LoomBackend actual = LOOM_BACKEND_AUTO;
        auto rc = loom_l2s1_run_carray_backend(bind.program->handle, nullptr, buffer,
                                               bytes.size(), LOOM_BACKEND_JIT, &bind.limits, &result.array, &result.schema,
                                               &actual);
        if (rc != LOOM_L2S1_OK) throw IOException("loom_run[execute]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
        if (actual != LOOM_BACKEND_JIT) throw InternalException("loom_run expected L2S1 JIT");
    }
    ValidateArrowResult(result, bind.types, bind.limits.max_output_cells / bind.types.size());
    return std::move(state);
}

void RunScan(ClientContext &, TableFunctionInput &input, DataChunk &output) {
    const auto &bind = input.bind_data->Cast<RunBindData>();
    auto &state = input.global_state->Cast<RunState>();
    const auto &array = state.result.array;
    auto count = MinValue<idx_t>(STANDARD_VECTOR_SIZE, static_cast<idx_t>(array.length) - state.offset);
    if (count) {
        for (idx_t c = 0; c < bind.types.size(); ++c) {
            FillVector(output.data[c], bind.types[c], array.children[c], array.offset + state.offset, count);
        }
    }
    state.offset += count;
    output.SetCardinality(count);
}

// Row-window plans publish independent chunks. Aggregate, Sort and Fetch plans
// retain input until finalization and publish only after complete JIT validation.
// Neither path retries through native SQL after an execution failure.

bool PreflightFallsBack(const uint8_t *plan_bytes, uintptr_t plan_len) {
    JitProgram probe;
    probe.handle = loom_l2s1_load(plan_bytes, plan_len);
    if (!probe.handle) {
        throw BinderException("loom_jit[preflight]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
    }
    LoomL2S1SupportResult support {};
    auto rc = loom_l2s1_support(probe.handle, nullptr, LOOM_BACKEND_JIT, &support);
    if (rc == LOOM_L2S1_OK) {
        if (support.status != LOOM_L2S1_SUPPORT_SUPPORTED || support.backend != LOOM_BACKEND_JIT) {
            throw InternalException("loom_jit preflight selected a different executor");
        }
        return false;
    }
    if (rc == LOOM_L2S1_RUN_ERROR && support.status == LOOM_L2S1_SUPPORT_UNSUPPORTED &&
        support.limitation != LOOM_L2S1_SUPPORT_NONE) {
        return true;
    }
    throw BinderException("loom_jit[preflight]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
}

} // namespace

unique_ptr<TableRef> TryBindLoomJit(ClientContext &context, TableFunctionBindInput &input,
                                    const uint8_t *plan_bytes, uintptr_t plan_len, const char *native_sql) {
    auto delegate = [&]() {
        for (auto name : JIT_LIMIT_NAMES) {
            if (input.named_parameters.find(name) != input.named_parameters.end()) {
                throw BinderException("loom_jit[unsupported]: native DuckDB cannot enforce %s", name);
            }
        }
        return BindLoomSelect(context, input, native_sql);
    };
    LoomSqlResult prepared {};
    auto rc = loom_duckdb_jit_prepare(plan_bytes, plan_len, &prepared);
    std::unique_ptr<uint8_t, FreePlanBytes> bytes(prepared.bytes, FreePlanBytes {prepared.len});
    std::unique_ptr<char, decltype(&loom_free_cstr)> text(prepared.text, &loom_free_cstr);
    if (rc == 1) {
        return delegate();
    }
    if (rc != 0 || !bytes || !prepared.len || !text) {
        throw BinderException("loom_jit[prepare]: %s", text ? text.get() : "normalization failed");
    }
    LoomSqlResult output_types {};
    auto output_rc = loom_duckdb_jit_output_types(plan_bytes, plan_len, &output_types);
    std::unique_ptr<char, decltype(&loom_free_cstr)> output_text(output_types.text, &loom_free_cstr);
    if (output_rc == 1) {
        return delegate();
    }
    if (output_rc != 0 || !output_text) {
        throw BinderException("loom_jit[prepare]: unable to map original output types");
    }
    auto output_descriptors = string(output_text.get());
    if (PreflightFallsBack(bytes.get(), prepared.len)) {
        return delegate();
    }

    Parser parser(context.GetParserOptions());
    parser.ParseQuery(text.get());
    if (parser.statements.size() != 1 || parser.statements[0]->type != StatementType::SELECT_STATEMENT) {
        throw BinderException("loom_jit[prepare]: input SQL is not one SELECT");
    }
    auto statement = unique_ptr_cast<SQLStatement, SelectStatement>(std::move(parser.statements[0]));
    auto subquery = make_uniq<SubqueryExpression>();
    subquery->subquery = std::move(statement);
    subquery->subquery_type = SubqueryType::SCALAR;

    vector<unique_ptr<ParsedExpression>> children;
    children.push_back(std::move(subquery));
    children.push_back(make_uniq<ConstantExpression>(Value::BLOB(bytes.get(), prepared.len)));
    children.push_back(make_uniq<ConstantExpression>(Value::BLOB(
        reinterpret_cast<const uint8_t *>(output_descriptors.data()), output_descriptors.size())));
    for (auto name : JIT_LIMIT_NAMES) {
        auto limit = input.named_parameters.find(name);
        if (limit == input.named_parameters.end()) {
            continue;
        }
        auto key = make_uniq<ColumnRefExpression>(name);
        auto value = make_uniq<ConstantExpression>(limit->second);
        children.push_back(make_uniq<ComparisonExpression>(ExpressionType::COMPARE_EQUAL, std::move(key),
                                                           std::move(value)));
    }
    auto ref = make_uniq<TableFunctionRef>();
    ref->function = make_uniq<FunctionExpression>("system", "main", "__loom_jit", std::move(children));
    return std::move(ref);
}

void RegisterLoomJitLimitParameters(TableFunction &function) {
    for (auto name : JIT_LIMIT_NAMES) {
        function.named_parameters[name] = LogicalType::UBIGINT;
    }
}

void RegisterLoomExecutionProvider(ExtensionLoader &loader) {
    TableFunctionSet runs("loom_run");
    TableFunction run("loom_run", {LogicalType::VARCHAR}, RunScan, RunBind, RunInit);
    for (const auto name : RUN_LIMIT_NAMES) run.named_parameters[name] = LogicalType::UBIGINT;
    run.named_parameters["stream"] = LogicalType::BOOLEAN;
    run.named_parameters["chunk_bytes"] = LogicalType::UBIGINT;
    run.named_parameters["max_record_bytes"] = LogicalType::UBIGINT;
    run.to_string = [](TableFunctionToStringInput &input) {
        InsertionOrderPreservingMap<string> result;
        auto stream = input.bind_data && input.bind_data->Cast<RunBindData>().stream;
        result["Function"] = stream ? "LOOM_RUN (L2S1_JIT STREAM)" : "LOOM_RUN (L2S1_JIT)";
        return result;
    };
    runs.AddFunction(run);
    run.arguments.emplace_back(LogicalType::VARCHAR);
    runs.AddFunction(run);
    loader.RegisterFunction(runs);

    TableFunction jit("__loom_jit", {LogicalType::TABLE, LogicalType::BLOB, LogicalType::BLOB}, nullptr,
                      JitBind, JitInitGlobal);
    RegisterLoomJitLimitParameters(jit);
    jit.in_out_function = JitExecute;
    jit.in_out_function_final = JitFinalize;
    jit.projection_pushdown = false;
    jit.filter_pushdown = false;
    jit.filter_prune = false;
    jit.to_string = [](TableFunctionToStringInput &) {
        InsertionOrderPreservingMap<string> result;
        result["Function"] = "L2S1_JIT";
        return result;
    };
    loader.RegisterFunction(jit);
}

} // namespace duckdb
