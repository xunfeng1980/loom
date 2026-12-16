#pragma once

#include <llvm/Config/llvm-config.h>
#include <llvm/ExecutionEngine/Orc/LLJIT.h>
#include <llvm/IR/IRBuilder.h>
#include <llvm/IR/Verifier.h>
#include <llvm/Support/TargetSelect.h>
#include <stdexcept>

namespace loom_orc {

inline void InitializeTarget() {
    static const bool failed = llvm::InitializeNativeTarget() || llvm::InitializeNativeTargetAsmPrinter();
    if (failed) {
        throw std::runtime_error("Loom JIT could not initialize the native target");
    }
}

// Only internal emitters can supply LLVM code or a symbol name.
template <typename Entry, typename Emitter>
Entry Compile(std::unique_ptr<llvm::orc::LLJIT> &engine, const char *name, Emitter emit) {
    InitializeTarget();
    auto jit = llvm::orc::LLJITBuilder()
                   .setPlatformSetUp(llvm::orc::setUpInactivePlatform)
                   .setLinkProcessSymbolsByDefault(false)
                   .create();
    if (!jit) {
        throw std::runtime_error(llvm::toString(jit.takeError()));
    }
    engine = std::move(*jit);
    auto ctx = std::make_unique<llvm::LLVMContext>();
    auto module = std::make_unique<llvm::Module>(name, *ctx);
    module->setDataLayout(engine->getDataLayout());
#if LLVM_VERSION_MAJOR >= 21
    module->setTargetTriple(engine->getTargetTriple());
#else
    module->setTargetTriple(engine->getTargetTriple().str());
#endif
    emit(*module);
    if (llvm::verifyModule(*module)) {
        throw std::runtime_error("Loom JIT generated an invalid LLVM module");
    }
    if (auto err = engine->addIRModule(llvm::orc::ThreadSafeModule(std::move(module), std::move(ctx)))) {
        throw std::runtime_error(llvm::toString(std::move(err)));
    }
    auto symbol = engine->lookup(name);
    if (!symbol) {
        throw std::runtime_error(llvm::toString(symbol.takeError()));
    }
    return symbol->toPtr<Entry>();
}

} // namespace loom_orc
