#include "loom_udf_jit.hpp"
extern "C" {
#include "loom.h"
}

#include "loom_orc.hpp"

namespace {
using namespace llvm;

// Only the five verified opcodes, signed literals and SSA indices reach LLVM.
// The artifact supplies no LLVM text, addresses, external symbols or loop bounds.
void EmitKernel(Module &module, const LoomUdfStep *begin, const LoomUdfStep *end) {
    auto &ctx = module.getContext();
    IRBuilder<> b(ctx);
    auto i64 = b.getInt64Ty();
    auto type = FunctionType::get(b.getInt32Ty(), {b.getPtrTy(), b.getPtrTy(), i64}, false);
    auto fn = Function::Create(type, Function::ExternalLinkage, "loom_udf", module);
    auto entry = BasicBlock::Create(ctx, "entry", fn);
    auto loop = BasicBlock::Create(ctx, "loop", fn);
    auto done = BasicBlock::Create(ctx, "done", fn);
    auto overflow = BasicBlock::Create(ctx, "overflow", fn);
    auto count = fn->getArg(2);
    b.SetInsertPoint(entry);
    b.CreateCondBr(b.CreateICmpEQ(count, b.getInt64(0)), done, loop);
    b.SetInsertPoint(loop);
    auto row = b.CreatePHI(i64, 2);
    row->addIncoming(b.getInt64(0), entry);
    Value *slots[LOOM_UDF_MAX_OPS + 1];
    slots[0] = b.CreateLoad(i64, b.CreateGEP(i64, fn->getArg(0), row));
    int used = 1;
    for (auto step = begin; step != end; ++step) {
        if (used > LOOM_UDF_MAX_OPS) {
            throw std::runtime_error("oversized Loom scalar plan");
        }
        auto operand = [&](int index) -> Value * {
            if (index < -1 || index >= used) {
                throw std::runtime_error("invalid Loom scalar operand");
            }
            return index == -1 ? b.getInt64(step->immediate) : slots[index];
        };
        auto lhs = operand(step->left);
        auto rhs = operand(step->right);
        Intrinsic::ID op;
        switch (step->op) {
        case LoomUdfAdd: op = Intrinsic::sadd_with_overflow; break;
        case LoomUdfSub: op = Intrinsic::ssub_with_overflow; break;
        case LoomUdfMul: op = Intrinsic::smul_with_overflow; break;
        case LoomUdfMin: op = Intrinsic::smin; break;
        case LoomUdfMax: op = Intrinsic::smax; break;
        default: throw std::runtime_error("unknown Loom scalar operation");
        }
        auto value = b.CreateBinaryIntrinsic(op, lhs, rhs);
        if (op == Intrinsic::smin || op == Intrinsic::smax) {
            slots[used++] = value;
        } else {
            // A later clamp must never hide an overflowing intermediate.
            auto next = BasicBlock::Create(ctx, "ok", fn);
            b.CreateCondBr(b.CreateExtractValue(value, 1), overflow, next);
            b.SetInsertPoint(next);
            slots[used++] = b.CreateExtractValue(value, 0);
        }
    }
    b.CreateStore(slots[used - 1], b.CreateGEP(i64, fn->getArg(1), row));
    auto next = b.CreateAdd(row, b.getInt64(1));
    row->addIncoming(next, b.GetInsertBlock());
    b.CreateCondBr(b.CreateICmpEQ(next, count), done, loop);
    b.SetInsertPoint(done);
    b.CreateRet(b.getInt32(0));
    b.SetInsertPoint(overflow);
    b.CreateRet(b.getInt32(1));
}
} // namespace

LoomUdfJit::LoomUdfJit(const LoomUdfStep *begin, const LoomUdfStep *end) {
    entry = loom_orc::Compile<Entry>(engine, "loom_udf", [&](llvm::Module &module) {
        EmitKernel(module, begin, end);
    });
}

LoomUdfJit::~LoomUdfJit() = default;
