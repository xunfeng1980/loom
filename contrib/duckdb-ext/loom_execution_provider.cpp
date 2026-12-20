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
#include "loom.h"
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
};

string ErrorOrEmpty(const char *text) {
    return text ? string(text) : string();
}

struct JitProgram {
    LoomL2S1Handle *handle = nullptr;
    ~JitProgram() {
        loom_l2s1_close(handle);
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
        0,
    };
}

struct JitBindData : TableFunctionData {
    shared_ptr<JitProgram> program;
    vector<LogicalType> input_types;
    vector<LogicalType> output_types;
    LoomRunLimits limits = DefaultJitLimits();
    bool whole_input = false;

    unique_ptr<FunctionData> Copy() const override {
        auto result = make_uniq<JitBindData>();
        result->program = program;
        result->input_types = input_types;
        result->output_types = output_types;
        result->limits = limits;
        result->whole_input = whole_input;
        return std::move(result);
    }

    bool Equals(const FunctionData &other_p) const override {
        auto &other = other_p.Cast<JitBindData>();
        return program == other.program && input_types == other.input_types && output_types == other.output_types &&
               limits.max_steps == other.limits.max_steps && limits.max_input_bytes == other.limits.max_input_bytes &&
               limits.max_output_cells == other.limits.max_output_cells &&
               limits.max_output_bytes == other.limits.max_output_bytes && whole_input == other.whole_input;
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

    LoomRunLimits RemainingLimits(uint64_t input_bytes) {
        std::lock_guard<std::mutex> guard(mutex);
        CheckActive();
        return LoomRunLimits {
            remaining_steps,
            input_bytes,
            remaining_output_cells,
            remaining_output_bytes,
            0,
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

unique_ptr<FunctionData> JitBind(ClientContext &, TableFunctionBindInput &input,
                                 vector<LogicalType> &return_types, vector<string> &names) {
    if (input.inputs.size() != 2 || input.inputs[1].IsNull() ||
        input.inputs[1].type().id() != LogicalTypeId::BLOB) {
        throw BinderException("__loom_jit requires a non-null normalized plan BLOB");
    }
    if (input.input_table_types.empty()) {
        throw BinderException("__loom_jit requires at least one input column");
    }
    for (auto &type : input.input_table_types) {
        if (type.id() != LogicalTypeId::INTEGER) {
            throw BinderException("__loom_jit requires INTEGER input columns");
        }
    }

    auto data = make_uniq<JitBindData>();
    data->program = make_shared_ptr<JitProgram>();
    data->input_types = input.input_table_types;
    for (idx_t i = 0; i < 4; i++) {
        auto entry = input.named_parameters.find(JIT_LIMIT_NAMES[i]);
        if (entry == input.named_parameters.end()) {
            continue;
        }
        if (entry->second.IsNull()) {
            throw BinderException("__loom_jit requires a non-null %s", JIT_LIMIT_NAMES[i]);
        }
        auto value = entry->second.GetValue<uint64_t>();
        switch (i) {
        case 0: data->limits.max_steps = value; break;
        case 1: data->limits.max_input_bytes = value; break;
        case 2: data->limits.max_output_cells = value; break;
        case 3: data->limits.max_output_bytes = value; break;
        default: throw InternalException("invalid JIT limit");
        }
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
        return_types.push_back(type);
        data->output_types.push_back(type);
        auto name = schema.children[c]->name;
        names.emplace_back(name ? name : "col" + std::to_string(c));
    }
    return std::move(data);
}

unique_ptr<GlobalTableFunctionState> JitInitGlobal(ClientContext &, TableFunctionInitInput &input) {
    return make_uniq<JitGlobalState>(input.bind_data->Cast<JitBindData>().limits);
}

vector<uint8_t> PackInput(DataChunk &input) {
    vector<UnifiedVectorFormat> formats;
    formats.reserve(input.ColumnCount());
    for (idx_t c = 0; c < input.ColumnCount(); c++) {
        formats.emplace_back();
        input.data[c].ToUnifiedFormat(input.size(), formats.back());
    }
    vector<uint8_t> packed(input.size() * input.ColumnCount() * sizeof(int32_t));
    for (idx_t row = 0; row < input.size(); row++) {
        for (idx_t col = 0; col < input.ColumnCount(); col++) {
            auto &format = formats[col];
            auto source = format.sel->get_index(row);
            if (!format.validity.RowIsValid(source)) {
                throw InvalidInputException("loom_jit[bind_input]: nullable input is unsupported");
            }
            auto value = static_cast<uint32_t>(UnifiedVectorFormat::GetData<int32_t>(format)[source]);
            auto at = (row * input.ColumnCount() + col) * sizeof(int32_t);
            packed[at] = static_cast<uint8_t>(value);
            packed[at + 1] = static_cast<uint8_t>(value >> 8);
            packed[at + 2] = static_cast<uint8_t>(value >> 16);
            packed[at + 3] = static_cast<uint8_t>(value >> 24);
        }
    }
    return packed;
}

void ValidateResult(const OwnedCArray &result, const JitBindData &bind, idx_t input_rows) {
    auto &array = result.array;
    auto &schema = result.schema;
    auto output_columns = bind.output_types.size();
    auto max_output_rows = bind.whole_input ? MaxValue<idx_t>(input_rows, 1) : input_rows;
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
        auto format = bind.output_types[c].id() == LogicalTypeId::INTEGER ? "i" : "l";
        if (!child || !child_schema || !child->release || !child_schema->release || !child_schema->format ||
            string(child_schema->format) != format || child->n_children != 0 || child_schema->n_children != 0 ||
            child->length < 0 || child->offset < 0 || child->offset > child->length ||
            child->null_count < -1 || child->null_count > child->length || child->n_buffers < 2 ||
            !child->buffers) {
            throw InternalException("loom_jit returned an invalid Arrow child at column %llu", c);
        }
        if (array.offset > child->length - child->offset ||
            array.length > child->length - child->offset - array.offset ||
            (array.length > 0 && !child->buffers[1]) || (child->null_count > 0 && !child->buffers[0])) {
            throw InternalException("loom_jit returned an invalid Arrow child window at column %llu", c);
        }
    }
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
        0,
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
    auto limits = global.RemainingLimits(input.size());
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

void EmitResult(const JitBindData &bind, const OwnedCArray &result, idx_t offset, idx_t count, DataChunk &output) {
    for (idx_t c = 0; c < output.ColumnCount(); c++) {
        FillVector(output.data[c], bind.output_types[c], result.array.children[c], result.array.offset + offset,
                   count);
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
        if (input.ColumnCount() > std::numeric_limits<size_t>::max() / (input.size() * sizeof(int32_t))) {
            throw OutOfRangeException("loom_jit[resource_limit/input_budget]: input size overflow");
        }
        auto chunk_bytes = input.size() * input.ColumnCount() * sizeof(int32_t);
        global.ReserveInput(chunk_bytes);
        auto packed = PackInput(input);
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

// Row-window plans publish independent chunks. Aggregate, Sort and Fetch plans
// retain input until finalization and publish only after complete JIT validation.
// Neither path retries through native SQL after an execution failure.

bool PreflightFallsBack(const uint8_t *plan_bytes, uintptr_t plan_len) {
    JitProgram probe;
    probe.handle = loom_l2s1_load(plan_bytes, plan_len);
    if (!probe.handle) {
        throw BinderException("loom_jit[preflight]: %s", ErrorOrEmpty(loom_l2s1_last_error()));
    }
    LoomBackend selected = LOOM_BACKEND_AUTO;
    auto rc = loom_l2s1_preflight(probe.handle, nullptr, LOOM_BACKEND_JIT, &selected);
    if (rc == 0) {
        if (selected != LOOM_BACKEND_JIT) {
            throw InternalException("loom_jit preflight selected a different executor");
        }
        return false;
    }
    auto message = ErrorOrEmpty(loom_l2s1_last_error());
    if (rc == LOOM_L2S1_RUN_ERROR && message.rfind("execute/backend_unavailable: ", 0) == 0) {
        return true;
    }
    throw BinderException("loom_jit[preflight]: %s", message);
}

} // namespace

unique_ptr<TableRef> TryBindLoomJit(ClientContext &context, TableFunctionBindInput &input,
                                    const uint8_t *plan_bytes, uintptr_t plan_len, const char *native_sql) {
    LoomSqlResult prepared {};
    auto rc = loom_duckdb_jit_prepare(plan_bytes, plan_len, &prepared);
    std::unique_ptr<uint8_t, FreePlanBytes> bytes(prepared.bytes, FreePlanBytes {prepared.len});
    std::unique_ptr<char, decltype(&loom_free_cstr)> text(prepared.text, &loom_free_cstr);
    if (rc == 1) {
        return BindLoomSelect(context, input, native_sql);
    }
    if (rc != 0 || !bytes || !prepared.len || !text) {
        throw BinderException("loom_jit[prepare]: %s", text ? text.get() : "normalization failed");
    }
    if (PreflightFallsBack(bytes.get(), prepared.len)) {
        return BindLoomSelect(context, input, native_sql);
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
    TableFunction jit("__loom_jit", {LogicalType::TABLE, LogicalType::BLOB}, nullptr, JitBind, JitInitGlobal);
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
