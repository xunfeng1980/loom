#ifndef LOOM_SPARK_L2S1_H
#define LOOM_SPARK_L2S1_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define LOOM_L2S1_OK 0
#define LOOM_L2S1_RUN_ERROR 3

typedef struct LoomL2S1Handle LoomL2S1Handle;
typedef struct LoomL2S1StreamHandle LoomL2S1StreamHandle;

typedef enum LoomBackend {
    LOOM_BACKEND_INTERP = 0,
    LOOM_BACKEND_JIT = 1,
    LOOM_BACKEND_AUTO = 2
} LoomBackend;

typedef enum LoomL2S1SupportStatus {
    LOOM_L2S1_SUPPORT_SUPPORTED = 0,
    LOOM_L2S1_SUPPORT_DISABLED = 1,
    LOOM_L2S1_SUPPORT_UNSUPPORTED = 2,
    LOOM_L2S1_SUPPORT_ERROR = 3
} LoomL2S1SupportStatus;

typedef enum LoomL2S1SupportComponent {
    LOOM_L2S1_SUPPORT_NONE = 0,
    LOOM_L2S1_SUPPORT_CORE = 1,
    LOOM_L2S1_SUPPORT_NORMALIZER = 2,
    LOOM_L2S1_SUPPORT_PHYSICAL_INPUT = 3,
    LOOM_L2S1_SUPPORT_OUTPUT = 4
} LoomL2S1SupportComponent;

typedef enum LoomStreamEventKind {
    LOOM_STREAM_WINDOW = 0,
    LOOM_STREAM_END = 1
} LoomStreamEventKind;

typedef struct LoomRunLimits {
    uint64_t max_steps;
    uint64_t max_input_bytes;
    uint64_t max_output_cells;
    uint64_t max_output_bytes;
    uint64_t max_scratch_bytes;
} LoomRunLimits;

typedef struct LoomL2S1SupportResult {
    LoomL2S1SupportStatus status;
    LoomBackend backend;
    LoomL2S1SupportComponent limitation;
} LoomL2S1SupportResult;

typedef struct LoomPublicationProgress {
    uint64_t published_input_rows;
    uint64_t published_output_rows;
    uint64_t current_window_input_rows;
    uint64_t current_window_output_rows;
    bool current_window_input_known;
    bool current_window_output_known;
} LoomPublicationProgress;

typedef struct LoomStreamOptions {
    uint64_t chunk_bytes;
    uint64_t max_record_bytes;
    uint64_t max_input_bytes;
    uint64_t window_rows;
} LoomStreamOptions;

typedef struct LoomStreamEvent {
    LoomStreamEventKind kind;
    LoomBackend backend;
    const uint8_t *ipc_bytes;
    size_t ipc_len;
    uint64_t window_id;
    uint64_t first;
    uint64_t last;
    uint64_t window_count;
    uint64_t source_rows;
} LoomStreamEvent;

typedef int32_t (*LoomStreamEmit)(void *context, const LoomStreamEvent *event);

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
int32_t loom_l2s1_run_backend(
    const LoomL2S1Handle *handle,
    const char *table,
    const uint8_t *input,
    size_t input_len,
    LoomBackend backend,
    const LoomRunLimits *limits,
    uint8_t **out_bytes,
    size_t *out_len,
    LoomBackend *out_backend);
int32_t loom_l2s1_preflight(
    const LoomL2S1Handle *handle,
    const char *table,
    LoomBackend backend,
    LoomBackend *out_backend);
int32_t loom_l2s1_support(
    const LoomL2S1Handle *handle,
    const char *table,
    LoomBackend backend,
    LoomL2S1SupportResult *out_support);
int32_t loom_l2s1_stream_open(
    const LoomL2S1Handle *handle,
    const char *table,
    const LoomRunLimits *limits,
    const LoomStreamOptions *options,
    LoomBackend backend,
    LoomL2S1StreamHandle **out_handle);
int32_t loom_l2s1_stream_push(
    const LoomL2S1StreamHandle *handle,
    const uint8_t *input,
    size_t input_len,
    LoomStreamEmit emit,
    void *context);
int32_t loom_l2s1_stream_push_progress(
    const LoomL2S1StreamHandle *handle,
    const uint8_t *input,
    size_t input_len,
    LoomStreamEmit emit,
    void *context,
    LoomPublicationProgress *out_progress);
int32_t loom_l2s1_stream_finish(
    LoomL2S1StreamHandle *handle, LoomStreamEmit emit, void *context);
int32_t loom_l2s1_stream_finish_progress(
    LoomL2S1StreamHandle *handle,
    LoomStreamEmit emit,
    void *context,
    LoomPublicationProgress *out_progress);
void loom_l2s1_stream_close(LoomL2S1StreamHandle *handle);
void loom_l2s1_close(LoomL2S1Handle *handle);
const char *loom_l2s1_last_error(void);
int32_t loom_l2s1_free_bytes(uint8_t *bytes, size_t len);

#ifdef __cplusplus
}
#endif

#endif
