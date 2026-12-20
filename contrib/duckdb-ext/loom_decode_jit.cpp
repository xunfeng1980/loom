#include "loom_decode_jit.hpp"
#include "../jit/loom_orc.hpp"
extern "C" {
#include "loom.h"
}

namespace {
using namespace llvm;

// Translate the verified stack expression once. Byte offsets are compile-time
// constants, including for multi-read expressions and unaligned inputs.
Value *EmitRow(IRBuilder<> &b, const LoomDecodeOp *ops, Value *src, Value *previous,
               BasicBlock *overflow, uint64_t &width) {
    std::vector<Value *> stack;
    for (unsigned i = 0; i < LOOM_DECODE_MAX_OPS && ops[i] != LoomDecodeEnd; ++i) {
        const auto op = ops[i];
        switch (op) {
        case LoomReadI8:
        case LoomReadU8:
        case LoomReadI16LE:
        case LoomReadI32LE: {
            unsigned size = op == LoomReadI32LE ? 4 : op == LoomReadI16LE ? 2 : 1;
            auto ptr = b.CreateGEP(b.getInt8Ty(), src, b.getInt64(width));
            auto raw = b.CreateAlignedLoad(b.getIntNTy(size * 8), ptr, Align(1));
            stack.push_back(b.CreateIntCast(raw, b.getInt32Ty(), op != LoomReadU8));
            width += size;
            break;
        }
        case LoomPrevious:
            if (!previous) throw std::runtime_error("missing previous value");
            stack.push_back(previous);
            break;
        case LoomAddI32:
        case LoomSubI32:
        case LoomXorI32: {
            if (stack.size() < 2) throw std::runtime_error("invalid operand stack");
            auto rhs = stack.back();
            stack.pop_back();
            auto lhs = stack.back();
            if (op == LoomXorI32) {
                stack.back() = b.CreateXor(lhs, rhs);
                break;
            }
            auto id = op == LoomAddI32 ? Intrinsic::sadd_with_overflow : Intrinsic::ssub_with_overflow;
            auto pair = b.CreateBinaryIntrinsic(id, lhs, rhs);
            auto ok = BasicBlock::Create(b.getContext(), "ok", overflow->getParent());
            b.CreateCondBr(b.CreateExtractValue(pair, 1), overflow, ok);
            b.SetInsertPoint(ok);
            stack.back() = b.CreateExtractValue(pair, 0);
            break;
        }
        default:
            throw std::runtime_error("unknown stream operation");
        }
    }
    if (stack.size() != 1 || !width) throw std::runtime_error("invalid stream program");
    return stack[0];
}

void EmitKernel(Module &module, const LoomDecodeProgram &program, uint64_t &head, uint64_t &stride) {
    if (!module.getDataLayout().isLittleEndian()) throw std::runtime_error("little-endian host required");
    auto &ctx = module.getContext();
    IRBuilder<> b(ctx);
    auto ptr = b.getPtrTy();
    auto i32 = b.getInt32Ty();
    auto i64 = b.getInt64Ty();
    auto type = FunctionType::get(i32, {ptr, ptr, i64, i32, i32}, false);
    auto fn = Function::Create(type, Function::ExternalLinkage, "loom_decode_rows", module);
    auto src = fn->getArg(0), dst = fn->getArg(1), count = fn->getArg(2);
    auto entry = BasicBlock::Create(ctx, "entry", fn);
    auto first = BasicBlock::Create(ctx, "first", fn);
    auto loop = BasicBlock::Create(ctx, "loop", fn);
    auto done = BasicBlock::Create(ctx, "done", fn);
    auto overflow = BasicBlock::Create(ctx, "overflow", fn);
    b.SetInsertPoint(entry);
    b.CreateCondBr(b.CreateICmpNE(fn->getArg(4), b.getInt32(0)), first, loop);
    b.SetInsertPoint(first);
    auto seed = EmitRow(b, program.first, src, nullptr, overflow, head);
    b.CreateStore(seed, dst);
    auto tail = b.CreateGEP(b.getInt8Ty(), src, b.getInt64(head));
    auto seeded = b.GetInsertBlock();
    b.CreateCondBr(b.CreateICmpEQ(count, b.getInt64(1)), done, loop);

    b.SetInsertPoint(loop);
    auto row = b.CreatePHI(i64, 3);
    auto cursor = b.CreatePHI(ptr, 3);
    auto previous = b.CreatePHI(i32, 3);
    row->addIncoming(b.getInt64(0), entry);
    cursor->addIncoming(src, entry);
    previous->addIncoming(fn->getArg(3), entry);
    row->addIncoming(b.getInt64(1), seeded);
    cursor->addIncoming(tail, seeded);
    previous->addIncoming(seed, seeded);
    auto value = EmitRow(b, program.next, cursor, previous, overflow, stride);
    b.CreateStore(value, b.CreateGEP(i32, dst, row));
    auto next = b.CreateAdd(row, b.getInt64(1));
    auto rest = b.CreateGEP(b.getInt8Ty(), cursor, b.getInt64(stride));
    row->addIncoming(next, b.GetInsertBlock());
    cursor->addIncoming(rest, b.GetInsertBlock());
    previous->addIncoming(value, b.GetInsertBlock());
    b.CreateCondBr(b.CreateICmpEQ(next, count), done, loop);
    b.SetInsertPoint(done);
    b.CreateRet(b.getInt32(0));
    b.SetInsertPoint(overflow);
    b.CreateRet(b.getInt32(1));
}
} // namespace

LoomDecodeJit::LoomDecodeJit(const LoomDecodeProgram &program, std::vector<uint8_t> input)
    : bytes(std::move(input)), rows(program.rows) {
    entry = loom_orc::Compile<Entry>(engine, "loom_decode_rows", [&](llvm::Module &module) {
        EmitKernel(module, program, head, stride);
        // Check codegen's independent width calculation against the pinned buffer.
        if (!rows || head > bytes.size() || (bytes.size() - head) % stride ||
            (bytes.size() - head) / stride != rows - 1) {
            throw std::runtime_error("stream width mismatch");
        }
    });
}

LoomDecodeJit::~LoomDecodeJit() = default;

bool LoomDecodeJit::Read(uint64_t row, uint64_t count, int32_t previous, int32_t *output) const {
    if (!count || row >= rows || count > rows - row) throw std::runtime_error("invalid stream window");
    auto offset = row ? head + (row - 1) * stride : 0;
    return entry(bytes.data() + offset, output, count, previous, row == 0) == 0;
}
