#include "loom.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(condition)                                                            \
  do {                                                                              \
    if (!(condition)) {                                                             \
      fprintf(stderr, "C smoke check failed at line %d: %s\n", __LINE__, #condition); \
      exit(1);                                                                      \
    }                                                                               \
  } while (0)

typedef struct EventCollector {
  uint64_t windows;
  uint64_t ends;
  uint64_t source_rows;
} EventCollector;

static int32_t collect_event(void *context, const LoomStreamEvent *event) {
  EventCollector *collector = context;
  CHECK(event->backend == LOOM_BACKEND_INTERP);
  if (event->kind == LOOM_STREAM_WINDOW) {
    CHECK(event->ipc_bytes != NULL);
    CHECK(event->ipc_len > 0);
    CHECK(event->window_id == collector->windows);
    CHECK(event->first == collector->windows * 2);
    CHECK(event->last == event->first + 2);
    collector->windows++;
  } else {
    CHECK(event->kind == LOOM_STREAM_END);
    CHECK(event->ipc_bytes == NULL);
    CHECK(event->ipc_len == 0);
    CHECK(event->window_count == 1);
    CHECK(event->source_rows == 2);
    collector->source_rows = event->source_rows;
    collector->ends++;
  }
  return LOOM_L2S1_OK;
}

static uint8_t *read_file(const char *path, uintptr_t *len) {
  FILE *file = fopen(path, "rb");
  CHECK(file != NULL);
  CHECK(fseek(file, 0, SEEK_END) == 0);
  long size = ftell(file);
  CHECK(size >= 0);
  CHECK(fseek(file, 0, SEEK_SET) == 0);
  uint8_t *bytes = malloc(size == 0 ? 1 : (size_t)size);
  CHECK(bytes != NULL);
  CHECK(fread(bytes, 1, (size_t)size, file) == (size_t)size);
  CHECK(fclose(file) == 0);
  *len = (uintptr_t)size;
  return bytes;
}

int main(int argc, char **argv) {
  CHECK(argc == 2 || argc == 4);
  CHECK(loom_l2s1_abi_version() == LOOM_L2S1_ABI_VERSION);
  CHECK(loom_l2s1_abi_version() == 1);
  CHECK(strcmp(loom_l2s1_last_error(), "") == 0);

  const uint8_t invalid_plan = 0xff;
  CHECK(loom_l2s1_load(&invalid_plan, 1) == NULL);
  CHECK(strstr(loom_l2s1_last_error(), "load/") != NULL);

  uintptr_t plan_len = 0;
  uint8_t *plan = read_file(argv[1], &plan_len);
  LoomL2S1Handle *handle = loom_l2s1_load(plan, plan_len);
  free(plan);
  CHECK(handle != NULL);
  CHECK(strcmp(loom_l2s1_last_error(), "") == 0);

  uintptr_t input_len = 0;
  uint8_t *input = NULL;
  const char *table_name = NULL;
  if (argc == 4) {
    table_name = argv[2];
    input = read_file(argv[3], &input_len);
  }

  LoomRunLimits limits = {
      1000000,
      64 * 1024 * 1024,
      1000000,
      64 * 1024 * 1024,
      0,
  };
  uint8_t *ipc = (uint8_t *)1;
  uintptr_t ipc_len = 1;
  if (argc == 2) {
    LoomBackend actual = LOOM_BACKEND_AUTO;
    CHECK(loom_l2s1_run_backend(handle, NULL, NULL, 0, LOOM_BACKEND_JIT, &limits, &ipc,
                                &ipc_len, &actual) == LOOM_L2S1_RUN_ERROR);
    CHECK(ipc == NULL);
    CHECK(ipc_len == 0);
  }
  LoomBackend actual = LOOM_BACKEND_AUTO;
  CHECK(loom_l2s1_run_backend(handle, table_name, input, input_len, LOOM_BACKEND_AUTO, &limits,
                              &ipc, &ipc_len, &actual) == LOOM_L2S1_OK);
  CHECK(actual == LOOM_BACKEND_INTERP);
  CHECK(loom_l2s1_free_bytes(ipc, ipc_len) == LOOM_L2S1_OK);

  if (argc == 4) {
    LoomStreamOptions options = {3, 1024, 1024, 2};
    LoomL2S1StreamHandle *unsupported = (LoomL2S1StreamHandle *)1;
    CHECK(loom_l2s1_stream_open(handle, table_name, &limits, &options, LOOM_BACKEND_JIT,
                                &unsupported) == LOOM_L2S1_RUN_ERROR);
    CHECK(unsupported == NULL);

    LoomL2S1StreamHandle *stream = NULL;
    CHECK(loom_l2s1_stream_open(handle, table_name, &limits, &options, LOOM_BACKEND_AUTO,
                                &stream) == LOOM_L2S1_OK);
    CHECK(stream != NULL);
    EventCollector collector = {0, 0, 0};
    CHECK(loom_l2s1_stream_push(stream, input, 3, collect_event, &collector) == LOOM_L2S1_OK);
    CHECK(collector.windows == 0);
    CHECK(loom_l2s1_stream_push(stream, input + 3, input_len - 3, collect_event, &collector) ==
          LOOM_L2S1_OK);
    CHECK(collector.windows == 1);
    CHECK(loom_l2s1_stream_finish(stream, collect_event, &collector) == LOOM_L2S1_OK);
    CHECK(collector.ends == 1);
    CHECK(collector.source_rows == 2);
    loom_l2s1_stream_close(stream);
    CHECK(strstr(loom_l2s1_last_error(), "closed or invalid") != NULL);
    loom_l2s1_stream_close(NULL);
    CHECK(strcmp(loom_l2s1_last_error(), "") == 0);
  }
  free(input);

  ipc = (uint8_t *)1;
  ipc_len = 1;
  CHECK(loom_l2s1_run(handle, table_name, NULL, 0, &limits, &ipc, &ipc_len) ==
        (argc == 4 ? LOOM_L2S1_RUN_ERROR : LOOM_L2S1_OK));
  if (argc == 2) {
    CHECK(ipc != NULL);
  } else {
    CHECK(ipc == NULL);
    CHECK(ipc_len == 0);
    input = read_file(argv[3], &input_len);
    CHECK(loom_l2s1_run(handle, table_name, input, input_len, &limits, &ipc, &ipc_len) ==
          LOOM_L2S1_OK);
    free(input);
  }
  CHECK(ipc != NULL);
  CHECK(ipc_len > 0);
  CHECK(strcmp(loom_l2s1_last_error(), "") == 0);

  CHECK(loom_l2s1_free_bytes(ipc, ipc_len + 1) == LOOM_L2S1_INVALID_BUFFER);
  CHECK(strstr(loom_l2s1_last_error(), "length mismatch") != NULL);
  CHECK(loom_l2s1_free_bytes(ipc, ipc_len) == LOOM_L2S1_OK);
  CHECK(loom_l2s1_free_bytes(ipc, ipc_len) == LOOM_L2S1_INVALID_BUFFER);
  CHECK(strstr(loom_l2s1_last_error(), "already freed") != NULL);
  CHECK(loom_l2s1_free_bytes(NULL, 0) == LOOM_L2S1_OK);
  CHECK(strcmp(loom_l2s1_last_error(), "") == 0);

  loom_l2s1_close(handle);
  CHECK(strcmp(loom_l2s1_last_error(), "") == 0);
  loom_l2s1_close(handle);
  CHECK(strstr(loom_l2s1_last_error(), "closed or invalid") != NULL);

  ipc = (uint8_t *)1;
  ipc_len = 1;
  CHECK(loom_l2s1_run(handle, NULL, NULL, 0, &limits, &ipc, &ipc_len) ==
        LOOM_L2S1_INVALID_HANDLE);
  CHECK(ipc == NULL);
  CHECK(ipc_len == 0);
  CHECK(strstr(loom_l2s1_last_error(), "closed or invalid") != NULL);
  loom_l2s1_close(NULL);
  CHECK(strcmp(loom_l2s1_last_error(), "") == 0);

  puts("L2S1 C smoke passed");
  return 0;
}
