# accreta

*From the Latin* accrescere*, "to grow."*

A Rust **engine for mergeable-state aggregation** — pluggable aggregates via a small
trait-based framework — with hierarchical time-series rollups as its first application.

> **Note:** this README assumes the package is published as `accreta` (matching the imports used
> in `examples/`) and defaults to a dual MIT/Apache-2.0 license, the Rust ecosystem convention —
> adjust the [License](#license) section and the version number below if that's not accurate.

## Why accreta

Instead of re-scanning raw data every time you want a coarser summary (minutes from seconds,
hourly from minutes, daily from hours, ...), accreta keeps every summary in a form that can be
combined with another summary of the same kind to get the answer you'd have gotten by seeing both
at once. Rollups become cheap merges of existing state.

The hierarchy is **not** a straight chain, though — `day` buckets roll up directly into *both*
`week` and `month`, and `week` is a dead end that never rolls up any further (only `month` feeds
`year`):

```text
                                                                      +--merge--> week buckets   (dead end)
                                                                      |
second --merge--> minute --merge--> hour --merge--> day buckets ------+
 buckets           buckets           buckets                          |
                                                                      +--merge--> month buckets --merge--> year buckets
```

See `BucketLevel::rollup_targets` for the exact, authoritative fan-out at each level.

Raw samples are only ever folded into the finest (`Second`) buckets. Every coarser bucket is
derived *exclusively* by merging finer buckets — the engine never reprocesses raw data to
compute a rollup, and `rollup()` is idempotent to call as often as you like.

`rollup()` is **fold-once**: every second bucket remembers which of its contributions have not
been folded upward yet, and `rollup()` merges exactly those into the matching bucket of every
coarser level, once. Cost is proportional to the *new* data, not to the size of the buckets it
lands in, and a late sample that re-opens an already-folded second contributes only itself, so
nothing is ever double counted. Calling it repeatedly with nothing new in between is a cheap
no-op.

## Installation

```toml
[dependencies]
accreta = "0.7"
```

### Cargo features

| Feature | Default | Effect |
|---|---|---|
| `fast-dictionary-hash` | off | Hash dimension *strings* with a fast, non-cryptographic hasher instead of SipHash. About 13% lower per-sample cost in our benchmark, but only appropriate when every dimension value comes from a trusted source: the hasher is randomly seeded yet only minimally resistant to hash-flooding attacks. |

Internal maps keyed by engine-assigned integer ids always use the fast hasher, since an attacker cannot choose those keys directly.

## Quick start

```rust
use accreta::aggregate_set::Schema;
use accreta::aggregates::{Count, Max, Min, Sum};
use accreta::bucket::BucketLevel;
use accreta::engine::Engine;
use chrono::{Duration, TimeZone, Utc};

// 1. Describe what you're tracking: dimensions to group by, and which
//    built-in aggregates each measure should keep.
let mut builder = Schema::builder();
builder
    .dimension("browser")
    .measure("visits")
    .with::<Sum<f64>>()
    .with_any::<Count>()
    .with::<Min<f64>>()
    .with::<Max<f64>>();
let schema = builder.build().unwrap();

let mut engine = Engine::new(schema);

// 2. Feed in raw samples as they arrive.
let t0 = Utc.with_ymd_and_hms(2026, 3, 15, 10, 5, 0).unwrap();
engine.ingest(t0, vec![12.0], vec!["Firefox"]).unwrap();
engine
    .ingest(t0 + Duration::seconds(1), vec![8.0], vec!["Firefox"])
    .unwrap();

// 3. Roll up whenever you want coarser buckets. Cheap — it only recomputes
//    the specific buckets that changed, and never re-reads your samples.
engine.rollup();

// 4. Read back at whatever granularity you need.
let hour_start = BucketLevel::Hour.truncate(t0);
let hour = engine.bucket(BucketLevel::Hour, hour_start).unwrap();
let (_, sets) = hour.groups().next().unwrap();
let visits = &sets[0];

assert_eq!(visits.get::<Sum<f64>>().unwrap().value(), 20.0);
assert_eq!(visits.get::<Count>().unwrap().value(), 2);
```

That's the whole workflow: describe your measures, ingest, roll up, read. You don't need to know
anything about how the merging works under the hood to use the built-in aggregates
(`Sum`, `Count`, `Min`, `Max`, `TDigest`).

You can also query a time range directly, merging whichever buckets already exist at a level
without storing anything new:

```rust,ignore
let totals = engine
    .query_range(BucketLevel::Hour, range_start, range_end, measure_id)?;

let grouped = engine
    .query_range_grouped(BucketLevel::Hour, range_start, range_end, measure_id, group_by)?;
```

See [`examples/basic_usage.rs`](examples/basic_usage.rs) for the complete walkthrough, including
ad-hoc queries and retention.

## Features

- **Hierarchical rollups** — a fixed `Second -> Minute -> Hour -> Day -> Week -> Month -> Year`
  set of levels, but the rollup path between them fans out rather than chaining straight
  through: `day` feeds both `week` and `month` directly, `week` never rolls up any further, and
  `month` feeds `year`. See `BucketLevel::rollup_targets` for the exact fan-out at each level.
- **Fold-once rollups** — `rollup()` merges only what is new since the last call, exactly once,
  into every coarser level (no inverse operation needed, so `Min`, `Max` and `TDigest` work too).
  Late or out-of-order data is handled the same way, with no double counting.
- **Concurrent ingest and rollup, without locks** — `Engine::seal()` hands pending data to
  another thread as an owned batch; a `RollupEngine` there folds it and serves immutable
  snapshots. See [Concurrent ingestion](#concurrent-ingestion).
- **Pluggable aggregates** — `Sum`, `Count`, `Min`, `Max`, and `TDigest` ship built
  in; you can add your own (e.g. running variance) without changing anything in the engine — see
  [Adding a custom aggregate](#adding-a-custom-aggregate) below.
- **Approximate quantiles** — `TDigest` gives you `quantile(q)` estimates (p50, p95, p99, ...)
  via a self-contained t-digest implementation, mergeable through the same rollup hierarchy as
  every exact aggregate. See [Approximate quantiles with TDigest](#approximate-quantiles-with-tdigest)
  below.
- **Dimension-based grouping** — up to 64 dimensions per schema. Every bucket stores the *full*
  dimension key, so you can query any `GROUP BY` combination later without precomputing every
  possible projection up front.
- **Explicit schema identity** — `Schema::same_instance` asks whether two schemas share the same
  allocation; `Schema::is_compatible_with` asks whether two independently built schemas define the
  same dimensions, measures and aggregates. See
  [Schema identity and compatibility](#schema-identity-and-compatibility).
- **Type-safe measures** — `i64`, `u64`, and `f64` measure values are checked against the schema
  when you ingest them.
- **Bounded memory** — an optional `Retention` policy plus an explicit `prune()` step for
  long-running ingestion, safe to configure on any level; rollups themselves never delete
  anything.
- **Allocation-free steady state** — `ingest` reuses internal buffers and looks groups up by
  borrowed key, so a sample that lands in an existing dimension group allocates nothing. A new
  group, a new dimension string or a new bucket still allocates, and `TDigest` buffers its
  samples until it compresses.

## Adding a custom aggregate

If the built-ins don't cover what you need, you can add your own. Under the hood, every
aggregate is a **monoid**: a state with an identity value and a way to merge two states of the
same kind together. Implement that (`Monoid`), implement how a single sample updates the state
(`Aggregator`), and register it on a measure exactly like a built-in — nothing in `engine`,
`bucket`, or `aggregate_set` needs to change:

```rust,ignore
struct Variance<T> { /* ... */ }

impl<T> Monoid for Variance<T> { /* identity() + merge() */ }
impl<T> Aggregator for Variance<T> {
    const NAME: &'static str = "variance";
    const VERSION: u32 = 1; // optional, defaults to 1; bump when results change
    // Optionally override `canonical_config()` for settings that change results.
    type Input = T;
    fn update(&self, sample: T) -> Self { /* ... */ }
}

builder.measure("visits").with_any::<Count>().with::<Variance<f64>>();
```

`examples/custom_aggregate.rs` works through a complete, numerically stable running-variance
implementation using Welford's algorithm and its parallel-merge variant, including a worked
example that verifies the merge path and the single-update path agree.

## Schema identity and compatibility

Two schemas can be related in three different ways, and `Schema` keeps them apart:

| Question | Method | Meaning |
|---|---|---|
| Same allocation? | `same_instance` (`same_as` is an alias) | Both share the same underlying definitions, e.g. a clone. Fast pointer check; this is what `RollupEngine::apply` uses. |
| Same definitions? | `is_compatible_with` | Dimensions, measures and aggregates match in count, order, names, types, aggregate `NAME`, `VERSION`, `canonical_config` and concrete type. Works for schemas built independently. |
| Same definitions, in another process? | `Schema::id` / `Schema::descriptor` | A stable 256-bit `SchemaId` derived from a canonical encoding of the definition. Equal in every process that builds the same schema. |

Dimension dictionary contents are deliberately not part of compatibility: dictionary ids are
local to the state that accumulated them. Time-period semantics belong to the engine and
retention configuration, not to `Schema`. A custom aggregate should bump `Aggregator::VERSION`
whenever a change alters its results or makes its states unmergeable with the previous version.

`SchemaId` is a SHA-256 over a documented, versioned byte layout (see the `schema_id` module); it
does not depend on Rust's `Hash` or `TypeId`. A fingerprint is an identifier, not a proof, so
where correctness depends on it, exchange `Schema::descriptor()` too and compare the bytes.
`NAME` is what identifies an aggregate across processes, so give each distinct aggregate (each
instantiation of a generic one included) its own `NAME`, and override
`Aggregator::canonical_config` for any setting that changes its results.

```rust
let a = build_schema("latency");
let twin = build_schema("latency");          // built independently

assert!(!a.same_instance(&twin));            // two allocations ...
assert!(a.is_compatible_with(&twin));        // ... with the same definition
assert_eq!(a.id(), twin.id());               // and the same 64-character hex id
assert!(!a.is_compatible_with(&build_schema("bytes"))); // a renamed measure is a different schema
```

A custom aggregate takes part by declaring `const VERSION` (and, for any setting that changes its
results, `canonical_config()`); changing the version makes the schema a different one. The full,
runnable version is `examples/schema_identity.rs`.

Dimension value ids are local to the `Engine` that issued them, so a `RollupEngine` folds
batches from exactly one engine: it binds to the `SourceId` of the first batch it applies and
returns `ApplyError::SourceMismatch` for batches from any other engine, even one built from the
same schema. To use several cores, run one `Engine`/`RollupEngine` pair per shard and combine the
results by value, or merge the shards into one rollup as described next.

### Merging several engines into one rollup

`RollupEngine::merging(schema)` folds batches from any number of engines. It keeps a dictionary of
its own and translates every batch's dimension ids into it as the batch is applied, so the same
logical value from different engines ends up in the same group:

```rust
// Two workers, each with its own engine and an independently built schema; they meet the hosts
// in a different order, so each numbers them differently.
let mut worker_a = Engine::new(schema());
let mut worker_b = Engine::new(schema());
// ... ingest samples into each ...

let mut rollup = RollupEngine::merging(schema());
rollup.apply(worker_a.seal())?;   // batches of one engine in the order it sealed them;
rollup.apply(worker_b.seal())?;   // different engines may be interleaved in any order

// Ids in a merging rollup belong to the rollup, so read the result by value.
let totals = rollup.snapshot().query_range_by_value(
    BucketLevel::Year, start, start + Duration::days(1),
    MeasureId(0), DimensionMask::new().with(DimensionId(0)),
)?;                               // alpha: sum = 9, samples = 3; beta: 6, 2; gamma: 7, 1

// A plain `RollupEngine::new` folds one engine only; a second engine's batch is refused, e.g.
//   batch was sealed by source-3, but this rollup folds batches from source-2
```

The complete program is `examples/merging_engines.rs`.

- Engines may be built from independently constructed schemas as long as they are
  `is_compatible_with` the rollup's; anything else is rejected with `ApplyError::SchemaMismatch`
  and changes nothing.
- Each engine's batches must be applied in the order it sealed them; different engines can be
  interleaved freely and the result is the same.
- Use `RollupEngine::new` when one engine feeds the rollup: it does no translation.
- `Engine`, sealing and merging own no threads, queues or backpressure; scheduling is left to the
  caller (or a runtime built on top).

The design background and the planned sharding work (worker-local dictionaries and dictionary
remapping across workers) are described in
[`docs/schema-identity-and-sharding.md`](https://github.com/StoyanTc/accreta/blob/main/docs/schema-identity-and-sharding.md).

## Approximate quantiles with TDigest

`TDigest` is a built-in aggregate for estimating quantiles (medians, p95s, p99s, ...) without
storing every raw sample. Unlike `Sum`, `Count`, `Min`, and `Max` — all of which are
*exact* — `TDigest` is a compressing sketch: its `Monoid` laws hold only within a
compression-dependent error bound, not exactly. Two practical consequences:

- Comparing two digests with `==` checks structural equality, not "represents the same
  distribution" — prefer comparing `quantile()` outputs within a tolerance instead.
- Error can compound across repeated rollups (`Second` → `Minute` → `Hour` → `Day` →
  `Week`/`Month` → `Year`); pick a larger compression if you need a tighter bound on
  deeply-rolled-up buckets. Note that the extra `Second` level adds one more merge stage than
  before.

Register it on a measure like any other aggregate, and read back estimates with `quantile(q)`:

```rust,ignore
use accreta::aggregates::TDigest;

builder.measure("latency_ms").with::<TDigest>();

// ... after ingesting and rolling up ...
let digest = sets[MeasureId(0).index()].get::<TDigest>().unwrap();
let p50 = digest.quantile(0.5);
let p99 = digest.quantile(0.99);
```

`TDigest` is deliberately heavier than the other built-ins (heap-allocated centroid storage,
buffered/lazy compression) and is meant to be registered only on the handful of measures that
actually need quantiles. Registering it on the same measure as `Sum` and `Count` (whose
ratio is the exact mean) is a common pairing when you want both a "typical value" and the
"distribution shape". See
[`examples/tdigest_quantiles.rs`](examples/tdigest_quantiles.rs) for a complete walkthrough.

## Retention and pruning

By default an `Engine` keeps every bucket it ever creates, at every level, forever — fine for a
bounded batch job, but not for long-running ingestion. Configure a `Retention` policy per level
and call `prune()` explicitly (typically right after `rollup()`) to bound memory:

```rust,ignore
let policy = accreta::Retention::new().keep(BucketLevel::Second, Duration::hours(1));
let mut engine = Engine::with_retention(schema, policy);
// ... ingest, rollup ...
engine.prune();
```

"Older" is measured from the newest bucket currently stored *at that level*, not wall-clock
time, so this behaves the same way for live ingestion and for replaying historical data. Levels
with no configured limit are left untouched. `rollup()` never deletes anything — `prune()` is
the only place data leaves the engine.

It is safe to configure retention on **any** level, including `Second`, `Minute`, `Hour`,
`Day` or `Month`. Coarser buckets are never rebuilt from their children, only merged into, so
a pruned bucket's contribution is already part of its parents and nothing is lost when a child
disappears. Call `prune()` after `rollup()`: a second bucket that still has unfolded data is
never discarded, which only delays its pruning by one cycle if the order is ever reversed.

Late data older than a level's retention window is not an error. It is folded into every level
whose window still covers it, and skipped at the levels that have already moved past it. Use
`Engine::ingest_with_outcome` to learn which case applied (`Applied`, `LateFolded` or
`Dropped`), or `Engine::stats()` for running counts. `ingest` itself still returns
`Result<(), IngestError>`, and errors mean malformed input only.

## Concurrent ingestion

An `Engine` is single-owner: ingestion takes `&mut self`, which keeps the hot path free of locks
and atomics. To run rollups at the same time as ingestion, and to use several cores, split the
work without sharing anything mutable:

```rust,ignore
// Ingest thread: owns the Engine.
engine.ingest(ts, [value], [host])?;
tx.send(engine.seal())?;                 // cheap: moves pending data, merges nothing

// Rollup thread: owns the RollupEngine (built from a clone of the same Schema).
for batch in rx {
    rollup.apply(batch)?;                // folds each contribution into every level once
    published.store(Arc::new(rollup.snapshot()));   // e.g. an ArcSwap
}

// Any reader thread: loads an immutable, consistent snapshot, never blocks the others.
let snap = published.load_full();
snap.query_range(BucketLevel::Hour, from, to, MeasureId(0))?;
```

Batches are sequence-numbered and must be applied in order; `apply` is all-or-nothing and
reports out-of-order or foreign-schema batches as `ApplyError`. Taking a snapshot is O(1) however
many buckets are stored. Sharing is copy-on-write: while a snapshot is alive, the next `apply` copies
the open buckets it changes (about 1.5x the cost of an apply, measured at 1,000-65,000 groups), so take
snapshots at a modest rate and drop them when done. To scale across cores, run one
`Engine`/`RollupEngine` pair per shard and route samples by a stable hash of their series.
Interned ids are shard-local, so combine shard results by value with
`query_range_by_value` and `pipeline::merge_grouped_by_value`.

## Module map

| Module | Responsibility |
|---|---|
| `sample` | The raw measurements that come in |
| `monoid` | The `Monoid` trait: how two states combine |
| `aggregator` | The `Aggregator` trait: how one sample folds into a state |
| `erased` | Type-erasure so heterogeneous aggregates can share a collection |
| `aggregates` | Built-in aggregates: `Sum`, `Count`, `Min`, `Max`, `TDigest` |
| `aggregate_set` | `Schema` (with identity and compatibility checks) + `AggregateSet`: a named collection of states |
| `dimensions` | `DimensionId`, `DimensionMask`, `DimensionKey`, and their dictionaries |
| `measures` | `MeasureId`, `MeasureType`, `MeasureValue`, and the `MeasureNumber`/`FromValue` traits |
| `bucket` | `BucketLevel` + `Bucket`: a time window holding an `AggregateSet` per dimension group |
| `retention` | `Retention`: how long buckets are kept at each level |
| `engine` | `Engine`: owns the bucket hierarchy, drives ingestion, fold-once rollup, and pruning |
| `pipeline` | `SealedBatch`, `RollupEngine`, `RollupSnapshot`: lock-free concurrent ingest, rollup and reads |

## Examples

```sh
cargo run --example basic_usage
cargo run --example custom_aggregate
cargo run --example tdigest_quantiles
cargo run --example schema_identity      # same instance, compatible, stable SchemaId
cargo run --example merging_engines      # several engines into one rollup
```

Measured results, the benchmarking method and the memory model are documented in
[`docs/performance.md`](https://github.com/StoyanTc/accreta/blob/main/docs/performance.md).

Benchmarks (run with `--release`, ideally on an idle machine):

```sh
cargo run --release --example shard_scaling -- --shards 1,2,4 --reps 5   # multi-core scaling
cargo run --release --example merge_scaling -- --workers 1,2,4 --reps 7   # cost of merging engines, coordinator capacity
cargo run --release --example merge_scaling -- --mode live --workers 2,3 --appliers 1,2 --route key   # producers + appliers
cargo run --release --example phase_cost                                 # single-thread cost split and allocations per sample
cargo run --release --example hotpath_parts                              # cost of each piece of one ingest
cargo run --release --example memory_profile                            # memory model
cargo run --release --example snapshot_cost                              # snapshot and copy-on-write cost
```

## Testing

```sh
cargo test
```

## Contributing

See [CONTRIBUTING.md](../CONTRIBUTING.md).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](../LICENSE-APACHE))
- MIT license ([LICENSE-MIT](../LICENSE-MIT))

at your option.

## Checkpoints

A rollup can be written to bytes and restored after a restart:

```rust,ignore
let checkpoint = rollup.checkpoint();      // cheap: buckets are shared
let bytes = checkpoint.encode()?;          // can run on another thread
let rollup = RollupEngine::restore(schema, retention, &bytes)?;
```

The restored rollup is a merging one, so newly created engines can feed it. The schema must have
the same `SchemaId`. Storing the bytes durably (temporary file, fsync, rename) is up to the caller.
Custom aggregates must implement `Aggregator::encode_state` and `decode_state`.
