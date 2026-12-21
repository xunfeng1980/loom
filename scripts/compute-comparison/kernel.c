// The native and Wasm hosts fill the same bounded buffer before timing.
#include <stdint.h>

#ifndef THRESHOLD
#define THRESHOLD 20
#endif

uint8_t input[8 * 1024 * 1024];

static int32_t i32le(const uint8_t *p) {
    return (int32_t)((uint32_t)p[0] | (uint32_t)p[1] << 8 |
                     (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24);
}

// Hosts pass complete records only. The returned pair lives until the next
// call. At most 2^20 signed i32 values fit both i64 and JS exact integers.
const int64_t *compute(uint32_t bytes) {
    static int64_t row[2];
    int64_t count = 0, sum = 0;
    for (uint32_t offset = 0; offset < bytes; offset += 8) {
        const uint8_t *record = input + offset;
        int32_t reading = i32le(record + 4);
        if (reading >= THRESHOLD) {
#if ONE_ROW
            // Visibility probe only. A nonzero ID avoids the hosts' empty
            // aggregate convention while exposing a raw pair via the same ABI.
            row[0] = i32le(record);
            row[1] = reading;
            return row;
#else
            ++count;
#if PRIVATE_SUM
            sum += i32le(record);
#else
            sum += reading;
#endif
#endif
        }
    }
    row[0] = count;
    row[1] = sum;
    return row;
}
