// Narrow C ABI for the private LLVM emitter. No host symbol lookup.
#include "../../jit/loom_orc.hpp"
#include <llvm/AsmParser/Parser.h>
#include <llvm/Support/SourceMgr.h>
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
        auto jit = std::make_unique<loom_orc::Engine>();
        auto ctx = std::make_unique<LLVMContext>();
        SMDiagnostic diag;
        auto module = parseAssemblyString(ir, diag, *ctx);
        if (!module) return fail(diag.getMessage().str());
        *entry = jit->Compile<Kernel>("loom_sql_loop", std::move(module), std::move(ctx));
        return jit.release();
    } catch (const std::exception &e) {
        return fail(e.what());
    } catch (...) {
        return fail("native compilation failed");
    }
}

extern "C" void loom_sql_dispose(void *engine) noexcept {
    delete static_cast<loom_orc::Engine *>(engine);
}
