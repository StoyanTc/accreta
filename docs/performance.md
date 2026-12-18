# Performance and memory

Measured in December 2026 on accreta 0.5.1; the section on [merging several engines](#merging-several-engines) on accreta 0.7.0 (see the [CHANGELOG](../CHANGELOG.md)). The numbers are indicative, not guarantees: they come from two
specific machines and a synthetic workload (see [Limits of this data](#limits-of-this-data)).

## Summary

- **Ingest cost** is about 130-190 ns per sample on one thread, depending on cardinality and
  settings. Roughly half of it is hashing, not allocation.
- **Memory** depends on the number of distinct *(bucket x group)* combinations, not on the number
  of samples. A group costs about 0.4 KB of real memory with four aggregates.
- **Scaling** to the physical core count is good; SMT adds roughly 30-36% on top. We found no
  shared-state bottleneck in the engine or in the seal/apply pipeline.
- **The fold side is free** at the tested sizes when each shard has its own applier: producers
  plus appliers ran as fast as producers alone (within noise). A single applier merging several
  engines is a different case; see below.
- **Merging several engines** into one rollup costs up to 22% more per group folded than folding one
  engine (up to 48% with 8 workers whose hosts do not overlap). One merging coordinator folds
  roughly 1-3 million group states per second on one CPU; how many workers that serves depends on
  how many groups each worker produces per second of event time. In the live pipeline on the
  4-core laptop, one applier saturated at about 5 million samples per second (about 1.2 million
  group states per second): with 3 producers the pipeline ran at 0.78x of producers alone. A
  second applier, with groups split by key, brought that to 0.93x.
- **Measure carefully.** On a laptop, two runs of the same binary differed by 15-40%. Compare
  variants only when they are interleaved in the same process (see [Method](#method)).

## Method

### Environments

| | Multi-core scaling | Single-thread cost, memory |
|---|---|---|
| CPU | Intel Core i7-1165G7, 4 cores / 8 threads (15 W-class laptop part) | 1 CPU |
| OS | Windows | Linux |
| Used for | `shard_scaling` | `phase_cost`, `hotpath_parts`, `memory_profile` |

The allocator in use was not recorded for every scaling run (see the open questions). Record it
next time you measure.

### Rules we learned the hard way

1. **Interleave what you compare.** Run the variants alternately inside one process
   (`shard_scaling --ab`). Separate invocations drifted by 15-40% (the same one-thread configuration ran between 4.9
   and 8.0 M/s on different occasions), and misled us at least once: a suspected shared-schema
   bottleneck that interleaved runs then refuted.
2. **Calibrate with a control.** `--mode control` is an allocation-free CPU loop. Dividing by it
   removes hardware limits (turbo, SMT) and drift from the comparison. Its caveat: it is one
   dependent chain of operations, which SMT accelerated by about 1.8x (36.6 -> 66.1), so it *overstates* what SMT can
   give a real workload. Treat the efficiency column beyond the physical core count with care.
3. **Do not time teardown.** Dropping an engine frees about a million small allocations. The
   benchmark takes its end timestamps before dropping anything.
4. **Use medians and look at min/max.** Single repetitions were up to 2x apart.
5. **Expect a noise floor of about 5-7% within an interleaved run.** A "pipeline faster than
   ingest-only" result of 1.07x was seen; treat differences of that size as zero.
6. **Warm up, plug in, and let the machine settle** (power plan, antivirus scanning a freshly built
   executable, background load).

## Single-thread cost

Workload: 64 groups per bucket, 1000 samples per second per series, four aggregates
(`Sum`, `Count`, `Min`, `Max`) on one measure, retention on `Second`.

Cost of one ingested sample including its share of seal, drop and prune, in interleaved runs:

| Build | ns per sample |
|---|---|
| Before the fast hasher (fold-once rollups, scratch buffers) | ~191 |
| Default (fast hasher for id-keyed group maps, cheap floor check) | ~164 |
| With the `fast-dictionary-hash` feature | ~140 |

Relative to 0.4.1 (non-interleaved, same machine, no retention): ingest 156 -> 131 ns per sample,
and total rollup time in a 2,000,000-sample run with a rollup every 5 simulated seconds
128 ms -> 46 ms.

Approximate cost of the pieces of one ingest (microbenchmarks, whole ingest about 100 ns):

| Piece | ns |
|---|---|
| String dictionary lookup (SipHash), per dimension | ~20 |
| Group-map lookup (SipHash, before the change) | ~17 |
| Bucket lookup in the `BTreeMap` | ~12 |
| Time truncation | ~7 (+~10 for the retention floor check, before the change) |
| Three extra aggregates | ~13 |

Where the time went before the hasher change: ingest 86%, seal clone 7%, dropping the batch 3%,
prune 4%. Allocations per sample: about 0.45 in ingest and 0.45 in seal at 64 groups, about 0.03
at one group.

**Cardinality is the main lever.** At one group per bucket a thread sustains about 10 M samples/s;
at 64 groups about 7 M/s (6.8-8.0 M/s across runs).

### The `fast-dictionary-hash` feature

Dimension strings are usually client-supplied. The default keeps the standard (SipHash) map for
them. The feature switches them to `foldhash`, whose authors describe it as only minimally
DoS-resistant. It is about 15% faster in the table above. Enable it only when every dimension
value comes from a trusted source. Maps keyed by engine-assigned integer ids always use the fast
hasher, since attackers cannot choose those keys.

## Multi-core scaling

Latest interleaved run (`shard_scaling --ab --prune`, 9 repetitions, medians, 64 groups, Windows,
4 cores / 8 threads). Rates are millions of samples per second summed over all shards.

| Shards | A: ingest only | B: own schema per shard | P: full pipeline | C: control (arb. units) | B / A | P / A | A efficiency vs control |
|---|---|---|---|---|---|---|---|
| 1 | 6.98 | 7.20 | 7.47 | 11.89 | 1.03x | 1.07x | 100% |
| 2 | 12.88 | 13.30 | 12.83 | 23.11 | 1.03x | 1.00x | 95% |
| 4 | 16.45 | 15.71 | 16.06 | 36.85 | 0.96x | 0.98x | 76% |

*Efficiency* is the ingest rate divided by the control rate at the same thread count, relative to
one thread. P runs two threads per shard (producer + applier).

What the data supports:

- **No shared-state bottleneck from the schema.** B / A stayed between 0.89x and 1.03x in three
  independent comparisons. Each `AggregateSet` holds `Arc`s into the schema, so we suspected
  reference-count contention across shards; it did not show up.
- **The fold side costs nothing measurable** up to 4 shards (P / A between 0.98x and 1.07x), and
  the appliers kept up (drain about 1 ms).
- **Ingest scales close to the control up to the physical core count**: 2.36x at 4 threads against
  3.1x for the control.
- **Allocation volume does not cap scaling.** With 1 group per bucket (about 60x fewer
  allocations) the efficiency at 8 threads was 55% against 56% with 64 groups, while absolute
  throughput nearly doubled.
- **SMT adds about 30-36%**: going from 4 to 8 ingest threads gave x1.30 to x1.36, typical for
  hash-heavy code.

Eight-thread totals varied between runs: 16.2, 25.6 and 31.7 M/s (64, 64 and 1 groups). The cause
of the spread between the first two is unresolved (allocator or drift, see below). It does not
affect the comparisons above, because all variants in an `--ab` run share one binary.

Explanations we believe but did not test: the efficiency gap to ideal at 4 threads is mostly the
CPU lowering its clock when all cores are busy (a laptop part), plus shared cache.

## Merging several engines

Measured on accreta 0.7.0, Linux, 1 CPU (the machine used for the single-thread numbers), with
`merge_scaling` in its default `capacity` mode: batches are produced first, then one thread folds
them into a `RollupEngine::merging` rollup. Variants are interleaved in one process (7
repetitions, medians). Every worker has its own `Schema` instance and meets the hosts in a
different order, so every batch is translated. One measure, four aggregates, 300,000 samples per
worker, a batch every 20,000 samples. `S` is the baseline: one engine into `RollupEngine::new`.

**Cost per group state folded** (each fold touches all seven levels), nanoseconds:

| Groups per second of event time | S (one engine) | 1 worker | 4 workers | 8 workers |
|---|---|---|---|---|
| 8 (4 hosts x 2 regions) | 315 | 361 (1.14x) | 307 (0.97x) | 295 (0.94x) |
| 256 (64 x 4), shared hosts | 422 | 514 (1.22x) | 510 (1.21x) | 505 (1.20x) |
| 256 (64 x 4), disjoint hosts | 402 | 463 (1.15x) | 538 (1.34x) | 595 (1.48x) |
| 4,096 (1,024 x 4), shared hosts | 974 | 1,169 (1.20x) | 1,032 (1.06x) | 1,173 (1.20x) |

What the data supports:

- **Merging costs between 6% less and 22% more than a single engine** when workers share their
  hosts. The price is
  re-pointing each aggregate set at the rollup's schema and translating its keys; with the same
  `Schema` instance and no translation needed, the difference was 7-10 microseconds per rollup
  (interleaved, 200 repetitions), which is the cost of interning the first dictionary.
- **The cost per group does not grow with the number of workers** when hosts are shared, so the
  merge work is linear in the groups folded. Nothing superlinear showed up in the dictionary or
  the remap tables.
- **Disjoint hosts cost more** (1.48x at 8 workers): the rollup holds 8 times as many groups per
  bucket, so its buckets are larger and cache behaviour worsens.
- **Cost per group depends on the cardinality of the buckets it lands in** (295 ns at 8 groups,
  about 1,170 ns at 4,096), not on the number of workers.

**What one coordinator can serve.** A coordinator folds about 1 / (ns per group) group states per
second: roughly 3 million at 8 groups, 2.0 million at 256 and 0.9 million at 4,096 on this CPU.
A worker contributes one group state per active group per second of *event time*. So in real time
one coordinator serves about (capacity / groups per worker per second) workers: with 256 active
groups per worker, 2.0 M / 256, roughly 7,700 workers on one core.

The benchmark does not run in real time: it advances event time by 1 ms per sample while ingesting
at 5 million samples per second, which is about 5,000 times faster than real time. Measured at
that speed, the ratio of coordinator rate to producer rate (`producers` in the output) was 28 to
35 workers at 8 groups, 1.2 to 1.5 at 256 groups and 0.4 to 0.5 at 4,096. This is the case of
replaying or back-filling history. It says that **with sparse groups, one coordinator cannot keep
up with even one producer running at full speed**, because an engine pre-aggregates only what
falls into the same group and second.

Consequences:

- Seal size does not change the coordinator's work: contributions are per `Second` bucket and
  group, so larger batches only save per-batch overhead. (By construction; not measured with
  different seal sizes.)
- If one coordinator is not enough, partition by key so that each coordinator owns a disjoint set
  of groups (strategy A in the [design document](./schema-identity-and-sharding.md)) and run
  several merging rollups in parallel. Merging rollups need no coordination with each other.

**A caveat about Criterion.** `cargo bench -- rollup_apply` tracks each variant over time, but it
runs the variants one after another. In one run `merging_same_schema_instance` looked 31% slower
than `single_engine`; interleaved in one process, the gap was 7-10 microseconds (2-3%). Do not
compare variants across a Criterion run; use `merge_scaling` for that.

### On the 4-core laptop (Windows)

The same two measurements on the Core i7-1165G7 (4 cores / 8 threads), 300,000 samples per
worker, 64 hosts x 4 regions with shared hosts. The live run used at most 3 producers, so that
every thread had a core of its own. Medians; 7 and 9 repetitions.

`capacity` mode (one thread, no contention):

| | ms | min-max | ns/group | vs S | M samples/s | producers |
|---|---|---|---|---|---|---|
| S (single engine) | 57.6 | | 765 | | | |
| M, 1 worker | 80.2 | 69-96 | 1,065 | 1.39x | 3.74 | 1.4 |
| M, 3 workers | 187.6 | 170-223 | 831 | 1.09x | 4.80 | 1.8 |

(one producer alone ingests 2.70 M samples/s in the same run.)

`live` mode (W producers plus one merging applier, bounded channel of 4 batches per worker):

| Workers | I: producers only | P: with the applier | P / I | lag |
|---|---|---|---|---|
| 1 | 3.04 | 3.02 | 0.99x | 4.4 ms |
| 2 | 5.79 | 4.98 | 0.86x | 29.8 ms |
| 3 | 6.51 | 5.07 | 0.78x | 38.7 ms |

Rates are millions of samples per second summed over all producers.

What the data supports:

- **One applier is the limit above about 2 producers.** The pipeline plateaus at 5.0-5.1 M
  samples/s with 2 and 3 producers, which is what the applier achieved on its own in `capacity`
  mode (3.7-4.8 M samples/s, equivalent to about 1 / 831 ns, or 1.2 million group states per
  second). Producers alone would reach 5.8 and 6.5 M samples/s; the bounded channel filled and
  held them back.
- **The lag shows the same thing.** With 1 producer the applier needed 4.4 ms after the last
  producer finished, about one batch (a batch is about 4,700 groups, roughly 4-5 ms to fold). With
  2 and 3 producers it needed 30-39 ms, about 7-9 queued batches out of the 8 and 12 the channel
  holds: the queue was nearly full at the end.
- **The cost is back-pressure, not engine overhead.** With 1 producer, which the applier keeps
  up with, P / I was 0.99x.
- **Producer scaling on its own** was 1.90x at 2 and 2.14x at 3 producers (95% and 71%), in line
  with the shard-scaling results above. An earlier run of the same binary gave 1.61x and 2.04x;
  treat differences of this size between runs as noise.
- **Laptop versus the Linux machine:** the coordinator folds a group state in 765-1,065 ns here
  against about 510 ns on the Linux machine at the same 256 groups per second. This run did not
  isolate the cause (Windows heap versus glibc allocator, clocks and CPU model all differ).
- **`M` for 1 worker versus 3 workers** differed by 28% in time per worker (80.2 ms against
  62.5 ms), and the min-max ranges overlap. The Linux run showed no such difference, so do not
  read a trend into it.

**Several appliers.** `merge_scaling` can also run K appliers (`--appliers`), either giving each
producer one fixed applier (`--route worker`; hosts may repeat across rollups and are combined by
value when read) or splitting the groups by key (`--route key`; every producer keeps one engine
per applier and the rollups own disjoint groups). On the laptop, with 2 and 3 producers and 1 and
2 appliers (4 and 5 threads, 9 repetitions, `--verify` on the key-routed run), rates in millions
of samples per second summed over all producers:

| Route | Workers | Appliers | I | P | P / I | lag |
|---|---|---|---|---|---|---|
| key | 2 | 1 | 6.68 | 5.49 | 0.82x | 28.2 ms |
| key | 2 | 2 | 7.07 | 6.55 | 0.93x | 1.6 ms |
| key | 3 | 1 | 8.85 | 6.43 | 0.73x | 34.0 ms |
| key | 3 | 2 | 7.82 | 7.30 | 0.93x | 2.5 ms |
| worker | 2 | 1 | 7.22 | 5.38 | 0.75x | 26.8 ms |
| worker | 2 | 2 | 7.35 | 5.98 | 0.81x | 4.9 ms |
| worker | 3 | 1 | 8.86 | 6.55 | 0.74x | 34.4 ms |
| worker | 3 | 2 | 8.08 | 6.97 | 0.86x | 31.6 ms |

What the data supports:

- **One applier was the limit in every row with K = 1** (P / I 0.73-0.82, lag 27-34 ms: the
  queue was full at the end).
- **A second applier removes the limit in the key-routed pipeline:** P / I rose to 0.93 with 2 and
  3 producers, and the lag fell to 1.6-2.5 ms, a fraction of a batch. The pipeline is then limited
  by the producers, not by the applier. The remaining 7% is not explained by this data (shared
  caches, the allocator and clocks all plausible).
- **Routing by worker balances only when workers divide evenly among appliers.** With 3 workers
  and 2 appliers one applier carries two producers (about 5.4 M samples/s, the order of magnitude
  at which a single applier saturated in the same run) and the other one producer. Its lag stayed
  at 31.6 ms, against 4.9 ms with 2 workers and 2 appliers, where each applier has one producer.
  Routing by key splits every producer's groups evenly, so the load is balanced however many
  producers there are, provided the keys are spread evenly (a hot key would overload one applier;
  not tested).
- **Absolute rates drifted between sessions:** producers alone with 3 workers reached 8.85 M/s in
  this run against 6.51 M/s in the earlier one (27-36% higher on the same machine). The two
  routes were run as separate invocations, so differences between a key row and a worker row
  (for instance P / I 0.93 against 0.81 at 2 workers and 2 appliers) are not established; only
  comparisons within one invocation are. The lag figures are comparable and show the imbalance
  above.

In real time the coordinator would not be the limit: this benchmark advances event time by 1 ms
per sample at several million samples per second, thousands of times faster than real time. At
256 active groups per worker per second of event time, 0.9-1.2 million group states per second is
about 3,700-4,700 workers on one core. The result describes replaying or back-filling history, and
workloads whose groups are sparse (see the density table above).

## Snapshots

`RollupEngine::snapshot()` returns an immutable view that readers can hold without blocking the
folder. Measured with `snapshot_cost` (one thread, four aggregates, Linux).

**Taking a snapshot is O(1).** Until 0.5.0 the level maps were `BTreeMap`s and taking a snapshot
cloned them, which is O(number of buckets). Since 0.5.1 each level is a persistent tree that
snapshots share:

| Buckets held (no retention) | 0.5.0 | 0.5.1 |
|---|---|---|
| 1,022 | 9.3 us | 0.1 us |
| 10,174 | 172 us | 0.1 us |
| 87,868 | 2.38 ms | 0.1 us |
| 305,092 | 10.6 ms | 0.1 us |

**Writing while a snapshot is alive is not free, and cannot be made free.** The buckets that
change on every apply are the open buckets of the six coarser levels. A snapshot that still
shares them forces the next apply to copy each of them first, so the cost is proportional to the
number of *groups*, not to the size of the batch. One apply of one second of data:

| Groups | Apply, no snapshot alive | Apply, snapshot alive | Ratio |
|---|---|---|---|
| 64 | 21 us | 64 us | 3.0x (43 us absolute) |
| 1,024 | 0.78 ms | 1.29 ms | 1.65x |
| 8,192 | 11.5 ms | 18.5 ms | 1.61x |
| 65,536 | 141 ms | 211 ms | 1.50x |

The cost is paid once per snapshot that is alive at the time of an apply, not once per apply.
It is inherent to isolating readers from aggregates that keep changing: if every group changes
every second, a snapshot has to keep the old values somewhere. A different design could make
the cost proportional to the groups that *changed* since the snapshot (for example per-group
structural sharing), which helps when most groups are idle in a given second but not when they
all report every second.

## Memory

From `memory_profile` (Linux, requested bytes; real memory measured at 1.58x the requested bytes
in one run, so budget about 1.6x).

| Item | Cost |
|---|---|
| One group in one bucket, `Sum` only | 174 B, 4 allocations |
| One group, `Sum + Count + Min + Max` | 262 B, 7 allocations (~0.4 KB real) |
| One group with `TDigest` | 326 B with one sample; **up to ~9.8 KB** once it holds about 1,000 samples, then bounded |
| Fixed cost per bucket | ~114 B |
| String dictionary entry | ~100 B for a 12-byte value, ~155 B for a 40-byte value, per dimension |
| Extra samples into an existing group | 0 B (1,000,000 samples measured) |

**Sizing rule:** `retained periods x active series x ~0.4 KB`, summed over the levels that are
retained, plus the dictionaries. For example 100,000 series with 10 s of one-second buckets is
about 400 MB; with 60 s it is about 2.5 GB.

Observations:

- **The fine-grained window dominates.** For one hour of 1-second data with 64 groups, the second
  level held 61 MB and all coarser levels together about 1 MB.
- **With retention, memory is flat** (518 KB over 20 minutes with 64 groups, engine and rollup
  together).
- **An `Engine` and its `RollupEngine` hold the same second-level data twice** unless the engine
  prunes it: 122.9 MB against 62.1 MB after an hour. Give the engine a short `Second` retention
  (a little more than the seal interval).
- **A sealed batch costs about the same as the data it carries** (336 KB for 20 s x 64 groups) and
  lives until it is applied. Keep the channel between the engine and the rollup bounded.
- **A live snapshot costs about 1.6 KB per group, once per snapshot.** The six coarser levels are
  copy-on-write at bucket granularity: the first apply after a snapshot is taken copies the open
  bucket of each of them, with all of its groups (1.58 KB per group at 64 groups, 1.57 KB at
  8,192). Later applies write in place again, and a snapshot dropped before the next apply costs
  nothing. See [Snapshots](#snapshots) for the time cost.
- **Dictionaries never evict.** Unbounded dimension values (for example request ids) grow memory
  without limit. Cap the cardinality of such dimensions.

## Guidance

- Use one worker per **physical** core and put appliers on the SMT siblings.
- Prune the engine's `Second` level aggressively once batches are sealed.
- Bound the channel between engine and rollup.
- Take `RollupEngine` snapshots at a modest rate (every few applies or less) and drop them when
  readers are done. Taking one is O(1); keeping one alive makes the next apply copy the open
  buckets (about 1.5x the cost of an apply).
- Size a merging coordinator with `merge_scaling` on your own group counts: it folds roughly one
  group state per 300-1,200 ns per core on Linux and 770-1,070 ns on the laptop at 256 groups, and
  the groups per second of event time decide how many workers one core serves. Past that, partition by key and run several merging rollups.
- Keep `TDigest` on coarser periods or on measures with few groups.
- Enable `fast-dictionary-hash` only for trusted dimension values.

## Limits of this data

- **One laptop CPU.** Servers (more cores, sustained clocks, NUMA) will behave differently.
  Repeat the scaling sweep there before quoting throughput.
- **Synthetic workload.** Timestamps advance 1 ms per sample per shard, groups are uniform, one
  measure with four aggregates, one run length (1.5 M samples per shard).
- **Allocator.** Some scaling runs may have used `mimalloc`; this was not recorded, so absolute
  eight-thread numbers across runs are not comparable. The comparisons inside one `--ab` run are.
- **Memory** was measured as live requested bytes on Linux; peak memory, fragmentation under churn
  and Windows behaviour were not measured.
- **Merging** was measured with one measure and four aggregates, at 8, 256 and 4,096 groups on one
  CPU single-threaded, and at 256 groups on the laptop in a live pipeline of up to 3 producers and
  1-2 appliers. More producers or appliers, other cardinalities in the live pipeline, skewed keys,
  and servers were not measured.
- **Not measured:** latency distributions, cardinalities above 8,192 groups for time (only memory),
  `TDigest` throughput scaling, network ingestion, and behaviour beyond 8 threads.

## Reproducing

```sh
# Multi-core scaling (run on an idle machine, release mode)
cargo run --release --example shard_scaling -- --ab --prune --shards 1,2,4 --reps 9
cargo run --release --example shard_scaling -- --mode ingest --prune --shards 1,2,4,8 --reps 5
cargo run --release --example shard_scaling -- --mode pipeline --prune --shards 1,2,3,4 --reps 5

# Merging several engines: coordinator capacity (single thread), then the live pipeline
cargo run --release --example merge_scaling -- --workers 1,2,4,8 --reps 7
cargo run --release --example merge_scaling -- --workers 1,4,8 --hosts 1024 --reps 5
cargo run --release --example merge_scaling -- --mode live --workers 1,2,3 --reps 9
cargo run --release --example merge_scaling -- --workers 1,3 --reps 7   # compare with the live plateau
# several appliers, routed by worker (hosts may repeat across rollups) or by key (disjoint groups)
cargo run --release --example merge_scaling -- --mode live --workers 2,3 --appliers 1,2 --route worker --reps 9
cargo run --release --example merge_scaling -- --mode live --workers 2,3 --appliers 1,2 --route key --reps 9 --verify
cargo bench -p accreta --bench engine_bench -- rollup_apply

# Single-thread cost split and allocations per phase
cargo run --release --example phase_cost
cargo run --release --example phase_cost -- 1        # one group per bucket
cargo run --release --example hotpath_parts

# Memory model
cargo run --release --example memory_profile

# Snapshot cost
cargo run --release --example snapshot_cost

# Correctness under concurrency (not performance, but part of the same story)
cargo test --release --test rollup_consistency --test pipeline_concurrency --test memory_footprint
```

To compare allocators, build the example twice, keep both executables and run them alternately
several times; a single run of each is not enough on a laptop.
