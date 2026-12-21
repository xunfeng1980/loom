#ifdef LOOM_UDF_JIT
// Only vector marshalling lives here. Shape, arithmetic and budgets belong to Loom.
#include "duckdb.hpp"
#include "duckdb/main/extension/extension_loader.hpp"
#include <cstring>
extern "C" {
#include "loom_duckdb.h"
}
using namespace duckdb;
namespace {
struct Tensor {
    LoomTensor *handle;
    Tensor(const string &name, bool scalar)
        : handle(loom_tensor_open(reinterpret_cast<const uint8_t *>(name.data()), name.size(), scalar)) {
        if (!handle) throw InvalidInputException("Loom rejected tensor projection %s", name);
    }
    ~Tensor() { loom_tensor_close(handle); }
    Tensor(const Tensor &) = delete;
};

struct ListInput {
    UnifiedVectorFormat rows;
    Vector &child;
    idx_t size;
    ListInput(Vector &arg, idx_t count)
        : child(ListVector::GetEntry(arg)), size(ListVector::GetListSize(arg)) {
        arg.ToUnifiedFormat(count, rows);
        child.Flatten(size);
    }
    const double *Get(idx_t i, idx_t &length) {
        auto row = rows.sel->get_index(i);
        if (!rows.validity.RowIsValid(row)) throw InvalidInputException("Loom tensor requires non-null lists");
        auto entry = rows.GetData<list_entry_t>()[row];
        length = entry.length;
        if (!length || length > 131072 || entry.offset > size || length > size-entry.offset)
            throw InvalidInputException("invalid Loom tensor length");
        auto &mask = FlatVector::Validity(child);
        if (!mask.AllValid()) {
            for (idx_t j=0; j<length; ++j) {
                if (!mask.RowIsValid(entry.offset+j)) throw InvalidInputException("NULL tensor element");
            }
        }
        return FlatVector::GetData<double>(child) + entry.offset;
    }
};

void Run(const Tensor &plan, bool scalar, DataChunk &args, Vector &out) {
    if (!args.size()) return;
    const auto constant = args.AllConstant();
    const auto count = constant ? 1 : args.size();
    ListInput a(args.data[0], args.size()), b(args.data[1], args.size());
    out.SetVectorType(VectorType::FLAT_VECTOR);
    FlatVector::Validity(out).SetAllValid(count);
    vector<double> scratch(scalar ? 1 : 4096);
    idx_t used = 0;
    for (idx_t i=0; i<count; ++i) {
        idx_t na, nb;
        auto x = a.Get(i, na);
        auto y = b.Get(i, nb);
        auto n = loom_tensor_run(plan.handle, x, na, y, nb, scratch.data(), scratch.size());
        if (n == -1) throw InvalidInputException("invalid Loom tensor shape");
        if (n == -2) throw InvalidInputException("Loom tensor JIT failed or invalid numeric input");
        if (n <= 0) throw InvalidInputException("Loom tensor execution denied");
        if (scalar) {
            FlatVector::GetData<double>(out)[i] = scratch[0];
        } else {
            ListVector::Reserve(out, used+n);
            auto &child = ListVector::GetEntry(out);
            std::memcpy(FlatVector::GetData<double>(child)+used,scratch.data(),n*sizeof(double));
            ListVector::GetData(out)[i] = list_entry_t(used,n);
            used += n;
            ListVector::SetListSize(out, used);
        }
    }
    if (!scalar) FlatVector::Validity(ListVector::GetEntry(out)).SetAllValid(used);
    if (constant) out.SetVectorType(VectorType::CONSTANT_VECTOR);
}
} // namespace

void RegisterLoomTensors(ExtensionLoader &loader) {
    auto list = LogicalType::LIST(LogicalType::DOUBLE);
    auto add = [&](const string &name, bool scalar) {
        auto plan = make_shared_ptr<Tensor>(name, scalar);
        ScalarFunction f(name, {list,list}, scalar ? LogicalType::DOUBLE : list,
            [plan,scalar](DataChunk &args,ExpressionState &,Vector &out){ Run(*plan,scalar,args,out); });
        f.null_handling = FunctionNullHandling::SPECIAL_HANDLING;
        f.SetFallible();
        loader.RegisterFunction(f);
    };
    add("loom_matvec",false);
    add("loom_conv",true);
    add("loom_rms",false);
    add("loom_swiglu",false);
    add("loom_rope",false);
    add("loom_attention",false);
    add("loom_delta",false);
}
#endif
