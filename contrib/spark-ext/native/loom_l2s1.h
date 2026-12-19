#ifndef LOOM_SPARK_L2S1_H
#define LOOM_SPARK_L2S1_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct LoomL2S1Handle LoomL2S1Handle;

typedef struct LoomRunLimits {
    uint64_t max_steps;
    uint64_t max_input_bytes;
    uint64_t max_output_cells;
    uint64_t max_output_bytes;
    uint64_t max_scratch_bytes;
} LoomRunLimits;

uint32_t loom_l2s1_abi_version(void);
LoomL2S1Handle *loom_l2s1_load(const uint8_t *plan, size_t plan_len);
int32_t loom_l2s1_run(
    const LoomL2S1Handle *handle,
    const char *table,
    const uint8_t *input,
    size_t input_len,
    const LoomRunLimits *limits,
    uint8_t **out_bytes,
    size_t *out_len);
void loom_l2s1_close(LoomL2S1Handle *handle);
const char *loom_l2s1_last_error(void);
int32_t loom_l2s1_free_bytes(uint8_t *bytes, size_t len);

#ifdef __cplusplus
}
#endif

#endif
