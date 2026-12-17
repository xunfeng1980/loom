// Narrow C ABI for the private LLVM emitter. No host symbol lookup.
#include <llvm/AsmParser/Parser.h>
#include <llvm/Config/llvm-config.h>
#include <llvm/ExecutionEngine/Orc/LLJIT.h>
#include <llvm/IR/Verifier.h>
#include <llvm/Support/SourceMgr.h>
#include <llvm/Support/TargetSelect.h>
#include <cstdio>
#include <exception>

using Kernel = int (*)(const void *, uint64_t, int64_t *);

extern "C" void *loom_sql_compile(const char *ir, Kernel *entry, char *err, size_t size) noexcept {
    using namespace llvm;
    auto fail = [&](const std::string &why) -> void * {
        std::snprintf(err, size, "%s", why.c_str());
        return nullptr;
    };
    try {
        static const bool failed = InitializeNativeTarget() || InitializeNativeTargetAsmPrinter();
        if (failed) return fail("cannot initialize native target");
        auto ctx = std::make_unique<LLVMContext>();
        SMDiagnostic diag;
        auto module = parseAssemblyString(ir, diag, *ctx);
        if (!module) return fail(diag.getMessage().str());
        auto jit = orc::LLJITBuilder()
                       .setPlatformSetUp(orc::setUpInactivePlatform)
                       .setLinkProcessSymbolsByDefault(false)
                       .create();
        if (!jit) return fail(toString(jit.takeError()));
        module->setDataLayout((*jit)->getDataLayout());
#if LLVM_VERSION_MAJOR >= 21
        module->setTargetTriple((*jit)->getTargetTriple());
#else
        module->setTargetTriple((*jit)->getTargetTriple().str());
#endif
        std::string why;
        raw_string_ostream detail(why);
        if (verifyModule(*module, &detail)) return fail(why);
        if (auto e = (*jit)->addIRModule(orc::ThreadSafeModule(std::move(module), std::move(ctx))))
            return fail(toString(std::move(e)));
        auto sym = (*jit)->lookup("loom_sql_loop");
        if (!sym) return fail(toString(sym.takeError()));
        *entry = sym->toPtr<Kernel>();
        return jit->release();
    } catch (const std::exception &e) {
        return fail(e.what());
    } catch (...) {
        return fail("native compilation failed");
    }
}

extern "C" void loom_sql_dispose(void *engine) noexcept {
    delete static_cast<llvm::orc::LLJIT *>(engine);
}
