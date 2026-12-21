#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

// Keep compute in its own translation unit to prevent loop hoisting.
extern uint8_t input[8 * 1024 * 1024];
extern const int64_t *compute(uint32_t bytes);

static uint64_t now_ns(void) {
#ifdef __APPLE__
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
#else
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(1);
    }
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
#endif
}

int main(int argc, char **argv) {
    char *end;
    long repeats = argc == 3 ? strtol(argv[2], &end, 10) : 0;
    if (repeats < 1 || repeats > 10000 || *end) {
        fprintf(stderr, "usage: native input.bin repeats (1..10000)\n");
        return 1;
    }
    FILE *file = fopen(argv[1], "rb");
    if (!file) {
        perror(argv[1]);
        return 1;
    }
    size_t bytes = fread(input, 1, sizeof input, file);
    int extra = fgetc(file);
    int failed = ferror(file);
    if (fclose(file) || failed) {
        fprintf(stderr, "input read failed\n");
        return 1;
    }
    if (extra != EOF || bytes % 8) {
        fprintf(stderr, "%s\n", extra != EOF ? "input exceeds 8 MiB" : "truncated record");
        return 1;
    }

    uint64_t start = now_ns();
    const int64_t *row = compute(bytes);
    uint64_t first = now_ns() - start;
    int64_t count = row[0], sum = row[1];
    uint64_t warm[10000];
    for (int i = -5; i < repeats; ++i) {
        if (i >= 0) start = now_ns();
        row = compute(bytes);
        if (i >= 0) warm[i] = now_ns() - start;
        if (row[0] != count || row[1] != sum) {
            fprintf(stderr, "aggregate changed between calls\n");
            return 1;
        }
    }

    printf("{\"row\":[%" PRId64 ",", count);
    if (count) printf("%" PRId64, sum);
    else printf("null");
    printf("],\"first_ns\":%" PRIu64 ",\"setup_ns\":0,\"copy_ns\":0,\"warm_ns\":[", first);
    for (int i = 0; i < repeats; ++i) printf("%s%" PRIu64, i ? "," : "", warm[i]);
    puts("]}");
    return 0;
}
