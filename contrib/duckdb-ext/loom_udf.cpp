// The Rust verifier emits a bounded, topologically ordered vector program.
// No IR decoding, file I/O or foreign-function calls in the execution loop.
#include "duckdb.hpp"
#include <algorithm>
extern "C" {
#include "loom.h"
}

using namespace duckdb;

namespace {
using Plan = vector<LoomUdfStep>;

struct PlanCache : ClientContextState {
    mutex lock;
    unordered_map<string, shared_ptr<const Plan>> entries;
};

shared_ptr<const Plan> LoadPlan(ClientContext &context, const string &path) {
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

    auto cache = context.registered_state->GetOrCreate<PlanCache>("loom.udf.i64.v1");
    lock_guard<mutex> guard(cache->lock);
    // Exact canonical bytes distinguish edits at the same path and share copies.
    auto hit = cache->entries.find(bytes);
    if (hit != cache->entries.end()) {
        return hit->second;
    }
    LoomUdfStep steps[LOOM_UDF_MAX_OPS];
    int32_t n = loom_udf_compile(reinterpret_cast<const uint8_t *>(bytes.data()), size, steps);
    if (n < 0 || n > LOOM_UDF_MAX_OPS) {
        throw BinderException("loom_apply rejected IR: expected verified loom.udf.i64.v1");
    }
    auto plan = make_shared_ptr<Plan>(steps, steps + n);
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
        if (!last) tmp.emplace_back(LogicalType::BIGINT);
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
} // namespace

void RegisterLoomUdf(ExtensionLoader &loader) {
    ScalarFunction apply("loom_apply", {LogicalType::VARCHAR, LogicalType::BIGINT}, LogicalType::BIGINT,
                         [](DataChunk &, ExpressionState &, Vector &) {
                             throw InternalException("unbound loom_apply");
                         }, BindApply);
    apply.SetFallible();
    loader.RegisterFunction(apply);

#ifdef LOOM_UDF_BENCHMARK
    // Handwritten, fused C++ UDFs. Same DuckDB executor and overflow semantics.
    ScalarFunction twice("loom_native_double", {LogicalType::BIGINT}, LogicalType::BIGINT,
                         [](DataChunk &args, ExpressionState &, Vector &out) {
        UnaryExecutor::Execute<int64_t, int64_t>(args.data[0], out, args.size(),
            [](int64_t x) { return Calculate<LoomUdfMul>(x, 2); });
    });
    twice.SetFallible();
    loader.RegisterFunction(twice);
    ScalarFunction clip("loom_native_clip", {LogicalType::BIGINT}, LogicalType::BIGINT,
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
