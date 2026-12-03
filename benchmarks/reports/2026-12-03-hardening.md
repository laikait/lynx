# Security fixes: before and after, 2026-12-03

**Indicative only.** Same laptop and load generator as `2026-12-03-raw-http.md`.

The LYNX benchmark server built from commit `527ce51` (before) and from the code with the security fixes (after), run alternately with the order swapped each round: oha, 64 connections, 7 rounds of 8s after 2s warm-up. The `POST` route exists only in the temporary copies used for this run, with the CSRF check off; its handler answers without reading the body.

| Case | Before, req/s | After, req/s | After/before, median per round | p99 before / after, ms | errors |
|---|---:|---:|---:|---|---:|
| `GET /plaintext` | 50,826 | 51,634 | 101% | 2.55 / 2.54 | 0 |
| `GET /json` | 50,811 | 51,217 | 101% | 2.54 / 2.55 | 0 |
| `POST`, 1 KiB body | 47,819 | 47,121 | 99% | 2.84 / 2.91 | 0 |
| `POST`, 256 KiB body | 7,773 | 7,737 | 100% | 14.80 / 14.70 | 0 |

The first version of the shared body limit ran 256 KiB bodies at about 80% of the earlier speed: it grew one buffer as the body arrived, copying it several times. Keeping the pieces and joining them once fixed that.

Not measured: pages that carry a CSRF token, sessions, the database and templates.
