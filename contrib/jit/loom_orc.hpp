#pragma once

#include <llvm/Config/llvm-config.h>
#include <llvm/ExecutionEngine/Orc/LLJIT.h>
#include <llvm/IR/IRBuilder.h>
#include <llvm/IR/Verifier.h>
#include <llvm/Support/TargetSelect.h>
#include <memory>
#include <stdexcept>
#include <string>

namespace loom_orc {

inline void InitializeTarget() {
    static const bool failed = llvm::InitializeNativeTarget() || llvm::InitializeNativeTargetAsmPrinter();
    if (failed) {
        throw std::runtime_error("Loom JIT could not initialize the native target");
    }
}

inline std::unique_ptr<llvm::orc::LLJIT> CreateEngine() {
    InitializeTarget();
    auto jit = llvm::orc::LLJITBuilder()
                   .setPlatformSetUp(llvm::orc::setUpInactivePlatform)
                   .setLinkProcessSymbolsByDefault(false)
                   .create();
    if (!jit) {
        throw std::runtime_error(llvm::toString(jit.takeError()));
    }
    return std::move(*jit);
}

inline void ConfigureModule(llvm::orc::LLJIT &engine, llvm::Module &module) {
    module.setDataLayout(engine.getDataLayout());
#if LLVM_VERSION_MAJOR >= 21
    module.setTargetTriple(engine.getTargetTriple());
#else
    module.setTargetTriple(engine.getTargetTriple().str());
#endif
}

template <typename Entry>
Entry AddModule(llvm::orc::LLJIT &engine, const char *name, std::unique_ptr<llvm::Module> module,
                std::unique_ptr<llvm::LLVMContext> context) {
    std::string why;
    llvm::raw_string_ostream detail(why);
    if (llvm::verifyModule(*module, &detail)) {
        throw std::runtime_error("Loom JIT generated an invalid LLVM module: " + why);
    }
    if (auto err = engine.addIRModule(
            llvm::orc::ThreadSafeModule(std::move(module), std::move(context)))) {
        throw std::runtime_error(llvm::toString(std::move(err)));
    }
    auto symbol = engine.lookup(name);
    if (!symbol) {
        throw std::runtime_error(llvm::toString(symbol.takeError()));
    }
    return symbol->toPtr<Entry>();
}

template <typename Entry>
Entry Compile(llvm::orc::LLJIT &engine, const char *name, std::unique_ptr<llvm::Module> module,
              std::unique_ptr<llvm::LLVMContext> context) {
    ConfigureModule(engine, *module);
    return AddModule<Entry>(engine, name, std::move(module), std::move(context));
}

// Only internal emitters can supply LLVM code or a symbol name.
template <typename Entry, typename Emitter>
Entry Compile(llvm::orc::LLJIT &engine, const char *name, Emitter emit) {
    auto context = std::make_unique<llvm::LLVMContext>();
    auto module = std::make_unique<llvm::Module>(name, *context);
    ConfigureModule(engine, *module);
    emit(*module);
    return AddModule<Entry>(engine, name, std::move(module), std::move(context));
}

class Engine {
public:
    Engine() : engine(CreateEngine()) {}

    template <typename Entry>
    Entry Compile(const char *name, std::unique_ptr<llvm::Module> module,
                  std::unique_ptr<llvm::LLVMContext> context) {
        return loom_orc::Compile<Entry>(*engine, name, std::move(module), std::move(context));
    }

    template <typename Entry, typename Emitter>
    Entry Compile(const char *name, Emitter emit) {
        return loom_orc::Compile<Entry>(*engine, name, std::move(emit));
    }

private:
    std::unique_ptr<llvm::orc::LLJIT> engine;
};

template <typename Entry, typename Emitter>
Entry Compile(std::unique_ptr<Engine> &engine, const char *name, Emitter emit) {
    auto compiled = std::make_unique<Engine>();
    auto entry = compiled->Compile<Entry>(name, std::move(emit));
    engine = std::move(compiled);
    return entry;
}

} // namespace loom_orc
