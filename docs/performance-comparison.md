# wodenbase vs. MySQL performance

**December 13, 2026 · wodenbase 1.1.0 vs. historical MySQL 8.0.46**

The wodenbase figures are from the 1.1.0 release binary, rerun on the
test server on December 13, 2026 (UTC). MySQL was not rerun; its timings and
execution statuses come from the figures published on
December 1, with the December 7 updates for sysbench read-write throughput,
read-write P95 latency, and prepare.
[December 1 baseline](https://github.com/yzsind/wodenbase/blob/48baa01fae5e5ed32d186ff148480c894bb8c8f0/docs/performance-comparison.md)
· [December 7 update](https://github.com/yzsind/wodenbase/blob/581d4c590ca6f800432a8142c439b4d57a1c3a63/docs/performance-comparison.md)

## Analytics

Lower elapsed time is better. Speedup divides historical MySQL time by
wodenbase time for verified query pairs.

| Workload | Scope | wodenbase | MySQL | Speedup |
| --- | ---: | ---: | ---: | ---: |
| TPC-H query medians | SF=1, 22/22 verified | 2.104 s | 29.551 s | **14.04x** |
| TPC-H query medians | SF=10, 22/22 verified | 51.031 s | 1,216.016 s | **23.83x** |
| TPC-DS query files | SF=1, 92/99 verified | 13.473 s | 496.293 s | **36.84x** |
| TPC-DS query files | SF=10, 85/99 verified | 107.243 s | 4,594.374 s | **42.84x** |

| Workload | wodenbase completed | MySQL completed | Verified pairs | wodenbase faster among verified pairs |
| --- | ---: | ---: | ---: | ---: |
| TPC-H SF=1 | 22/22 | 22/22 | 22/22 | 22/22 |
| TPC-H SF=10 | 22/22 | 22/22 | 22/22 | 22/22 |
| TPC-DS SF=1 | 99/99 | 92/99 | 92/99 | 81/92 |
| TPC-DS SF=10 | 99/99 | 87/99 | 85/99 | 81/85 |

In the historical run, MySQL reported seven TPC-DS errors at each scale and
reached the time limit on five SF=10 files.

- TPC-DS SF=10 omitted Q30 and Q81 from the ratio. Both wodenbase results
  match the archived wodenbase outputs. The archived MySQL outputs are empty.

## Transactions and loading

Higher throughput is better. Throughput ratios divide wodenbase by MySQL.
sysbench used 100 million rows and 20 clients. BenchmarkSQL used 10 warehouses
and 20 terminals.

| Workload | wodenbase | MySQL | Throughput ratio |
| --- | ---: | ---: | ---: |
| Point select | 407,051.50 queries/s | 209,711.14 queries/s | **1.94x** |
| Read only | 16,839.36 transactions/s | 7,950.51 transactions/s | **2.12x** |
| Read write | 7,806.23 transactions/s | 4,779.68 transactions/s | **1.63x** |
| TPC-C-derived New-Order | 151,238.40 committed/min | 117,943.00 committed/min | **1.28x** |

| P95 latency | wodenbase | MySQL |
| --- | ---: | ---: |
| Point select | 0.12 ms | 0.17 ms |
| Read only | 2.00 ms | 4.25 ms |
| Read write | 3.96 ms | 6.19 ms |
| New-Order | 7 ms | 11 ms |

The wodenbase sysbench workloads recorded zero errors and zero reconnects.
BenchmarkSQL recorded zero transaction errors and passed all eight business
consistency checks.

| Loading workload | wodenbase | MySQL | Speedup |
| --- | ---: | ---: | ---: |
| TPC-H SF=10 import | 25.346 s | 370.317 s | **14.61x** |
| sysbench prepare, 100M rows | 79.436 s | 145.381 s | **1.83x** |

TPC-H import timed the eight `LOAD DATA LOCAL INFILE` uploads and their durable
commits. Secondary-index creation and ANALYZE ran afterward. sysbench prepare
also timed secondary-index creation.

## Per-query comparison

TPC-H reports the median of three timed runs after one warmup per query.
TPC-DS reports one execution per query file. Table row counts were verified
against the generated input before queries ran. The 24 TPC-DS input files at
each scale matched the archived input hashes.

Result comparison rounds numeric values to four decimal places.
The TPC-H check compares each execution against the repository's expected
results and checks stability across all four executions. SF=10 Q11 uses a
scale-adjusted threshold, so its result was independently computed from the
generated table files. TPC-DS compares normalized row multisets against
archived MySQL 8.0.46 result hashes from
November 17. The November MySQL run timed out on SF=10 Q8, so the check uses
the archived October PostgreSQL result, which agrees with the archived
November wodenbase result. Timing ratios use unrounded wodenbase measurements and
the December MySQL figures at their published precision. Aggregate MySQL times
reuse the published totals when the verified subset covers the whole historical
set. Smaller subsets sum the published per-query times.

The query tables show seconds. `Timeout` marks the 600-second TPC-H or
300-second TPC-DS limit. `Error` marks an execution failure. A ratio below 1x
favors MySQL. TPC-DS restarts the test instance after a failed execution.

<details>
<summary>TPC-H — all 22 queries, SF=1 and SF=10</summary>

| Query | SF=1 wodenbase (s) | SF=1 MySQL (s) | Speedup | SF=10 wodenbase (s) | SF=10 MySQL (s) | Speedup |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Q1 | 0.164 | 8.793 | **53.59x** | 2.405 | 104.582 | **43.49x** |
| Q2 | 0.036 | 0.087 | **2.39x** | 0.139 | 0.887 | **6.38x** |
| Q3 | 0.102 | 1.365 | **13.43x** | 2.610 | 80.012 | **30.66x** |
| Q4 | 0.054 | 0.317 | **5.85x** | 4.896 | 18.974 | **3.88x** |
| Q5 | 0.094 | 0.868 | **9.24x** | 2.732 | 13.174 | **4.82x** |
| Q6 | 0.061 | 1.553 | **25.44x** | 0.810 | 34.452 | **42.55x** |
| Q7 | 0.124 | 1.494 | **12.03x** | 2.377 | 277.904 | **116.91x** |
| Q8 | 0.100 | 2.010 | **20.07x** | 3.432 | 67.309 | **19.61x** |
| Q9 | 0.239 | 1.608 | **6.74x** | 5.298 | 229.031 | **43.23x** |
| Q10 | 0.165 | 1.198 | **7.27x** | 7.828 | 33.521 | **4.28x** |
| Q11 | 0.034 | 0.127 | **3.77x** | 0.265 | 2.304 | **8.71x** |
| Q12 | 0.140 | 2.215 | **15.86x** | 4.093 | 44.189 | **10.80x** |
| Q13 | 0.083 | 2.898 | **34.82x** | 0.977 | 42.096 | **43.09x** |
| Q14 | 0.059 | 0.249 | **4.21x** | 1.704 | 11.826 | **6.94x** |
| Q15 | 0.046 | 0.557 | **12.20x** | 0.578 | 24.956 | **43.16x** |
| Q16 | 0.136 | 0.315 | **2.32x** | 0.551 | 2.613 | **4.74x** |
| Q17 | 0.013 | 0.239 | **18.68x** | 0.176 | 2.768 | **15.76x** |
| Q18 | 0.062 | 2.027 | **32.66x** | 1.335 | 76.486 | **57.28x** |
| Q19 | 0.026 | 0.104 | **4.00x** | 0.271 | 1.437 | **5.31x** |
| Q20 | 0.108 | 0.213 | **1.97x** | 3.764 | 29.349 | **7.80x** |
| Q21 | 0.237 | 1.176 | **4.97x** | 4.661 | 116.728 | **25.04x** |
| Q22 | 0.022 | 0.138 | **6.21x** | 0.131 | 1.417 | **10.86x** |

</details>

<details>
<summary>TPC-DS — all 99 query files, SF=1 and SF=10</summary>

| Query | SF=1 wodenbase (s) | SF=1 MySQL (s) | Speedup | SF=10 wodenbase (s) | SF=10 MySQL (s) | Speedup |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Q1 | 0.062 | 40.579 | **658.38x** | 0.497 | Timeout | — |
| Q2 | 0.240 | Error | — | 2.694 | Error | — |
| Q3 | 0.025 | 0.015 | 0.60x | 0.142 | 0.056 | 0.40x |
| Q4 | 1.038 | 96.787 | **93.20x** | 9.731 | Timeout | — |
| Q5 | 0.068 | 14.218 | **209.41x** | 1.078 | 189.447 | **175.75x** |
| Q6 | 0.282 | 62.389 | **221.29x** | 2.855 | Timeout | — |
| Q7 | 0.178 | 3.501 | **19.68x** | 0.786 | 134.655 | **171.36x** |
| Q8 | 0.048 | 0.371 | **7.72x** | 0.108 | 207.080 | **1918.60x** |
| Q9 | 0.139 | 5.438 | **39.14x** | 1.275 | 54.670 | **42.89x** |
| Q10 | 0.077 | 0.095 | **1.23x** | 0.527 | 20.021 | **37.98x** |
| Q11 | 0.537 | 66.041 | **122.94x** | 5.276 | Timeout | — |
| Q12 | 0.041 | 0.050 | **1.23x** | 0.308 | 3.518 | **11.43x** |
| Q13 | 0.130 | 2.018 | **15.53x** | 0.832 | 104.089 | **125.17x** |
| Q14 | 1.514 | Error | — | 12.292 | Error | — |
| Q15 | 0.081 | 0.380 | **4.68x** | 0.392 | 5.983 | **15.26x** |
| Q16 | 0.041 | 1.108 | **26.78x** | 0.257 | 16.320 | **63.38x** |
| Q17 | 0.182 | 0.666 | **3.66x** | 1.787 | 124.752 | **69.80x** |
| Q18 | 0.127 | 0.926 | **7.27x** | 0.803 | 20.532 | **25.57x** |
| Q19 | 0.063 | 0.590 | **9.34x** | 0.648 | 4.877 | **7.53x** |
| Q20 | 0.048 | 0.086 | **1.80x** | 0.366 | 5.018 | **13.70x** |
| Q21 | 0.150 | 0.283 | **1.88x** | 0.510 | 4.250 | **8.33x** |
| Q22 | 0.194 | 6.049 | **31.10x** | 1.662 | 100.621 | **60.54x** |
| Q23 | 0.739 | Error | — | 11.307 | Error | — |
| Q24 | 0.086 | 0.065 | 0.75x | 0.661 | 35.490 | **53.72x** |
| Q25 | 0.141 | 0.420 | **2.99x** | 0.533 | 5.061 | **9.49x** |
| Q26 | 0.184 | 5.432 | **29.46x** | 0.926 | 76.503 | **82.62x** |
| Q27 | 0.112 | 3.311 | **29.47x** | 0.851 | 59.025 | **69.35x** |
| Q28 | 0.182 | 4.482 | **24.58x** | 2.141 | 44.764 | **20.90x** |
| Q29 | 0.133 | 0.136 | **1.02x** | 0.506 | 4.564 | **9.02x** |
| Q30 | 0.041 | 0.103 | **2.52x** | 0.198 | 4.334 | — |
| Q31 | 0.076 | 27.166 | **359.27x** | 0.597 | Timeout | — |
| Q32 | 0.018 | 0.027 | **1.52x** | 0.201 | 4.494 | **22.33x** |
| Q33 | 0.058 | 0.215 | **3.72x** | 0.507 | 8.846 | **17.44x** |
| Q34 | 0.057 | 1.677 | **29.19x** | 0.334 | 52.908 | **158.23x** |
| Q35 | 0.154 | 12.044 | **78.25x** | 1.131 | 90.375 | **79.91x** |
| Q36 | 0.111 | 3.110 | **27.94x** | 0.655 | 67.353 | **102.80x** |
| Q37 | 0.022 | 0.006 | 0.27x | 0.043 | 0.074 | **1.73x** |
| Q38 | 0.246 | 2.886 | **11.73x** | 2.405 | 108.747 | **45.22x** |
| Q39 | 0.384 | 4.460 | **11.62x** | 4.515 | 78.176 | **17.32x** |
| Q40 | 0.047 | 0.121 | **2.57x** | 0.201 | 59.665 | **296.18x** |
| Q41 | 0.014 | 1.233 | **85.29x** | 0.035 | 65.266 | **1882.27x** |
| Q42 | 0.026 | 0.033 | **1.26x** | 0.661 | 10.892 | **16.48x** |
| Q43 | 0.083 | 11.913 | **144.11x** | 0.461 | 60.795 | **132.00x** |
| Q44 | 0.171 | 1.611 | **9.43x** | 0.926 | 4.318 | **4.66x** |
| Q45 | 0.079 | 0.118 | **1.49x** | 0.682 | 6.863 | **10.06x** |
| Q46 | 0.106 | 2.065 | **19.54x** | 0.600 | 37.499 | **62.55x** |
| Q47 | 0.583 | 15.713 | **26.96x** | 2.366 | 196.125 | **82.90x** |
| Q48 | 0.159 | 1.561 | **9.84x** | 0.942 | 87.028 | **92.35x** |
| Q49 | 0.056 | Error | — | 1.480 | Error | — |
| Q50 | 0.046 | 0.094 | **2.04x** | 0.499 | 0.964 | **1.93x** |
| Q51 | 1.153 | Error | — | 13.439 | Error | — |
| Q52 | 0.029 | 0.054 | **1.83x** | 0.260 | 6.497 | **24.99x** |
| Q53 | 0.066 | 0.631 | **9.56x** | 0.353 | 2.771 | **7.85x** |
| Q54 | 0.050 | Error | — | 0.369 | Error | — |
| Q55 | 0.031 | 0.051 | **1.67x** | 0.357 | 6.258 | **17.55x** |
| Q56 | 0.052 | 0.562 | **10.77x** | 0.502 | 8.134 | **16.21x** |
| Q57 | 0.286 | 9.671 | **33.79x** | 1.551 | 108.840 | **70.17x** |
| Q58 | 0.093 | 0.127 | **1.37x** | 0.561 | 1.168 | **2.08x** |
| Q59 | 0.150 | 5.955 | **39.57x** | 1.229 | 63.600 | **51.76x** |
| Q60 | 0.059 | 0.861 | **14.59x** | 0.617 | 10.635 | **17.23x** |
| Q61 | 0.039 | 0.008 | 0.21x | 0.022 | 0.008 | 0.36x |
| Q62 | 0.038 | 0.705 | **18.68x** | 0.306 | 12.288 | **40.09x** |
| Q63 | 0.061 | 0.263 | **4.28x** | 0.338 | 2.723 | **8.06x** |
| Q64 | 0.976 | 0.688 | 0.70x | 3.407 | 17.143 | **5.03x** |
| Q65 | 0.089 | 2.991 | **33.59x** | 2.660 | 96.877 | **36.42x** |
| Q66 | 0.114 | 1.636 | **14.39x** | 0.979 | 81.765 | **83.54x** |
| Q67 | 0.452 | 6.600 | **14.60x** | 18.954 | 195.308 | **10.30x** |
| Q68 | 0.090 | 0.535 | **5.98x** | 0.526 | 32.076 | **60.95x** |
| Q69 | 0.072 | 0.216 | **3.01x** | 0.625 | 39.056 | **62.52x** |
| Q70 | 0.096 | 3.690 | **38.32x** | 0.786 | 208.308 | **264.95x** |
| Q71 | 0.070 | 0.529 | **7.51x** | 0.665 | 16.815 | **25.27x** |
| Q72 | 0.324 | 1.490 | **4.60x** | 4.776 | 45.627 | **9.55x** |
| Q73 | 0.042 | 0.487 | **11.48x** | 0.329 | 51.545 | **156.70x** |
| Q74 | 0.378 | 9.404 | **24.86x** | 3.799 | 224.622 | **59.12x** |
| Q75 | 0.343 | 2.976 | **8.68x** | 6.313 | 38.687 | **6.13x** |
| Q76 | 0.083 | 0.906 | **10.91x** | 1.721 | 18.295 | **10.63x** |
| Q77 | 0.083 | 0.329 | **3.96x** | 1.141 | 15.034 | **13.17x** |
| Q78 | 0.832 | 23.153 | **27.83x** | 5.640 | 287.497 | **50.98x** |
| Q79 | 0.100 | 3.972 | **39.84x** | 0.699 | 134.281 | **192.02x** |
| Q80 | 0.118 | 0.542 | **4.61x** | 0.758 | 10.122 | **13.35x** |
| Q81 | 0.046 | 0.169 | **3.67x** | 0.421 | 15.469 | — |
| Q82 | 0.097 | 0.021 | 0.22x | 0.133 | 2.276 | **17.05x** |
| Q83 | 0.095 | 0.039 | 0.41x | 0.492 | 0.537 | **1.09x** |
| Q84 | 0.049 | 0.012 | 0.25x | 0.098 | 0.200 | **2.04x** |
| Q85 | 0.204 | 0.190 | 0.93x | 0.493 | 5.200 | **10.55x** |
| Q86 | 0.034 | 0.638 | **18.50x** | 0.262 | 15.430 | **58.91x** |
| Q87 | 0.277 | 2.836 | **10.23x** | 2.715 | 108.347 | **39.91x** |
| Q88 | 0.140 | 1.809 | **12.92x** | 3.579 | 154.445 | **43.15x** |
| Q89 | 0.081 | 0.795 | **9.78x** | 1.471 | 117.942 | **80.15x** |
| Q90 | 0.070 | 1.526 | **21.89x** | 0.631 | 16.333 | **25.87x** |
| Q91 | 0.061 | 0.017 | 0.28x | 0.174 | 2.055 | **11.82x** |
| Q92 | 0.020 | 0.096 | **4.87x** | 0.197 | 0.143 | 0.73x |
| Q93 | 0.052 | 0.047 | 0.91x | 0.650 | 0.634 | 0.98x |
| Q94 | 0.039 | 0.429 | **11.04x** | 0.465 | 7.023 | **15.12x** |
| Q95 | 0.044 | 4.748 | **107.58x** | 0.301 | 161.440 | **536.41x** |
| Q96 | 0.040 | 0.122 | **3.06x** | 0.563 | 19.334 | **34.33x** |
| Q97 | 0.210 | Error | — | 2.532 | Error | — |
| Q98 | 0.070 | 0.298 | **4.23x** | 0.589 | 3.468 | **5.89x** |
| Q99 | 0.055 | 1.879 | **34.31x** | 0.293 | 81.903 | **279.15x** |

</details>

## Test conditions

- wodenbase ran on a 16-vCPU Intel Xeon Platinum 8369B test server with
  Ubuntu 24.04 x86-64 and NVMe storage (ext4). Clients connected over loopback
  without TLS.
  The build used Rust 1.95.0, `cargo zigbuild --locked --release --target
  x86_64-unknown-linux-gnu.2.17 --features tools --bin wodenbase --bin
  wodenbase-backup`, and the repository's release profile (LTO disabled,
  16 codegen units), from
  [`b91c2114`](https://github.com/yzsind/wodenbase/commit/b91c21149558e83a2b56c9c7e9ea6783519fb452).
- Binary SHA-256: `15bde8f585a182af7b46094e3643b2b09bf2df4f85c64cdc06d66aa9c31eddff`.
  The binary matched the release build manifest before and after testing.
- Each instance had a 10 GiB cgroup memory limit, zero swap, and an 8 GiB
  wodenbase memory target. The tests used READ COMMITTED, synchronous durable
  commits, and disabled MySQL-format binlogging. Analytics ran with automatic
  zone maps and a query parallel degree of 16. Transactional suites disabled
  zone maps. The spill-volume reserve was 1% on the test server. All wodenbase
  test instances finished without cgroup OOM events. The historical MySQL figures
  used a 16-vCPU host, 10 GiB cgroup limit, 8 GiB InnoDB buffer pool, READ
  COMMITTED, synchronous durable commits, and disabled binlogging.
- sysbench 1.0.20 used ten tables of ten million rows, prepared statements,
  and the `special` access distribution with seed 20261023. Performance Schema
  was disabled. Each workload used a 60-second warmup and one 600-second
  measurement.
- BenchmarkSQL 5.1 used MySQL Connector/J 8.0.16 and a New-Order, Payment,
  Order-Status, Delivery, and Stock-Level mix of 45/43/4/4/4. Performance Schema
  was enabled for wodenbase. BenchmarkSQL ran a 120-second warmup and a
  600-second measurement. New-Order throughput counts commits inside that
  window, excluding expected rollbacks and transactions that finished during
  drain. P95 uses the New-Order attempts inside the measurement window.

Engine memory management, cache state, and measurement dates differ.
These workload timings have no confidence intervals. TPC-derived
measurements are unaudited.
