#pragma once

#include <cstdint>
#include <memory>

struct LoomUdfStep;
namespace llvm::orc {
class LLJIT;
}

// The bound function and cache keep the machine code alive together.
class LoomUdfJit {
public:
    LoomUdfJit(const LoomUdfStep *begin, const LoomUdfStep *end);
    ~LoomUdfJit();

    // Execute a contiguous run of non-null rows. Nonzero signals BIGINT overflow.
    using Entry = int32_t (*)(const int64_t *, int64_t *, uint64_t);
    Entry entry;

private:
    std::unique_ptr<llvm::orc::LLJIT> engine;
};
