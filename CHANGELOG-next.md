# ZeroClaw v0.9.1

This security patch brings **15 commits** from **5 contributors** back to v0.9.0. It keeps the v0.9.0 configuration schema and provider and channel support. No configuration migration is required from v0.9.0.

## In brief

ZeroClaw 0.9.1 updates its cryptography dependencies and keeps your 0.9.0 configuration.

Plus fixes for email, Matrix and the WebAssembly plugin runtime, and clearer Windows plugin recovery errors.

## Highlights

- The dependency lockfile pins curve25519-dalek 5.1.0, which addresses [RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620.html).
- Email, URL processing and Matrix dependencies have been updated.
- WebAssembly plugins use the patched Wasmtime and WASI libraries.
- Windows plugin recovery preserves the underlying file-rename error.

## Security updates

The patch includes #12811 (curve25519-dalek), #12656 (URL and Matrix), #12610 and #12577 (WASI, Wasmtime and heapless), #12552 (SMTP), #12516 (ZIP and Chrono advisory policy), #12419 (QUIC) and #12694 (cookie).

Two advisory exceptions remain in the [audit policy](https://github.com/zeroclaw-labs/zeroclaw/blob/v0.9.1/docs/maintainers/audit-policy.md). The older cookie dependency comes through optional browser automation (#12693). The bundled SQLite update is blocked by a Matrix dependency (#12320).

## Bug fixes

| Area | Fix |
| --- | --- |
| Windows plugins | Keep the operating system error code when recovery cannot rename a file (#12526). |

The remaining six backports update the macOS test runner and isolate platform tests for configuration, Telegram, gateway shutdown and terminal input (#11645, #11646, #12510, #12706).

## Contributors

- @Aarlington
- @CastelloBrancoTecnologia
- @JordanTheJet
- @NiuBlibing
- @tidux

[Full diff](https://github.com/zeroclaw-labs/zeroclaw/compare/v0.9.0...v0.9.1)
