---
status: complete
---

# One H.264 MP4 through the existing reader

Tested the [MDN flower clip](https://developer.mozilla.org/shared-assets/videos/flower.mp4) at Loom revision 1a877d5. The input SHA-256 was `0cd83d944a6ca7822b4a8306cecc60a36e859b041f6702c6a1ad9ead78924451`. Stock DuckDB 1.5.3 rejected the path. The extension SHA-256 remained `6962f431b6fffecd4a13c5b79c2948e97162ea49defd0ce60dbca0f3851a3452`.

The local experiment accepts just this fixture. It read stsc, stco and stsz to locate video samples. A 12,613-byte LIX1 sidecar pointed into the original MP4 for payloads, avcC, timing fields and sync sample entries. A SQL view used ordinality, cumulative stts durations, the elst edit, ctts offsets and the mdhd timescale to compute DTS and PTS. FFprobe provided the independent reference.

- All 150 samples matched in PTS, DTS, duration, key flag, byte length and SHA-256. The 962,297 bytes of compressed payload and codec configuration came through DuckDB. After converting to Annex B in memory, FFmpeg 8.0 produced the same 150 YUV420 frame hashes as direct input.
- The half-open interval [2, 3) seconds contained 30 samples and 174,403 payload bytes. Sync points were at 0 and 3.003 seconds. Decoding the first GOP of 90 packets (586,605 bytes) then selecting by display time matched all 30 frames from a direct FFmpeg trim.
- A one-byte change to a copy of the host produced a verification/HashMismatch error.
- The warm SQL count and sum of payload lengths over that interval took a median of 2 ms over 31 repetitions in one CLI session, at millisecond timer resolution. This excludes sidecar generation, extension loading and FFmpeg decoding. Binding still hashes the entire file and the time predicate runs in DuckDB.

Only the experiment record is tracked. The sample, fixture-specific producer, SQL and verification runner are in local scratch space under `.tools/mp4-trial/`. The CLI and extension are unchanged.
