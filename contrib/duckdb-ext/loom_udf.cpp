// loom_apply and loom_apply_jit are aliases for the LOOM_L2S1_JIT scalar backend.
// File I/O and ExtendedExpression normalization stay outside vector execution.
#include "duckdb.hpp"
#include "loom_udf_sql.hpp"
#include <algorithm>
#include <cstring>
extern "C" {
#include "loom_duckdb.h"
}
using namespace duckdb;

namespace {
#ifdef LOOM_UDF_JIT
class LoomUdfJit {
public:
    explicit LoomUdfJit(const string &bytes)
        : handle(loom_udf_jit_load(reinterpret_cast<const uint8_t *>(bytes.data()), bytes.size())) {
        if (!handle) {
            throw BinderException("loom_apply[LOOM_L2S1_JIT] rejected IR: expected a Substrait 0.110.0 BIGINT ExtendedExpression");
        }
    }
    LoomUdfJit(const string &bytes, idx_t arity, uint8_t float_bits)
        : handle(loom_udf_sql_load(reinterpret_cast<const uint8_t *>(bytes.data()), bytes.size(), arity, float_bits)) {
        if (!handle) {
            throw BinderException("USING LOOM rejected expression: expected up to 16 input-dependent numeric operations");
        }
    }
    void run_packed(const vector<int64_t> &words, vector<int64_t> &output) const {
        auto status = loom_udf_sql_run(handle, words.data(), words.size(), output.data(), output.size());
        if (status == 1) throw OutOfRangeException("USING LOOM BIGINT overflow");
        if (status == 3) throw OutOfRangeException("USING LOOM non-finite input or result");
        if (status != 0) throw IOException("USING LOOM L2S1 execution failed");
    }
    ~LoomUdfJit() {
        loom_udf_jit_close(handle);
    }

    int32_t run(const int64_t *src, int64_t *dst, idx_t count) const {
        return loom_udf_jit_run(handle, src, dst, count);
    }

private:
    LoomUdfJitHandle *handle;
};

struct PlanCache : ClientContextState {
    mutex lock;
    unordered_map<string, shared_ptr<const LoomUdfJit>> entries;
};

shared_ptr<const LoomUdfJit> LoadPlan(ClientContext &context, const string &path) {
    if (path.empty() || path.find('\0') != string::npos || FileSystem::IsRemoteFile(path)) {
        throw BinderException("loom_apply requires a local IR file");
    }
    // Check DuckDB's file access policy on every bind, including cache hits.
    auto file = FileSystem::GetFileSystem(context).OpenFile(path, FileFlags::FILE_FLAGS_READ);
    if (file->GetType() != FileType::FILE_TYPE_REGULAR) {
        throw BinderException("loom_apply requires a regular IR file");
    }
    const auto size = file->GetFileSize();
    if (!size || size > LOOM_UDF_MAX_BYTES) {
        throw BinderException("loom_apply invalid IR size");
    }
    string bytes(size, '\0');
    file->Read(bytes.data(), size, 0);

    auto cache = context.registered_state->GetOrCreate<PlanCache>("loom.substrait.l2s1-jit");
    lock_guard<mutex> guard(cache->lock);
    // Exact protobuf bytes distinguish edits at the same path and share copies.
    auto hit = cache->entries.find(bytes);
    if (hit != cache->entries.end()) {
        return hit->second;
    }
    auto plan = make_shared_ptr<const LoomUdfJit>(bytes);
    if (cache->entries.size() >= 32) {
        cache->entries.clear();
    }
    cache->entries.emplace(std::move(bytes), plan);
    return plan;
}

void Apply(const LoomUdfJit &plan, Vector &input, Vector &result, idx_t count) {
    auto run = [&](const int64_t *src, int64_t *dst, idx_t n) {
        auto status = plan.run(src, dst, n);
        if (status == 1) {
            throw OutOfRangeException("loom_apply[LOOM_L2S1_JIT] BIGINT overflow");
        }
        if (status != 0) {
            throw IOException("loom_apply[LOOM_L2S1_JIT] L2S1 execution failed");
        }
    };
    if (input.GetVectorType() == VectorType::CONSTANT_VECTOR) {
        result.SetVectorType(VectorType::CONSTANT_VECTOR);
        const bool is_null = ConstantVector::IsNull(input);
        ConstantVector::SetNull(result, is_null);
        if (!is_null) {
            run(ConstantVector::GetData<int64_t>(input), ConstantVector::GetData<int64_t>(result), 1);
        }
        return;
    }
    if (input.GetVectorType() != VectorType::FLAT_VECTOR) {
        // Materialize only selected rows. An unselected value may overflow.
        Vector flat(input);
        flat.Flatten(count);
        Apply(plan, flat, result, count);
        return;
    }
    result.SetVectorType(VectorType::FLAT_VECTOR);
    auto src = FlatVector::GetData<int64_t>(input);
    auto dst = FlatVector::GetData<int64_t>(result);
    const auto &validity = FlatVector::Validity(input);
    FlatVector::Validity(result).Initialize(validity);
    if (validity.AllValid()) {
        run(src, dst, count);
        return;
    }
    // Never evaluate undefined data underneath a NULL, even for intermediate overflow.
    for (idx_t i = 0; i < count;) {
        while (i < count && !validity.RowIsValid(i)) ++i;
        auto start = i;
        while (i < count && validity.RowIsValid(i)) ++i;
        if (i != start) run(src + start, dst + start, i - start);
    }
}

// Pack only fully valid selected rows. Each DuckDB column has its own
// selection vector, including repeated constants and dictionary vectors.
template <class T>
void ApplyNumeric(const LoomUdfJit &plan, DataChunk &args, Vector &result) {
    const auto arity = args.ColumnCount();
    const bool constant = args.AllConstant();
    const auto count = constant ? 1 : args.size();
    vector<UnifiedVectorFormat> columns(arity);
    for (idx_t j = 0; j < arity; ++j) args.data[j].ToUnifiedFormat(args.size(), columns[j]);
    vector<int64_t> words;
    vector<idx_t> selected;
    words.reserve(count * arity);
    selected.reserve(count);
    result.SetVectorType(VectorType::FLAT_VECTOR);
    auto &valid = FlatVector::Validity(result);
    valid.SetAllValid(count);
    for (idx_t i = 0; i < count; ++i) {
        const auto start = words.size();
        for (const auto &col : columns) {
            const auto row = col.sel->get_index(i);
            if (!col.validity.RowIsValid(row)) {
                words.resize(start);
                valid.SetInvalid(i);
                break;
            }
            const T v = col.GetData<T>()[row];
            int64_t word;
            if constexpr (sizeof(T) == 4) {
                uint32_t bits;
                std::memcpy(&bits, &v, sizeof(bits));
                word = bits;
            } else {
                std::memcpy(&word, &v, sizeof(word));
            }
            words.push_back(word);
        }
        if (words.size() > start) selected.push_back(i);
    }
    if (!selected.empty()) {
        vector<int64_t> output(selected.size());
        plan.run_packed(words, output);
        auto dst = FlatVector::GetData<T>(result);
        for (idx_t i = 0; i < selected.size(); ++i) {
            if constexpr (sizeof(T) == 4) {
                uint32_t bits = static_cast<uint32_t>(output[i]);
                std::memcpy(dst + selected[i], &bits, sizeof(bits));
            } else {
                std::memcpy(dst + selected[i], &output[i], sizeof(T));
            }
        }
    }
    if (constant) result.SetVectorType(VectorType::CONSTANT_VECTOR);
}

unique_ptr<FunctionData> BindApply(ClientContext &context, ScalarFunction &fn,
                                   vector<unique_ptr<Expression>> &args) {
    if (!args[0]->IsFoldable()) {
        throw BinderException("loom_apply requires a constant IR path");
    }
    auto path = ExpressionExecutor::EvaluateScalar(context, *args[0]);
    if (path.IsNull()) {
        throw BinderException("loom_apply requires a non-null IR path");
    }
    auto plan = LoadPlan(context, path.GetValue<string>());
    fn.SetFunctionCallback([plan](DataChunk &args, ExpressionState &, Vector &out) {
        Apply(*plan, args.data[1], out, args.size());
    });
    return nullptr;
}
#else
unique_ptr<FunctionData> BindApplyUnavailable(ClientContext &, ScalarFunction &,
                                              vector<unique_ptr<Expression>> &) {
    throw BinderException("backend_unavailable: LOOM_L2S1_JIT is required; rebuild with LOOM_UDF_JIT=ON");
}
#endif
} // namespace

LoomBatch BindLoomBatch(ClientContext &context, const string &path) {
#ifdef LOOM_UDF_JIT
    auto plan = LoadPlan(context, path);
    return [plan](Vector &input, Vector &output, idx_t count) {
        Apply(*plan, input, output, count);
    };
#else
    (void)context;
    (void)path;
    throw BinderException("backend_unavailable: LOOM_L2S1_JIT is required; rebuild with LOOM_UDF_JIT=ON");
#endif
}

LoomSqlBatch BindLoomExpression(const string &expression, idx_t arity, const LogicalType &type) {
#ifdef LOOM_UDF_JIT
    const uint8_t bits = type == LogicalType::FLOAT ? 32 : type == LogicalType::DOUBLE ? 64 : 0;
    auto plan = make_shared_ptr<const LoomUdfJit>(expression, arity, bits);
    return [plan, bits, arity](DataChunk &args, Vector &output) {
        if (args.size() == 0) return;
        if (bits == 32) return ApplyNumeric<float>(*plan, args, output);
        if (bits == 64) return ApplyNumeric<double>(*plan, args, output);
        if (arity == 1) return Apply(*plan, args.data[0], output, args.size());
        ApplyNumeric<int64_t>(*plan, args, output);
    };
#else
    (void)expression;
    (void)arity;
    (void)type;
    throw BinderException("backend_unavailable: USING LOOM requires LOOM_UDF_JIT=ON");
#endif
}

#ifdef LOOM_UDF_JIT
void RegisterLoomTensors(ExtensionLoader &loader);
#endif
void RegisterLoomUdf(ExtensionLoader &loader) {
#ifdef LOOM_UDF_JIT
    RegisterLoomTensors(loader);
#endif
    RegisterLoomSqlUdf(loader);
#ifdef LOOM_UDF_JIT
    const bind_scalar_function_t bind = BindApply;
#else
    const bind_scalar_function_t bind = BindApplyUnavailable;
#endif
    auto register_apply = [&](const char *name) {
        ScalarFunction apply(name, {LogicalType::VARCHAR, LogicalTypeId::BIGINT}, LogicalTypeId::BIGINT,
                             [](DataChunk &, ExpressionState &, Vector &) {
                                 throw InternalException("unbound loom_apply");
                             }, bind);
        apply.SetFallible();
        loader.RegisterFunction(apply);
    };
    register_apply("loom_apply");
    register_apply("loom_apply_jit");

#ifdef LOOM_UDF_BENCHMARK
    auto checked_multiply = [](int64_t x, int64_t y) {
        int64_t result;
        if (__builtin_mul_overflow(x, y, &result)) {
            throw OutOfRangeException("loom_native BIGINT overflow");
        }
        return result;
    };
    auto checked_add = [](int64_t x, int64_t y) {
        int64_t result;
        if (__builtin_add_overflow(x, y, &result)) {
            throw OutOfRangeException("loom_native BIGINT overflow");
        }
        return result;
    };
    // Host-native controls exist only in explicit benchmark builds.
    ScalarFunction twice("loom_native_double", {LogicalTypeId::BIGINT}, LogicalTypeId::BIGINT,
                         [checked_multiply](DataChunk &args, ExpressionState &, Vector &out) {
        UnaryExecutor::Execute<int64_t, int64_t>(args.data[0], out, args.size(),
            [checked_multiply](int64_t x) { return checked_multiply(x, 2); });
    });
    twice.SetFallible();
    loader.RegisterFunction(twice);
    ScalarFunction clip("loom_native_clip", {LogicalTypeId::BIGINT}, LogicalTypeId::BIGINT,
                        [checked_multiply, checked_add](DataChunk &args, ExpressionState &, Vector &out) {
        UnaryExecutor::Execute<int64_t, int64_t>(args.data[0], out, args.size(),
            [checked_multiply, checked_add](int64_t x) {
                auto y = checked_add(checked_multiply(x, 3), 7);
                return std::clamp<int64_t>(y, 0, 100);
            });
    });
    clip.SetFallible();
    loader.RegisterFunction(clip);
#endif
}
