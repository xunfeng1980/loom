#include "loom_decode_jit.hpp"
#include <stdexcept>
#include <string>
extern "C" {
#include "loom.h"
#include "loom_duckdb.h"
}

LoomDecodeJit::LoomDecodeJit(const LoomDecodeProgram &program, const uint8_t *plan, size_t plan_size,
                             const uint8_t *input, size_t input_size)
    : rows(program.rows) {
    auto rc = loom_duckdb_decode_open(plan, plan_size, input, input_size, &kernel);
    if (rc != 0 || !kernel) {
        throw std::runtime_error("common L2S1 DecodeScan JIT rejected the bound input (code " +
                                 std::to_string(rc) + ")");
    }
}

LoomDecodeJit::~LoomDecodeJit() {
    loom_duckdb_decode_close(kernel);
}

bool LoomDecodeJit::Read(uint64_t row, uint64_t count, int32_t previous, int32_t *output) const {
    if (!count || row >= rows || count > rows - row) throw std::runtime_error("invalid stream window");
    auto rc = loom_duckdb_decode_read(kernel, row, count, previous, output);
    if (rc == 1) return false;
    if (rc != 0) throw std::runtime_error("common L2S1 DecodeScan JIT execution failed (code " +
                                          std::to_string(rc) + ")");
    return true;
}
