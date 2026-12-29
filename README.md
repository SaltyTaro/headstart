# Headstart

**Virtax machines that start before their memory has arrived.**

[Watch it run (2:45)](https://youtu.be/TtqZABUUlUA): the same machines wake on virtax's release and on Headstart, and the storage server is killed halfway.

When a hibernated machine wakes on a server that doesn't have its memory, or a machine is started from a capture
there, [virtax](https://github.com/boxd-sh/virtax) 0.1.22 first brings *all* of that memory from the storage pool, and
starts the machine then. The bigger the machine, the longer the wait: 7.9 seconds for 6 GiB over a 10 Gbit/s network.

Headstart starts the machine as soon as the server knows *which* pages will come. A fault on a page still to come asks the
storage server for it and sleeps until it is there. What the machine touched first the last time comes first, and the rest
streams in behind while the machine already works. The price: until all of it is here, a few seconds, the machine depends on
the pool.

virtax's own [post on page faults](https://virtax.dev/blog/its-all-my-faults/) calls starting a machine before its memory
has arrived "the one thing in this post that the hypervisors above have and we do not". Headstart does it in virtax's own
kernel module, without userfaultfd.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="headstart/figures/one-wake-dark.svg">
  <img alt="A machine of 8 GiB wakes: virtax 0.1.22 answers once all of its memory is here, Headstart long before" src="headstart/figures/one-wake-light.svg">
</picture>

| | virtax 0.1.22 | Headstart |
|---|---|---|
| **A machine of 8 GiB, 6 GiB of it full,** wakes: its first command (`true`) is done after | 7.94 s | **0.43 s** |
| The same at its first wake since it booted | 8.60 s | **0.64 s** |
| A program in it has read the 2,000 pages it works with, the same ones as at its last wake, after | 8.09 s | **0.63 s** |
| A visitor opens a web page that it serves, and has it after | 7.58 s | **0.47 s** |
| The first visitor since it booted has it after | 8.22 s | **0.65 s** |
| Seven copies of it start at once from one capture: the last has done its first command after | 7.46 s | **0.90 s** |
| A Valkey cache in it gets 10 requests a second from its wake on: in the first 5 seconds the median one waits | 4.93 s | **26 ms** |
| and the unluckiest one | 8.95 s | **0.79 s** |
| It wakes on an instance of EC2, from Amazon S3 itself | 4.19 s | **0.32 s** |
| and from S3 Express One Zone, the faster kind | 4.01 s | **0.22 s** |
| It wakes on a bare-metal arm64 server of EC2, from Amazon S3 (measured on virtax 0.1.20) | 2.90 s | **0.33 s** |
| **A machine of 16 GiB, 12 GiB of it full,** wakes: its first command is done after | 13.12 s | **0.36 s** |
| A visitor opens a web page that it serves | error 502 after 10 s | **0.47 s** |

The figures are medians of 5 wakes or more; that of the unluckiest request is the worst of all wakes. Where nothing else is
said, the pool is a stand-in for S3 behind a 10 Gbit/s link. The machine woke on the server it had slept on, which had let go of
all its memory. After each of the 34 wakes of
Headstart from the stand-in, every page the test program had filled was read back: 42.7 million pages, none wrong. (Those
machines had not written between two sleeps. Whether an *older* copy of a page could turn up is what
[the drills](#when-something-breaks) test.) How each was measured, and every table: [`headstart/measured`](headstart/measured/README.md).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="headstart/figures/first-command-dark.svg">
  <img alt="Seconds from the wake to the first command, by the memory there is to bring: virtax 0.1.22 grows with it, Headstart does not" src="headstart/figures/first-command-light.svg">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="headstart/figures/cache-dark.svg">
  <img alt="How long each request to a cache waits: on virtax 0.1.22 until all of the machine's memory is here, on Headstart hardly at all" src="headstart/figures/cache-light.svg">
</picture>

## See it for yourself

It takes a machine you can throw away: x86-64 or arm64, `/dev/kvm`, a kernel of 6.17 or later, Debian's or Ubuntu's packages,
`sudo` without a password, 16 GB of memory and 24 GB of free disk. A new [boxd](https://boxd.sh) machine will do, or an
instance of EC2 with nested virtualization on.

```sh
git clone https://github.com/SaltyTaro/headstart && cd headstart
headstart/bench/run
```

It builds Headstart, installs virtax's own 0.1.22 release with virtax's own installer, and starts a stand-in for S3 beside it.
Then it wakes machines of 1 and 2 GiB on the release and on Headstart, breaks things while memory is on its way, and prints the
tables. With 4 processors and 16 GB that took 42 minutes, 6 of them for the build.

- The figures above are those of `headstart/bench/run 5 1:640 2:1536 4:3072 8:6144`, for which 32 GB of memory are enough.
- `headstart/bench/bucket real NAME REGION` beforehand has it use a bucket of Amazon S3, on an instance whose role may.
- `headstart/bench/cluster down` takes virtax off again. What it was built with stays.

[The same on a fresh GitHub runner](https://github.com/SaltyTaro/headstart/actions/workflows/headstart.yml), in public, with
every log.

## What is new here

This is an entry to the [virtax holiday hackathon](https://virtax.dev/hackathon/) by team Salty Taro. It is a fork of virtax
0.1.22, the newest release when it was measured, and all of Headstart was written during the hackathon. The first commit here,
tagged `virtax-0.1.22`, is that release as it is;
[everything after it](https://github.com/SaltyTaro/headstart/compare/virtax-0.1.22...main) is the entry:

| | |
|---|---|
| `worker/kernel/zig/Coming.zig`, `zig/fault.zig`, `c/waits.c` | pages still to come, and the faults that wait for them |
| `worker/kernel/zig/Trail.zig` | the order in which a machine touches its memory |
| `worker/storage/src/engine/turns.rs`, `pace.rs`, `memory.rs` | what is read next, and how much at once |
| `worker/storage/src/engine/gathered.rs` | packing what is touched first |
| `worker/bin/src/work/on_the_way.rs` | machines that run before their memory is here |
| `worker/bin/src/work/practice.rs`, `settling.rs` | what readies a machine's next wake, before its sleep and once it has loaded its data |
| `ingress/bin/src/proxy/wake.rs` | a fix for [a visitor who got an error](#found-on-the-way) |
| `headstart/bench`, `headstart/bucket` | the measurements, the drills and the stand-in bucket |
| `headstart/planted` | ten mistakes to plant in the kernel module, to see that the tests find them |
| `headstart/measured`, `headstart/figures` | every single wake that was measured, and the charts |

What only virtax's own GitHub page needs is left out: its release workflow, its pictures and its pull request form.
[virtax's README](https://github.com/boxd-sh/virtax/blob/v0.1.22/README.md) tells what virtax is.

## How it works

**1. The list first.** A saved layer of memory begins with its index: which pages it has. The storage server reads the
index of every layer the machine lies on, side by side, and tells the host module all pages that will come
(`worker/kernel/zig/Coming.zig`). That takes about one round trip to the bucket, and a second one where a layer is scattered
over more than some 16,000 runs.

**2. The machine starts.** The host module maps memory that isn't there yet. A page fault on a page still to come asks for
that page and waits for it alone. The other vCPUs run on. Where it was a program in the guest that touched the page, KVM's
asynchronous page faults let others run on the same vCPU meanwhile (on x86-64: for arm64 KVM has none). A miss costs one read
of 1 MiB, which is what a saved layer has a checksum for: about 35 ms from the stand-in bucket. The guest needs no changes.

**3. What it needs goes first.** The storage server reads in this order (`turns.rs`):

1. what a vCPU waits for;
2. what the machine touched first the last time;
3. what lies near a page it had to wait for;
4. the rest, the newest layer before the older ones.

What a vCPU waits for is asked for at once. All else shares one number of reads in flight for each pool, over all machines of
a server (`pace.rs`): a quarter more than it takes to keep the pool busy, since reads past that only make the page a vCPU
waits for come later. The server finds that number from how long its last reads took with more and with fewer in flight. When
a machine starts, the first few reads go out with little beside them, as they share the link with whatever is in flight.

On Amazon S3 itself, with the server's link full, one read in a hundred came 200 ms late or more: a lost packet, or a slow
answer. So a piece that a machine waits for is asked for again once it has taken twice as long as reads take at that moment,
and the first answer counts. The pieces it most likely needs next are asked for again too, but only a few at a time: where all
of them are late the pool is slow, and asking for everything twice would make it slower.

**4. Packed for the next time.** The host module notes the order in which a machine touches its pages after it starts
(`Trail.zig`). A machine that wakes has nothing mapped, so every page it uses faults, and the module sees it.

When the memory is saved again, the pages touched first go to the front of the newest layer, wherever in memory and in
whichever layer they lie (`gathered.rs`). With them go their neighbours, since no two starts touch exactly the same pages, and
the few pages the machine wrote last before it slept. So the first megabytes of the next start are the right ones: 2,000 pages
scattered over 6 GiB, which would be some 1,700 reads, arrive in one stream. The format of a saved layer doesn't change, so
virtax 0.1.22 and Headstart wake each other's machines (`headstart/bench/back`).

Two things ready a machine for its next wake:

- **Just before a sleep or a capture** the worker unmaps the machine's memory and has it run `true`, eight times at once
  (`practice.rs`). A new process is given the pages that the guest's kernel got back last, and which those are changes all the
  time. What `true` takes then, the first command takes at the wake. That helps whatever runs first: a small script of `ls`,
  `sort` and `awk` was done 0.66 s after the first wake of a machine of 4 GiB, and after 1.06 s without this (26 December, on
  virtax 0.1.20).
- **Once it has loaded its data** (`settling.rs`). The module notes the first 64 to 256 MiB that a machine touches. One that
  loads more than that before it gets to work would have nothing there but what it loaded. So the worker looks at such a machine
  once a second. When it has touched next to nothing new and kept no processor busy three times in a row, it has settled: its
  memory is unmapped, and what it works with from then on is noted afresh. Until its first sleep or capture that is done again
  whenever its notes are full and it has settled once more, but not sooner than 10 seconds after the first time, then 40, 160
  and 640. Without this the first visitor since a machine's boot waited 6.1 s for the page that later ones had after
  0.5 s. With it that visitor waits 0.7 s.

**What it costs where nothing is missing.** In virtax's own test of faults, `faults_scale_across_threads_and_memories`, four
kinds of faults over one memory and over four took between 2% less and 5% more time than on 0.1.22 (16 runs of each module by
turns, 256 MiB in each memory). A layer that was brought takes two bits of kernel memory for each page of its machine, as long
as it is there. The notes take at most 256 KiB for each machine, and as much in the worker once it has settled.

## What was hard

- **Every fault has to wait in the way it can.** virtax's fault path already lets go of its locks and is retried where it waits
  for room. A page still to come is waited for much longer, and by all that touches a machine's memory: a vCPU, KVM's own
  thread ahead of one, the storage server, a copy inside the kernel. Some may let go of their lock, some may not, some may not
  wait at all; and while one waits, its process may be killed, or other memory mapped in its place. A machine that waits for a
  pool that is gone can still be killed, and on x86 paused (`c/waits.c`).
- **KVM's thread always faults as for a write.** Served as one, a page that is only read would be copied into the machine's own
  layer. So that thread has the page brought and maps nothing, and the vCPU faults again itself (`zig/fault.zig`).
- **The storage server must not wait for itself.** It maps the guest's memory to copy what a disk reads into it, and it is also
  who brings that memory. So before such a copy it touches every page the copy will use, with no lock held
  (`vhost/request.rs`).
- **Nothing may mistake "still to come" for "not there".** Memory in virtax is a stack of copy-on-write layers: where
  the top one has no page, the one below counts. A late page read as a missing one would silently show the machine an
  older page. So reading a machine's memory and saving it tell the three states apart, and merging layers and moving a
  machine wait until all of the memory is here.
- **A machine that runs already can't be started again.** Before, a storage server that died in the middle of a wake
  cost at most that wake. Now it would cost a running machine its memory. So the worker watches what is still to come and orders
  it again, for as long as a machine lies on it, also after it was itself restarted.
- **Reading ahead can make things worse.** Ask the bucket for too much and the one page a vCPU waits for stands in
  line behind hundreds of megabytes nobody needs yet. How much is too much depends on a pool the storage server knows
  nothing of, and it has to find out in the first tenths of a second, when the machine needs its pages most.
- **Real S3 is less even than a model of it.** The first run against Amazon S3 went well on the whole and badly in single
  wakes. Traces showed why. Past the bandwidth that EC2 allows an instance packets are lost, and one read in a hundred came
  200 or 600 ms late, as long as TCP waits before it sends again. The controller went by the mean time of a read, took those for
  a slow bucket, and asked for more and more. Now it goes by the median, and a late piece that a machine needs is asked for
  again. On that day (26 December, on virtax 0.1.20) this took the machine of 4 GiB from 0.60 to 0.34 s at the median, and from
  0.87 to 0.38 s at worst.

## When something breaks

Each of these was done to a machine while memory was still on its way to it and a program in it was writing. Then every page
was read back. Before each sleep the program had written 20,000 pages all over its memory anew. It counts how often, and so does
the script, so that a page of an older layer, or all of an older memory, would show.

| While the memory of a machine was still coming | What came of it | Pages wrong |
|---|---|---|
| Storage server killed | it ran on | 0 |
| Worker killed | it ran on | 0 |
| Both killed | it ran on | 0 |
| Storage server gone for 10 s | it ran on | 0 |
| Bucket turns away 1 request in 20 and breaks off 1 in 50 | it ran on | 0 |
| Hibernated again at once | it woke with all of its memory | 0 |
| Captured, and a second machine started from that: the second one | it has all of the memory | 0 |
| The one that was captured | it ran on | 0 |

`headstart/bench/soak` goes on with that for as long as it is told to, at moments drawn at random: 129 times in 2 hours, and every page of each was right.

The host module alone is held against a plain copy as well. `worker/kernel/tests/memory/schedules.rs` draws schedules at random
for a few small machines: they are frozen, copied, merged, put away, unmapped, given back and removed, all at once, while memory
is still on its way to some of them from storage servers that die half way. 4,000 schedules with 14.6 million reads, half of the
schedules on Linux 6.17 and half on 7.0, showed no wrong byte.

Would they have seen one? `headstart/planted/run` plants ten mistakes in the module, one at a time. The schedules find eight of
them, each within 15 seconds. The other two are races that last nanoseconds, and are found by the tests made for them.

140 tests came with Headstart, 28 of them of the host module, on kernels 6.17 and 7.0. They run beside virtax's own,
[in public](https://github.com/SaltyTaro/headstart/actions/workflows/headstart.yml), on every push that changes more than texts
and figures. Of `./check`, what virtax's team runs over all of virtax, 401 suites and 6,526 tests pass. One test of virtax's own
does not, and fails on the unmodified release as well: a test of the Rust SDK with a limit of five seconds, too few under the
emulation of arm64. virtax has [left it out there](https://github.com/boxd-sh/virtax/pull/2377) since.

## Limits

- **A machine that started depends on the pool until its memory is here.** If the pool goes away in between, whatever needs a
  missing page waits, as for a disk that hangs, and goes on when the pool is back. If the pool never comes back, or has a
  piece of that memory damaged for good, the machine is lost, with all it did since its wake: a piece whose checksum is wrong
  is never handed to it. virtax 0.1.22 would not have started it. `start_way = "whole"` in a worker's settings has machines
  start only once all of their memory is here, as before. (Their memory is unmapped and packed for the next wake all the same.)
- **What a machine does after it wakes has to resemble what it did the last time.** Any other page costs a read from the bucket,
  and a key of the cache that nobody asked for lately needs four or five, one after another. That is fine for the requests that
  wake a machine, and not for full load: with 32 clients asking without a pause, Valkey, which answers them all from one thread,
  got through 10 to 200 requests a second until its memory was here, and through about 15,000 from then on (26 December, on
  virtax 0.1.20).
- **There is less to gain on small machines and over fast networks.** virtax's team
  [measured](https://docs.virtax.dev/internals/performance) 0.09 s for a machine of 2 GiB over NVMe/TCP, and 0.56 to 1.01 s for
  bringing 4 GiB from S3 to a server that gets 61 Gbit/s. And all of the memory is here no sooner than before: the network sets
  that time.
- **On a small server all of the memory is here later than before.** [On GitHub's](https://github.com/SaltyTaro/headstart/actions/runs/52493651005),
  with 4 processors and the bucket on the same machine, that took 4.6 s instead of 3.1 for the machine of 4 GiB, which already runs
  and reads its memory meanwhile. It had read all of it after 6.0 s instead of 6.7.
- **On arm64 a vCPU stands still while it waits for a page,** as KVM has no asynchronous page faults there. And such a machine can
  be paused only once the page is here.
- **Live moves are as they were:** the memory goes ahead of the switch, and a machine whose own memory is still on its way is
  moved once that is here.
- **The first wake after a boot depends on what the machine did before.** One that has loaded much has to have settled and worked
  for a moment, as the machines here had for a few seconds. One that is put to sleep at once, or is never quiet, still starts
  early, but waits for the pages it works with: 6.1 s for 2,000 of them on the 8 GiB machine, where the release takes 8.75 s.
  Copies of a template that was captured so wait as long. `efi` machines, which don't tell when they have booted, are packed in the
  order of their boot.
- **Saving costs a little more, and so do later wakes.** What a machine touched first is written again at the front of the
  new layer: up to 64 MiB for a machine of 2 GiB or less, a thirty-second of its memory for a larger one, never more than
  256 MiB, and 32 MiB of what lies around it. These copies are brought too, and take memory, until virtax merges the layers, once
  there are eight. All of the 16 GiB machine's memory was here after 13.9 s instead of 13.0, and to hibernate the 8 GiB machine
  once more took 1.7 s instead of 1.2.
- **Unmapping has a price too.** It took 0.2 s for 3 GiB and 0.4 s for 6 on this nested server, and 1 to 3 s for 6 GiB on arm64;
  the machine runs on meanwhile. After that each page it uses faults once more, where 0.1.22 leaves pages mapped after a capture.
  To read 3 GiB after a capture took 22.8 s instead of 22.3 on the nested server, and 1.46 s instead of 1.17 on bare-metal arm64
  (26 December): 0.4 to 0.6 µs a page.
- **Releases of virtax after 0.1.22 have not been measured.**

## Found on the way

Headstart was begun on virtax 0.1.20 and met four faults there. virtax's team confirmed all four, two of them with tests of its
own, and mended them in 0.1.22, which this stands on:

- **A page on its way back from the swap file counted as missing** ([#2225](https://github.com/boxd-sh/virtax/issues/2225)). "Is it in memory?" and "is it put
  away?" were two looks, and a page that came back between them was in neither, so the machine was shown an older one. In
  `worker/kernel/tests/memory/together.rs`, on the module of 0.1.20, machines read a wrong page in 11 of 25 runs, and a merge
  lost pages in 9 of 27.
- **A storage server that died in the middle of a wake was never asked for the rest** ([#2226](https://github.com/boxd-sh/virtax/issues/2226)), so the wake
  hung: no answer within 90 s, as [the arm64 table](headstart/measured/README.md#arm64-one-day-earlier-and-on-virtax-0120) shows. 0.1.22 goes on after such a death.
- **A page just written could for a moment still be read as it was** ([#2228](https://github.com/boxd-sh/virtax/issues/2228)), by another process that maps the same
  memory, while pages were put away.
- **`./setup` stopped on Ubuntu 26.04** ([#2227](https://github.com/boxd-sh/virtax/issues/2227)).

A fifth is still in 0.1.22. virtax's team confirmed it and mended it in 0.1.23:

- **A machine that sleeps again within ten seconds of a visitor's wake is not woken for the next one**
  ([#2366](https://github.com/boxd-sh/virtax/issues/2366)). The ingress node remembers for ten seconds that it has asked for the wake, also when the
  machine has run since. So the next visitor waits for ten seconds and gets a 502. Fixed here on its own
  (`ingress/bin/src/proxy/wake.rs`): that visitor had the page after 0.45 s then. The measurements leave the release's
  ingress node in place on both sides, and more than ten seconds between two visits.

## License

Virtax's, unchanged: see [LICENSE](LICENSE). The core is under PolyForm Noncommercial with virtax's small-company
exception, the kernel module under GPL-2.0-only. What Headstart adds to a file or a directory is under the license of
what it is added to.
