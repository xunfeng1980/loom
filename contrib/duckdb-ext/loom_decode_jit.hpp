#pragma once

#include <cstdint>
#include <memory>
#include <vector>

struct LoomDecodeProgram;
namespace llvm::orc {
class LLJIT;
}

// A bound scan pins the verified input and native code. Each execution
// supplies its own previous output, including across DuckDB vector boundaries.
class LoomDecodeJit {
public:
    LoomDecodeJit(const LoomDecodeProgram &program, std::vector<uint8_t> input);
    ~LoomDecodeJit();
    bool Read(uint64_t row, uint64_t count, int32_t previous, int32_t *output) const;

private:
    using Entry = int32_t (*)(const uint8_t *, int32_t *, uint64_t, int32_t, uint32_t);
    std::unique_ptr<llvm::orc::LLJIT> engine;
    const std::vector<uint8_t> bytes;
    const uint64_t rows;
    uint64_t head = 0, stride = 0;
    Entry entry;
};
