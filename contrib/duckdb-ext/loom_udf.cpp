// The Rust verifier emits a bounded, topologically ordered vector program.
// No IR decoding, file I/O or foreign-function calls in the execution loop.
#include "duckdb.hpp"
#include "loom_service.hpp"
#include <algorithm>
#include <type_traits>
extern "C" {
#include "loom.h"
}
#ifdef LOOM_UDF_JIT
#include "loom_udf_jit.hpp"
#endif

using namespace duckdb;

namespace {
using Plan = vector<LoomUdfStep>;

template <class T>
struct PlanCache : ClientContextState {
    mutex lock;
    unordered_map<string, shared_ptr<const T>> entries;
};

template <class T>
shared_ptr<const T> LoadPlan(ClientContext &context, const string &path) {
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

    const char *key = std::is_same_v<T, Plan> ? "loom.udf.i64.v1" : "loom.udf.i64.v1.jit";
    auto cache = context.registered_state->GetOrCreate<PlanCache<T>>(key);
    lock_guard<mutex> guard(cache->lock);
    // Exact canonical bytes distinguish edits at the same path and share copies.
    auto hit = cache->entries.find(bytes);
    if (hit != cache->entries.end()) {
        return hit->second;
    }
    LoomUdfStep steps[LOOM_UDF_MAX_OPS];
    int32_t n = loom_udf_compile(reinterpret_cast<const uint8_t *>(bytes.data()), size, steps);
    if (n < 0 || n > LOOM_UDF_MAX_OPS) {
        throw BinderException("loom_apply rejected IR: expected loom.udf.i64.v1 or a supported Substrait BIGINT expression");
    }
    auto plan = make_shared_ptr<T>(steps, steps + n);
    if (cache->entries.size() >= 32) {
        cache->entries.clear();
    }
    cache->entries.emplace(std::move(bytes), plan);
    return plan;
}

template <LoomUdfOp OP>
inline int64_t Calculate(int64_t x, int64_t y) {
    int64_t result;
    if constexpr (OP == LoomUdfMin) {
        return std::min(x, y);
    } else if constexpr (OP == LoomUdfMax) {
        return std::max(x, y);
    } else if constexpr (OP == LoomUdfMul) {
        if (!__builtin_mul_overflow(x, y, &result)) return result;
    } else if constexpr (OP == LoomUdfAdd) {
        if (!__builtin_add_overflow(x, y, &result)) return result;
    } else {
        if (!__builtin_sub_overflow(x, y, &result)) return result;
    }
    throw OutOfRangeException("loom_apply BIGINT overflow");
}

template <LoomUdfOp OP>
void ExecuteStep(const LoomUdfStep &step, Vector &input, vector<Vector> &tmp, Vector &out, idx_t count) {
    auto slot = [&](int32_t index) -> Vector & { return index == 0 ? input : tmp[index - 1]; };
    const auto k = step.immediate;
    if (step.right == -1) {
        UnaryExecutor::Execute<int64_t, int64_t>(slot(step.left), out, count,
            [k](int64_t x) { return Calculate<OP>(x, k); });
    } else if (step.left == -1) {
        UnaryExecutor::Execute<int64_t, int64_t>(slot(step.right), out, count,
            [k](int64_t x) { return Calculate<OP>(k, x); });
    } else {
        BinaryExecutor::Execute<int64_t, int64_t, int64_t>(slot(step.left), slot(step.right), out, count,
            [](int64_t x, int64_t y) { return Calculate<OP>(x, y); });
    }
}

void Apply(const Plan &plan, Vector &input, Vector &result, idx_t count) {
    if (plan.empty()) {
        result.Reference(input);
        return;
    }
    vector<Vector> tmp;
    tmp.reserve(plan.size() - 1);
    for (idx_t i = 0; i < plan.size(); i++) {
        const auto &step = plan[i];
        const bool last = i + 1 == plan.size();
        if (!last) tmp.emplace_back(LogicalTypeId::BIGINT);
        auto &out = last ? result : tmp.back();
        switch (step.op) {
        case LoomUdfAdd: ExecuteStep<LoomUdfAdd>(step, input, tmp, out, count); break;
        case LoomUdfSub: ExecuteStep<LoomUdfSub>(step, input, tmp, out, count); break;
        case LoomUdfMul: ExecuteStep<LoomUdfMul>(step, input, tmp, out, count); break;
        case LoomUdfMin: ExecuteStep<LoomUdfMin>(step, input, tmp, out, count); break;
        case LoomUdfMax: ExecuteStep<LoomUdfMax>(step, input, tmp, out, count); break;
        }
    }
}

#ifdef LOOM_UDF_JIT
void Apply(const LoomUdfJit &plan, Vector &input, Vector &result, idx_t count) {
    auto run = [&](const int64_t *src, int64_t *dst, idx_t n) {
        if (plan.entry(src, dst, n)) {
            throw OutOfRangeException("loom_apply_jit BIGINT overflow");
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
#endif

template <class T>
unique_ptr<FunctionData> BindApply(ClientContext &context, ScalarFunction &fn,
                                   vector<unique_ptr<Expression>> &args) {
    if (!args[0]->IsFoldable()) {
        throw BinderException("loom_apply requires a constant IR path");
    }
    auto path = ExpressionExecutor::EvaluateScalar(context, *args[0]);
    if (path.IsNull()) {
        throw BinderException("loom_apply requires a non-null IR path");
    }
    auto plan = LoadPlan<T>(context, path.GetValue<string>());
    fn.SetFunctionCallback([plan](DataChunk &args, ExpressionState &, Vector &out) {
        Apply(*plan, args.data[1], out, args.size());
    });
    return nullptr;
}
} // namespace

LoomBatch BindLoomBatch(ClientContext &context, const string &path) {
#ifdef LOOM_UDF_JIT
    auto plan = LoadPlan<LoomUdfJit>(context, path);
#else
    auto plan = LoadPlan<Plan>(context, path);
#endif
    return [plan](Vector &input, Vector &output, idx_t count) {
        Apply(*plan, input, output, count);
    };
}

void RegisterLoomUdf(ExtensionLoader &loader) {
    auto register_apply = [&](const char *name, bind_scalar_function_t bind) {
        ScalarFunction apply(name, {LogicalType::VARCHAR, LogicalTypeId::BIGINT}, LogicalTypeId::BIGINT,
                             [](DataChunk &, ExpressionState &, Vector &) {
                                 throw InternalException("unbound loom_apply");
                             }, bind);
        apply.SetFallible();
        loader.RegisterFunction(apply);
    };
    register_apply("loom_apply", BindApply<Plan>);
#ifdef LOOM_UDF_JIT
    register_apply("loom_apply_jit", BindApply<LoomUdfJit>);
#endif

#ifdef LOOM_UDF_BENCHMARK
    // Handwritten, fused C++ UDFs. Same DuckDB executor and overflow semantics.
    ScalarFunction twice("loom_native_double", {LogicalTypeId::BIGINT}, LogicalTypeId::BIGINT,
                         [](DataChunk &args, ExpressionState &, Vector &out) {
        UnaryExecutor::Execute<int64_t, int64_t>(args.data[0], out, args.size(),
            [](int64_t x) { return Calculate<LoomUdfMul>(x, 2); });
    });
    twice.SetFallible();
    loader.RegisterFunction(twice);
    ScalarFunction clip("loom_native_clip", {LogicalTypeId::BIGINT}, LogicalTypeId::BIGINT,
                        [](DataChunk &args, ExpressionState &, Vector &out) {
        UnaryExecutor::Execute<int64_t, int64_t>(args.data[0], out, args.size(), [](int64_t x) {
            auto y = Calculate<LoomUdfAdd>(Calculate<LoomUdfMul>(x, 3), 7);
            return std::clamp<int64_t>(y, 0, 100);
        });
    });
    clip.SetFallible();
    loader.RegisterFunction(clip);
#endif
}
