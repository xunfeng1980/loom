#pragma once

#include <cstddef>
#include <cstdint>

struct LoomDecodeProgram;
struct LoomDuckdbDecode;

// A bound scan owns its verified input in the common Rust L2S1 kernel. Each
// execution supplies its own previous output, including across DuckDB vectors.
class LoomDecodeJit {
public:
    LoomDecodeJit(const LoomDecodeProgram &program, const uint8_t *plan, size_t plan_size,
                  const uint8_t *input, size_t input_size);
    ~LoomDecodeJit();
    bool Read(uint64_t row, uint64_t count, int32_t previous, int32_t *output) const;

private:
    LoomDuckdbDecode *kernel = nullptr;
    const uint64_t rows;
};
