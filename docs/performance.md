# Performance and memory

Measured in December 2026 on accreta 0.4.1 plus the changes listed under *Unreleased* in the
[CHANGELOG](../CHANGELOG.md). The numbers are indicative, not guarantees: they come from two
specific machines and a synthetic workload (see [Limits of this data](#limits-of-this-data)).

## Summary

- **Ingest cost** is about 130-190 ns per sample on one thread, depending on cardinality and
  settings. Roughly half of it is hashing, not allocation.
- **Memory** depends on the number of distinct *(bucket x group)* combinations, not on the number
  of samples. A group costs about 0.4 KB of real memory with four aggregates.
- **Scaling** to the physical core count is good; SMT adds roughly 30-36% on top. We found no
  shared-state bottleneck in the engine or in the seal/apply pipeline.
- **The fold side is free** at the tested sizes: producers plus appliers ran as fast as producers
  alone (within noise).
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
- **A live snapshot costs about 1.6 KB per group per apply** while it exists: the six coarser
  levels are copy-on-write at bucket granularity (1.58 KB per group at 64 groups, 1.57 KB at
  8,192). Taking a snapshot is cheap (150 KB for a rollup holding 3,600 second buckets), but at
  high cardinality publish snapshots at a low frequency.
- **Dictionaries never evict.** Unbounded dimension values (for example request ids) grow memory
  without limit. Cap the cardinality of such dimensions.

## Guidance

- Use one worker per **physical** core and put appliers on the SMT siblings.
- Prune the engine's `Second` level aggressively once batches are sealed.
- Bound the channel between engine and rollup.
- Prefer `RollupEngine::snapshot` at a modest rate, not per batch, when there are many groups.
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
- **Not measured:** latency distributions, cardinalities above 8,192 groups for time (only memory),
  `TDigest` throughput scaling, network ingestion, and behaviour beyond 8 threads.

## Reproducing

```sh
# Multi-core scaling (run on an idle machine, release mode)
cargo run --release --example shard_scaling -- --ab --prune --shards 1,2,4 --reps 9
cargo run --release --example shard_scaling -- --mode ingest --prune --shards 1,2,4,8 --reps 5
cargo run --release --example shard_scaling -- --mode pipeline --prune --shards 1,2,3,4 --reps 5

# Single-thread cost split and allocations per phase
cargo run --release --example phase_cost
cargo run --release --example phase_cost -- 1        # one group per bucket
cargo run --release --example hotpath_parts

# Memory model
cargo run --release --example memory_profile

# Correctness under concurrency (not performance, but part of the same story)
cargo test --release --test rollup_consistency --test pipeline_concurrency --test memory_footprint
```

To compare allocators, build the example twice, keep both executables and run them alternately
several times; a single run of each is not enough on a laptop.
