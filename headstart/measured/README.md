# What was measured, and how

Every table that [`headstart/bench/run`](../bench/run) printed, and beside this page every single wake as the scripts wrote it down:

| | Server | Pool | virtax | Measured |
|---|---|---|---|---|
| [`boxd`](boxd) | nested, 8 processors, 32 GB | the stand-in bucket, on a second server | 0.1.22 | 27 December |
| [`boxd-one-server`](boxd-one-server) | the same | the stand-in bucket, on the same server | 0.1.22 | 27 December |
| [`s3`](s3) | EC2 `m8i.2xlarge`, 8 processors, 32 GB | Amazon S3 | 0.1.22 | 27 December |
| [`s3-express`](s3-express) | the same | S3 Express One Zone | 0.1.22 | 27 December |
| [`arm64`](arm64) | EC2 `c6gd.metal`, 64 cores, 128 GB, not nested | Amazon S3 | 0.1.20 | 26 December |

In the tables a time without a "slowest" beside it is that of a single wake. All others are medians.

**The server** was a machine of [boxd](https://boxd.sh). virtax's machines, of two processors each, were nested in it, and a page
fault costs more there than on bare metal.

**The stand-in bucket** is virtax's own S3 server for tests behind its own proxy. It answers as virtax's own benchmarks model S3
(20 ms to the first byte at the median, 80 ms at the 99th percentile, 96 MiB/s for a connection), and carries at most 10 Gbit/s.
It ran on a second such machine (`headstart/bench/bucket at`).

**Before a machine slept for the first time,** the program in it had worked with its 2,000 pages for six seconds.

**Three versions were measured on 27 December.** They differ only in how the worker tells that a machine has settled after
its boot ([step 4 of "How it works"](../../README.md#how-it-works)), which matters for the first wake after a boot and for copies of a
machine that never slept:

1. The first: everything on Amazon S3 and S3 Express One Zone, and with the stand-in the later wakes, the later visitors, the cache and
   the drills.
2. The second: with the stand-in, the first wakes after a boot, the first visitors and the copies. The machine of 2 GiB had not
   settled within its six seconds there. A settled machine was allowed a tenth of a processor, and an idle one takes more than
   that now and then.
3. The third, which allows it a quarter, is the one published here: the two hours of `headstart/bench/soak`, and a run on a single
   server with the bucket on it. In that run three machines of 2 GiB had read their 2,000 pages 0.85, 1.08 and 1.73 s after their first
   wake. The slowest had again not settled in time, as one second in which it is not quiet has the count begin anew. Two
   of 8 GiB had done their first command after 0.54 and 0.71 s, their first visitors had the page after 0.67 and 0.77 s, and the last
   of seven copies answered after 1.37 s.

**To repeat it:** `headstart/bench/run 5 1:640 2:1536 4:3072 8:6144` prints these tables; the largest is `headstart/bench/wakes`'s, with `16:12288`.

**What the pages read back show.** After each wake every page that the test program had filled was read back. `headstart/bench/wakes`
writes nothing between two sleeps, so it would show a page that is missing, torn or another's, and not one that is out of date.
The drills, the soak and `headstart/bench/back` write 20,000 pages anew before each sleep, and would show that too.

## With the stand-in bucket

| Machine woken from the bucket | | virtax 0.1.22 | Headstart | |
|---|---|---|---|---|
| **1 GiB**, 0.6 GiB of it full | first command | 1.18 s (slowest 1.42 s) | **0.29 s** (slowest 0.39 s) | 4x |
|  | 2,000 pages it works with read | 1.27 s (slowest 1.51 s) | **0.44 s** (slowest 0.48 s) | 2.9x |
|  | the first wake after its boot: first command | 1.20 s | **0.41 s** | 2.9x |
|  | the first wake after its boot: those pages read | 1.29 s | **0.50 s** | 2.6x |
|  | all of its memory here | 1.00 s (slowest 1.27 s) | 1.11 s (slowest 1.31 s) | 0.9x |
|  | every page read | 6.12 s (slowest 6.48 s) | **5.19 s** (slowest 5.57 s) | 1.2x |
| **2 GiB**, 1.5 GiB of it full | first command | 2.38 s (slowest 2.53 s) | **0.31 s** (slowest 0.32 s) | 7.7x |
|  | 2,000 pages it works with read | 2.49 s (slowest 2.63 s) | **0.45 s** (slowest 0.47 s) | 5.6x |
|  | the first wake after its boot: first command | 2.09 s | **0.36 s** | 5.8x |
|  | the first wake after its boot: those pages read | 2.20 s | **1.76 s** | 1.3x |
|  | all of its memory here | 2.23 s (slowest 2.37 s) | 2.19 s (slowest 2.41 s) | 1x |
|  | every page read | 14.17 s (slowest 14.46 s) | **12.06 s** (slowest 12.35 s) | 1.2x |
| **4 GiB**, 3.0 GiB of it full | first command | 4.56 s (slowest 4.93 s) | **0.38 s** (slowest 0.39 s) | 11.9x |
|  | 2,000 pages it works with read | 4.68 s (slowest 5.07 s) | **0.54 s** (slowest 0.58 s) | 8.6x |
|  | the first wake after its boot: first command | 4.46 s | **0.51 s** | 8.7x |
|  | the first wake after its boot: those pages read | 4.61 s | **0.64 s** | 7.2x |
|  | all of its memory here | 4.41 s (slowest 4.76 s) | 3.91 s (slowest 4.68 s) | 1.1x |
|  | every page read | 28.19 s (slowest 29.17 s) | **24.11 s** (slowest 24.42 s) | 1.2x |
| **8 GiB**, 6.0 GiB of it full | first command | 7.94 s (slowest 8.26 s) | **0.43 s** (slowest 0.55 s) | 18.6x |
|  | 2,000 pages it works with read | 8.09 s (slowest 8.41 s) | **0.63 s** (slowest 0.72 s) | 12.8x |
|  | the first wake after its boot: first command | 8.60 s (slowest 9.51 s) | **0.64 s** (slowest 0.89 s) | 13.5x |
|  | the first wake after its boot: those pages read | 8.75 s (slowest 9.67 s) | **0.83 s** (slowest 1.05 s) | 10.6x |
|  | all of its memory here | 7.76 s (slowest 8.10 s) | 6.90 s (slowest 7.87 s) | 1.1x |
|  | every page read | 55.67 s (slowest 55.80 s) | **47.79 s** (slowest 49.61 s) | 1.2x |
| **16 GiB**, 12.0 GiB of it full | first command | 13.12 s (slowest 15.69 s) | **0.36 s** (slowest 0.47 s) | 36x |
|  | 2,000 pages it works with read | 13.27 s (slowest 15.84 s) | **0.61 s** (slowest 0.70 s) | 22x |
|  | the first wake after its boot: first command | 18.76 s | **0.55 s** | 34x |
|  | the first wake after its boot: those pages read | 18.90 s | **0.72 s** | 26x |
|  | all of its memory here | 12.97 s (slowest 15.46 s) | 13.95 s (slowest 14.22 s) | 0.9x |
|  | every page read | 105.44 s (slowest 108.13 s) | 94.30 s (slowest 99.80 s) | 1.1x |

34 wakes of virtax 0.1.22 and 34 of Headstart. 85.3 million pages were read back after them, and all of them were as written.

| Machines started at once from one capture | | virtax 0.1.22 | Headstart | |
|---|---|---|---|---|
| **7 of 8 GiB**, 6.0 GiB full | the first answers | 7.15 s (slowest 8.49 s) | **0.70 s** (slowest 0.77 s) | 10.2x |
|  | the last answers | 7.46 s (slowest 8.99 s) | **0.90 s** (slowest 0.94 s) | 8.3x |
|  | each has read 2,000 pages | 7.71 s (slowest 9.24 s) | **1.24 s** (slowest 1.25 s) | 6.2x |

70 machines were started so. One of each round read every page of its memory, and all of them were as written.

| A cache that 10 requests a second come to from its wake on | | virtax 0.1.22 | Headstart | |
|---|---|---|---|---|
| **8 GiB**, 6.0 GiB of keys | the first request is answered after | 7.10 s (slowest 8.95 s) | **0.50 s** (slowest 0.79 s) | 14.1x |
|  | a request of the first 5 seconds waits | 4.93 s (slowest 8.95 s) | **26.2 ms** (slowest 0.79 s) | 188x |

Every answer was as written.

| Somebody opens a page that a hibernated machine serves, through virtax's own ingress node | virtax 0.1.22 | Headstart | |
|---|---|---|---|
| **8 GiB**, 6.0 GiB of it full: the visitor has the page after | 7.58 s (slowest 7.62 s) | **0.47 s** (slowest 0.48 s) | 16.3x |
| the same at the first wake after its boot | 8.22 s (slowest 9.16 s) | **0.65 s** (slowest 0.72 s) | 12.6x |
| **16 GiB**, 12.0 GiB of it full: the visitor has the page after | an error after 10.0 s | **0.47 s** (slowest 0.51 s) |  |
| the same at the first wake after its boot | an error after 10.0 s | **0.45 s** |  |

| The storage server is killed once the first of the memory is here | First command after the wake | Pages wrong |
|---|---|---|
| virtax 0.1.22 | 10.710 s | 0 |
| Headstart | 3.091 s | 0 |

## Amazon S3

This server was an instance of EC2 in Frankfurt with Linux 7.0, and the pool a bucket of Amazon S3 in the same region.
`headstart/bench/run` is the same: it takes the bucket that `headstart/bench/bucket real` named before. In its 34 wakes, the six of a
machine of 16 GiB among them, Headstart brought back 42.7 million pages, none of them wrong.

The stand-in is close to it, but more even: it has none of the answers that come 200 or 600 ms late. virtax's own tool for that
(`bucket-real` in `worker/storage/bucket/harness`) found this bucket to take 23 ms to the first byte, 32 to 45 ms at the 99th
percentile, and to carry 90 MiB/s on a connection (26 December).

The machine of 16 GiB, 12 GiB of it full, is not in the table: its first command was done after 7.81 s on virtax 0.1.22 and
**0.32 s** on Headstart (medians of 5 wakes; slowest 8.22 and 0.49 s).

| Machine woken from the bucket | | virtax 0.1.22 | Headstart | |
|---|---|---|---|---|
| **1 GiB**, 0.6 GiB of it full | first command | 0.78 s (slowest 1.64 s) | **0.31 s** (slowest 0.40 s) | 2.5x |
|  | 2,000 pages it works with read | 0.84 s (slowest 1.70 s) | **0.41 s** (slowest 0.51 s) | 2x |
|  | the first wake after its boot: first command | 0.96 s | **0.38 s** | 2.5x |
|  | the first wake after its boot: those pages read | 1.03 s | **0.48 s** | 2.2x |
|  | all of its memory here | 0.67 s (slowest 1.53 s) | 0.72 s (slowest 0.78 s) | 0.9x |
|  | every page read | 2.00 s (slowest 2.87 s) | **1.70 s** (slowest 1.81 s) | 1.2x |
| **2 GiB**, 1.5 GiB of it full | first command | 1.59 s (slowest 2.02 s) | **0.25 s** (slowest 0.27 s) | 6.4x |
|  | 2,000 pages it works with read | 1.66 s (slowest 2.10 s) | **0.41 s** (slowest 0.51 s) | 4.1x |
|  | the first wake after its boot: first command | 1.37 s | **0.38 s** | 3.6x |
|  | the first wake after its boot: those pages read | 1.45 s | **0.54 s** | 2.7x |
|  | all of its memory here | 1.47 s (slowest 1.91 s) | **1.26 s** (slowest 1.33 s) | 1.2x |
|  | every page read | 4.53 s (slowest 4.93 s) | **3.65 s** (slowest 3.74 s) | 1.2x |
| **4 GiB**, 3.0 GiB of it full | first command | 2.40 s (slowest 2.51 s) | **0.26 s** (slowest 0.37 s) | 9.3x |
|  | 2,000 pages it works with read | 2.49 s (slowest 2.60 s) | **0.45 s** (slowest 0.56 s) | 5.5x |
|  | the first wake after its boot: first command | 2.36 s | **0.33 s** | 7.2x |
|  | the first wake after its boot: those pages read | 2.45 s | **0.49 s** | 5x |
|  | all of its memory here | 2.28 s (slowest 2.40 s) | 2.38 s (slowest 2.44 s) | 1x |
|  | every page read | 8.18 s (slowest 8.29 s) | **7.11 s** (slowest 7.20 s) | 1.2x |
| **8 GiB**, 6.0 GiB of it full | first command | 4.19 s (slowest 4.21 s) | **0.32 s** (slowest 0.53 s) | 13x |
|  | 2,000 pages it works with read | 4.30 s (slowest 4.32 s) | **0.55 s** (slowest 0.69 s) | 7.8x |
|  | the first wake after its boot: first command | 4.17 s (slowest 4.36 s) | **0.51 s** (slowest 0.72 s) | 8.3x |
|  | the first wake after its boot: those pages read | 4.28 s (slowest 4.47 s) | **0.69 s** (slowest 0.91 s) | 6.2x |
|  | all of its memory here | 4.08 s (slowest 4.10 s) | 4.37 s (slowest 4.56 s) | 0.9x |
|  | every page read | 15.70 s (slowest 15.84 s) | **13.62 s** (slowest 13.83 s) | 1.2x |

28 wakes of virtax 0.1.22 and 28 of Headstart. 47.6 million pages were read back after them, and all of them were as written.

| Machines started at once from one capture | | virtax 0.1.22 | Headstart | |
|---|---|---|---|---|
| **7 of 8 GiB**, 6.0 GiB full | the first answers | 4.34 s (slowest 4.45 s) | **0.71 s** (slowest 1.02 s) | 6.1x |
|  | the last answers | 4.55 s (slowest 4.65 s) | **0.92 s** (slowest 1.16 s) | 4.9x |
|  | each has read 2,000 pages | 4.69 s (slowest 4.79 s) | **1.20 s** (slowest 1.51 s) | 3.9x |

70 machines were started so. One of each round read every page of its memory, and all of them were as written.

| A cache that 10 requests a second come to from its wake on | | virtax 0.1.22 | Headstart | |
|---|---|---|---|---|
| **8 GiB**, 6.0 GiB of keys | the first request is answered after | 4.18 s (slowest 4.38 s) | **0.43 s** (slowest 0.53 s) | 9.7x |
|  | a request of the first 5 seconds waits | 1.76 s (slowest 4.38 s) | **2.3 ms** (slowest 0.53 s) | 781x |

Every answer was as written.

| Somebody opens a page that a hibernated machine serves, through virtax's own ingress node | virtax 0.1.22 | Headstart | |
|---|---|---|---|
| **8 GiB**, 6.0 GiB of it full: the visitor has the page after | 4.26 s (slowest 4.36 s) | **0.46 s** (slowest 0.54 s) | 9.2x |
| the same at the first wake after its boot | 4.24 s (slowest 4.26 s) | **0.60 s** (slowest 0.64 s) | 7.1x |

| The storage server is killed once the first of the memory is here | First command after the wake | Pages wrong |
|---|---|---|
| virtax 0.1.22 | 7.484 s | 0 |
| Headstart | 2.971 s | 0 |

| While the memory of a machine was still coming | What came of it | Pages wrong |
|---|---|---|
| Storage server killed | it ran on | 0 |
| Worker killed | it ran on | 0 |
| Both killed | it ran on | 0 |
| Storage server gone for 10 s | it ran on | 0 |
| Hibernated again at once | it woke with all of its memory | 0 |
| Captured, and a second machine started from that: the second one | it has all of the memory | 0 |
| The one that was captured | it ran on | 0 |

## S3 Express One Zone

The same server, with a bucket of S3 Express One Zone in its own zone. Only wakes were measured.

| Machine woken from the bucket | | virtax 0.1.22 | Headstart | |
|---|---|---|---|---|
| **1 GiB**, 0.6 GiB of it full | first command | 0.73 s (slowest 0.83 s) | **0.31 s** (slowest 0.51 s) | 2.4x |
|  | 2,000 pages it works with read | 0.80 s (slowest 0.90 s) | **0.43 s** (slowest 0.62 s) | 1.8x |
|  | the first wake after its boot: first command | 0.61 s | **0.33 s** | 1.9x |
|  | the first wake after its boot: those pages read | 0.67 s | **0.45 s** | 1.5x |
|  | all of its memory here | 0.62 s (slowest 0.72 s) | 0.69 s (slowest 0.84 s) | 0.9x |
|  | every page read | 1.97 s (slowest 2.09 s) | 1.72 s (slowest 1.81 s) | 1.1x |
| **2 GiB**, 1.5 GiB of it full | first command | 1.30 s (slowest 1.74 s) | **0.20 s** (slowest 0.22 s) | 6.5x |
|  | 2,000 pages it works with read | 1.37 s (slowest 1.81 s) | **0.32 s** (slowest 0.34 s) | 4.3x |
|  | the first wake after its boot: first command | 1.25 s | **0.35 s** | 3.6x |
|  | the first wake after its boot: those pages read | 1.32 s | **0.49 s** | 2.7x |
|  | all of its memory here | 1.19 s (slowest 1.61 s) | 1.19 s (slowest 1.30 s) | 1x |
|  | every page read | 4.20 s (slowest 4.60 s) | **3.51 s** (slowest 3.51 s) | 1.2x |
| **4 GiB**, 3.0 GiB of it full | first command | 2.23 s (slowest 2.43 s) | **0.19 s** (slowest 0.26 s) | 11.7x |
|  | 2,000 pages it works with read | 2.33 s (slowest 2.52 s) | **0.39 s** (slowest 0.41 s) | 6x |
|  | the first wake after its boot: first command | 2.72 s | **0.25 s** | 10.8x |
|  | the first wake after its boot: those pages read | 2.81 s | **0.40 s** | 7x |
|  | all of its memory here | 2.13 s (slowest 2.33 s) | 2.25 s (slowest 2.35 s) | 0.9x |
|  | every page read | 8.02 s (slowest 8.20 s) | **6.70 s** (slowest 6.75 s) | 1.2x |
| **8 GiB**, 6.0 GiB of it full | first command | 4.01 s (slowest 4.12 s) | **0.22 s** (slowest 0.23 s) | 18.4x |
|  | 2,000 pages it works with read | 4.11 s (slowest 4.23 s) | **0.38 s** (slowest 0.41 s) | 11x |
|  | the first wake after its boot: first command | 3.99 s | **0.32 s** | 12.6x |
|  | the first wake after its boot: those pages read | 4.10 s | **0.47 s** | 8.7x |
|  | all of its memory here | 3.90 s (slowest 4.00 s) | 4.21 s (slowest 4.31 s) | 0.9x |
|  | every page read | 15.54 s (slowest 15.67 s) | **13.05 s** (slowest 13.26 s) | 1.2x |

24 wakes of virtax 0.1.22 and 24 of Headstart. 35.0 million pages were read back after them, and all of them were as written.

## arm64, one day earlier and on virtax 0.1.20

This one was a bare-metal server of EC2, also in Frankfurt: 64 Neoverse N1 cores, Linux 7.0, and nothing nested. It was
measured on 26 December, while Headstart still stood on virtax 0.1.20, and has not been since. In its 24 wakes Headstart
brought back 17.5 million pages, none of them wrong. The host module was built there with the kernel's own compiler, and
passed its tests in machines of Ubuntu's arm64 kernel, but for one of virtax's own that has to hit a rare race within four
tries: that one failed as often on the module of the release.

What readies a machine for its next wake (step 4 again) came after these tables. So at the first wake after its boot the machine of
8 GiB started early, but had read its 2,000 pages no sooner than on the release. With the `true` ahead of its sleep alone, its first
command after a boot took 0.35 s there instead of 0.65 (two wakes each, by turns).

| Machine woken from the bucket | | virtax 0.1.20 | Headstart | |
|---|---|---|---|---|
| **1 GiB**, 0.6 GiB of it full | first command | 0.62 s (slowest 0.71 s) | **0.18 s** (slowest 0.21 s) | 3.4x |
|  | 2,000 pages it works with read | 0.65 s (slowest 0.73 s) | **0.24 s** (slowest 0.26 s) | 2.7x |
|  | the first wake after its boot: first command | 0.96 s | **0.35 s** | 2.7x |
|  | the first wake after its boot: those pages read | 0.99 s | **0.68 s** | 1.5x |
|  | all of its memory here | 0.53 s (slowest 0.62 s) | 0.55 s (slowest 0.65 s) | 1x |
|  | every page read | 0.98 s (slowest 1.05 s) | **0.64 s** (slowest 0.72 s) | 1.5x |
| **2 GiB**, 1.5 GiB of it full | first command | 1.06 s (slowest 1.20 s) | **0.20 s** (slowest 0.25 s) | 5.4x |
|  | 2,000 pages it works with read | 1.09 s (slowest 1.23 s) | **0.26 s** (slowest 0.32 s) | 4.1x |
|  | the first wake after its boot: first command | 0.98 s | **0.36 s** | 2.7x |
|  | the first wake after its boot: those pages read | 1.01 s | **0.70 s** | 1.4x |
|  | all of its memory here | 0.96 s (slowest 1.10 s) | 0.95 s (slowest 1.00 s) | 1x |
|  | every page read | 1.88 s (slowest 2.04 s) | **1.24 s** (slowest 1.29 s) | 1.5x |
| **4 GiB**, 3.0 GiB of it full | first command | 1.65 s (slowest 1.73 s) | **0.25 s** (slowest 0.36 s) | 6.5x |
|  | 2,000 pages it works with read | 1.68 s (slowest 1.76 s) | **0.32 s** (slowest 0.40 s) | 5.3x |
|  | the first wake after its boot: first command | 1.63 s | **0.60 s** | 2.7x |
|  | the first wake after its boot: those pages read | 1.66 s | 1.49 s | 1.1x |
|  | all of its memory here | 1.56 s (slowest 1.63 s) | 1.61 s (slowest 1.77 s) | 1x |
|  | every page read | 3.26 s (slowest 3.34 s) | **2.57 s** (slowest 2.58 s) | 1.3x |
| **8 GiB**, 6.0 GiB of it full | first command | 2.90 s (slowest 2.96 s) | **0.33 s** (slowest 0.40 s) | 8.7x |
|  | 2,000 pages it works with read | 2.94 s (slowest 2.99 s) | **0.40 s** (slowest 0.49 s) | 7.3x |
|  | the first wake after its boot: first command | 2.84 s | **0.52 s** | 5.4x |
|  | the first wake after its boot: those pages read | 2.87 s | 2.94 s | 1x |
|  | all of its memory here | 2.81 s (slowest 2.86 s) | 2.85 s (slowest 2.92 s) | 1x |
|  | every page read | 5.98 s (slowest 6.14 s) | **3.76 s** (slowest 4.04 s) | 1.6x |

24 wakes of virtax 0.1.20 and 24 of Headstart. 35.0 million pages were read back after them, and all of them were as written.

| Machines started at once from one capture | | virtax 0.1.20 | Headstart | |
|---|---|---|---|---|
| **8 of 8 GiB**, 6.0 GiB full | the first answers | 2.93 s (slowest 3.10 s) | **0.65 s** (slowest 1.01 s) | 4.5x |
|  | the last answers | 3.15 s (slowest 3.29 s) | **0.69 s** (slowest 1.12 s) | 4.6x |
|  | each has read 2,000 pages | 3.18 s (slowest 3.33 s) | 2.82 s (slowest 3.16 s) | 1.1x |
| | the template hibernated and woken once before: the first answers | - | **0.31 s** (slowest 0.43 s) | |
| | the last answers | - | **0.44 s** (slowest 0.46 s) | |
| | each has read 2,000 pages | - | **0.48 s** (slowest 0.50 s) | |

120 machines were started so. One of each round read every page of its memory, and all of them were as written.

| A cache that 10 requests a second come to from its wake on | | virtax 0.1.20 | Headstart | |
|---|---|---|---|---|
| **8 GiB**, 6.0 GiB of keys | the first request is answered after | 2.82 s (slowest 2.87 s) | **0.18 s** (slowest 0.56 s) | 16x |
|  | a request of the first 5 seconds waits | 0.37 s (slowest 2.87 s) | **0.5 ms** (slowest 0.56 s) | 731x |

Every answer was as written.

| The storage server is killed once the first of the memory is here | First command after the wake | Pages wrong |
|---|---|---|
| virtax 0.1.20 | none within 90 s | - |
| Headstart | 3.615 s | 0 |

| While the memory of a machine was still coming | What came of it | Pages wrong |
|---|---|---|
| Storage server killed | it ran on | 0 |
| Worker killed | it ran on | 0 |
| Both killed | it ran on | 0 |
| Storage server gone for 10 s | it ran on | 0 |
| Hibernated again at once | it woke with all of its memory | 0 |
| Captured, and a second machine started from that: the second one | it has all of the memory | 0 |
| The one that was captured | it ran on | 0 |
