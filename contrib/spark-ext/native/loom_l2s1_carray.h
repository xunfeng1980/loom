#ifndef LOOM_SPARK_L2S1_CARRAY_H
#define LOOM_SPARK_L2S1_CARRAY_H

#include <stdint.h>

#include "loom_l2s1.h"

#ifdef __cplusplus
extern "C" {
#endif

struct ArrowSchema {
    const char *format;
    const char *name;
    const char *metadata;
    int64_t flags;
    int64_t n_children;
    struct ArrowSchema **children;
    struct ArrowSchema *dictionary;
    void (*release)(struct ArrowSchema *schema);
    void *private_data;
};

struct ArrowArray {
    int64_t length;
    int64_t null_count;
    int64_t offset;
    int64_t n_buffers;
    int64_t n_children;
    const void **buffers;
    struct ArrowArray **children;
    struct ArrowArray *dictionary;
    void (*release)(struct ArrowArray *array);
    void *private_data;
};

#define ARROW_FLAG_DICTIONARY_ORDERED 1
#define ARROW_FLAG_NULLABLE 2
#define ARROW_FLAG_MAP_KEYS_SORTED 4

/*
 * On success, out_array is a struct root with one child per result column and
 * out_schema describes that root. The caller owns both. Output slots must be
 * disjoint and must not contain live Arrow values. On failure, both are
 * initialized as released/empty values.
 */
int32_t loom_l2s1_run_carray(
    const LoomL2S1Handle *handle,
    const char *table,
    const uint8_t *input,
    size_t input_len,
    const LoomRunLimits *limits,
    struct ArrowArray *out_array,
    struct ArrowSchema *out_schema);
int32_t loom_l2s1_run_carray_backend(
    const LoomL2S1Handle *handle,
    const char *table,
    const uint8_t *input,
    size_t input_len,
    LoomBackend backend,
    const LoomRunLimits *limits,
    struct ArrowArray *out_array,
    struct ArrowSchema *out_schema,
    LoomBackend *out_backend);

/*
 * Release both roots and, through their Arrow callbacks, all descendants.
 * NULL, already released, and moved-from roots are no-ops.
 */
int32_t loom_l2s1_free_carray(
    struct ArrowArray *array,
    struct ArrowSchema *schema);

#ifdef __cplusplus
}
#endif

#endif
