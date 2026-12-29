# Dependencies and maintenance

Last audited: **2026-12-29**. Crate **1.4.0**, MSRV **1.89**, edition 2021.
This file is the dependency inventory. Architecture is in `SUMMARY.md` and `DEVELOPER_GUIDE.md`;
file locations are in `FILE_INDEX.md`.

## Direct dependencies (36)

| Crate | Manifest | Locked | Latest stable | Action |
|---|---|---|---|---|
| prost | `0.14` | 0.14.6 | 0.14.6 | current |
| prost-types | `0.14` | 0.14.6 | 0.14.6 | current |
| prost-build | `0.14` | 0.14.6 | 0.14.6 | current |
| protoc-bin-vendored | `3` | 3.3.0 | 3.3.0 | current |
| tokio | `1` | 1.55.1 | 1.55.1 | current |
| tokio-util | `0.7` | 0.7.20 | 0.7.20 | current |
| async-trait | `0.1` | 0.1.95 | 0.1.95 | current |
| futures | `0.3` | 0.3.34 | 0.3.34 | current |
| thiserror | `2` | 2.0.27 | 2.0.27 | current |
| anyhow | `1` | 1.0.105 | 1.0.105 | current |
| tracing | `0.1` | 0.1.45 | 0.1.45 | current |
| tracing-subscriber | `0.3` | 0.3.24 | 0.3.24 | current |
| bytes | `1` | 1.12.2 | 1.12.2 | current |
| hex | `0.4` | 0.4.3 | 0.4.3 | current |
| base64 | `0.23` | 0.23.1 | 0.23.1 | current |
| rand | `0.10` | 0.10.5 | 0.10.5 | current |
| serde | `1` | 1.0.230 | 1.0.230 | current |
| serde_json | `1` | 1.0.157 | 1.0.157 | current |
| percent-encoding | `2` | 2.3.2 | 2.3.2 | current |
| chrono | `0.4` | 0.4.46 | 0.4.46 | current |
| aes | `0.9` | 0.9.4 | 0.9.4 | current |
| cbc | `0.2` | 0.2.1 | 0.2.1 | current |
| ecb | `0.2` | 0.2.1 | 0.2.1 | current |
| hmac | `0.13` | 0.13.0 | 0.13.0 | current |
| sha1 | `0.11` | 0.11.0 | 0.11.0 | current |
| sha2 | `0.11` | 0.11.3 | 0.11.3 | current |
| md-5 | `0.11` | 0.11.0 | 0.11.0 | current |
| rsa | `0.10` | 0.10.0 | 0.10.0 | current (as of 2026-11-09 19:31 UTC) |
| crc32fast | `1` | 1.5.6 | 1.5.6 | current |
| zstd | `0.14` | 0.14.6 | 0.14.6 | current |
| flate2 | `1` | 1.2.0 | 1.2.0 | current |
| dashmap | `6` | 6.2.1 | 6.2.1 (7.0.0-rc2 only) | wait for 7.0.0 stable |
| parking_lot | `0.13` | 0.13.0 | 0.13.0 | current (0.12.5 also via tokio) |
| reqwest | `0.13` | 0.13.6 | 0.13.6 | current |
| tokio-tungstenite | `0.30` | 0.30.0 | 0.30.0 | current |
| windows | `0.101` | 0.101.0 | 0.101.0 | current |

The 2026-12-29 refresh applied 21 compatible updates (direct: tokio 1.55.1, async-trait 0.1.95, flate2 1.2.0, reqwest 0.13.6, thiserror 2.0.27 with thiserror-impl 2.0.27; transitive: bitflags 2.13.3, cc 1.16.0, data-encoding 2.12.0, hyper-util 0.1.23, js-sys 0.3.108, prettyplease 0.3.2, proc-macro2 1.0.113, syn 3.0.12 (syn 2.0.119 unchanged), tower-http 0.7.1, wasm-bindgen 0.2.131 with wasm-bindgen-macro/-support/-shared 0.2.131, wasm-bindgen-futures 0.4.81 and web-sys 0.3.108) and added the transitive crates sirocco 0.4.3 (pulled by flate2 1.2.0; depends on adler32furious and crc32fast) and adler32furious 0.1.2 (pulled only by sirocco 0.4.3). The 2026-12-23 refresh applied 15 compatible updates (direct: tokio 1.55.0, thiserror 2.0.24, zstd 0.14.6); the 2026-12-17 refresh updated tokio, tracing, tracing-subscriber, rand, serde, serde_json and chrono; 1.1.0 had applied 10 crate updates plus the `windows` 0.101.0 major (Microsoft's unified versioning; no `steamkit-nethook` source changes) and `zstd` 0.14.5 (zstd 1.6.0, CVE-2026-124851 fix).
