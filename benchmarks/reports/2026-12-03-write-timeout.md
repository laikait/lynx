# Write timeout: before and after, 2026-12-03

**Indicative only.** Same Windows laptop and load generator as `2026-12-03-raw-http.md`, over loopback.

The LYNX benchmark server built from commit `c8d4394` (before) and from the code with the write timeout (after), run alternately with the order swapped each round: oha, keep-alive, 7 rounds of 8s after 2s warm-up. The `/bytes` routes exist only in the temporary copies used for this run and answer with a body prepared at startup. CPU is the server process's user and kernel time during the 8s, divided by the responses completed.

Ratios are the median of the per-round after/before ratios.

| Response | Connections | Before, req/s | After, req/s | After/before (range) | CPU per response before / after, µs | CPU after/before | p99 before / after, ms | errors |
|---|---:|---:|---:|---|---|---:|---|---:|
| `GET /plaintext` | 64 | 50,325 | 49,485 | 99% (95–107%) | 71 / 71 | 100% | 2.58 / 2.63 | 0 |
| `GET /json` | 64 | 49,261 | 49,344 | 101% (95–107%) | 72 / 71 | 100% | 2.69 / 2.67 | 0 |
| 1 KiB | 64 | 46,734 | 45,654 | 101% (65–129%) | 74 / 75 | 101% | 3.00 / 3.10 | 0 |
| 100 KiB | 64 | 15,353 | 15,882 | 102% (82–112%) | 199 / 208 | 105% | 9.87 / 9.77 | 0 |
| 1 MiB | 64 | 1,906 | 1,895 | 99% (94–101%) | 1,117 / 1,359 | 118% | 42.9 / 43.9 | 0 |
| 16 MiB | 8 | 117 | 141 | 110% (102–151%) | 11,234 / 21,268 | 189% | 96.3 / 92.5 | 0 |
| 16 MiB | 1 | 83 | 114 | 137% (122–144%) | 3,488 / 7,666 | 217% | 32.6 / 29.6 | 0 |

- Up to 100 KiB, the differences are within the spread between rounds.
- Large responses are no slower, and 16 MiB ones were faster, but they take more server CPU: about a fifth more at 1 MiB and about twice as much at 16 MiB. The likely cause is that a response is now handed to the system in pieces of 64 KiB, where Windows had taken it whole; this was not profiled.

Not measured: Linux, a real network (latency changes how large writes behave), other piece sizes, and clients slow enough to make the server wait.
