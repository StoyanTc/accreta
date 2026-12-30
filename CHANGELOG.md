# Changelog

All notable changes to the Accreta project are documented here.

## [Unreleased]

## [0.8.0] - 2026-12-29

### Core (`accreta`)

### Added

- State serialization: `RollupEngine::checkpoint().encode()` / `RollupEngine::restore`, and
  `Engine::encode_state` / `Engine::restore`, covering buckets, aggregate states, dictionaries,
  retention floors and counters.
- `Aggregator::encode_state` / `decode_state`, implemented by all built-ins. Custom aggregates
  keep compiling and report `StateError::Unsupported` until they implement both.

## [0.7.0] - 2026-12-17

### Core (`accreta`)

#### Added

- **Merging rollups with dictionary remapping** (phase 4 of `docs/schema-identity-and-sharding.md`).
  `RollupEngine::merging` (and `merging_with_retention`) builds a rollup that folds batches from
  any number of engines. Every engine numbers its dimension values independently, so the rollup
  keeps a dictionary of its own and translates each batch's ids into it as the batch is applied;
  contributions for the same logical value from different engines land in the same group.
  `RollupEngine::is_merging` and `RollupEngine::source_count` report its state.
  - Engines may be built from independently constructed schemas, provided they are
    `is_compatible_with` the rollup's. Incompatible batches fail with `ApplyError::SchemaMismatch`
    before anything is changed.
  - Each engine's batches must still be applied in the order it sealed them
    (`ApplyError::OutOfOrder` is reported per engine); batches of different engines may be
    interleaved in any order, with the same result.
  - A batch is applied as a whole or not at all.
  - A source whose ids already match the rollup's (typically the first one) is folded without
    translation.
  - The ids in a merging rollup's snapshots belong to the rollup's dictionary. Read them with
    `resolve_dimension_value` or the `*_by_value` queries.
- `tests/multi_source_merge.rs`: the correctness tests listed in the design document, including a
  randomized comparison of N workers against a brute-force oracle over several merge orders.
- `SealedBatch::group_count`: the number of dimension groups a batch asks the rollup to fold, for
  sizing the work of a batch next to `delta_count`.
- Benchmarks (phase 6): `examples/merge_scaling.rs` (coordinator capacity per group and workers
  served, plus a live producers-and-appliers mode with `--appliers` and `--route worker|key`), and a `rollup_apply` group in
  `benches/engine_bench.rs`. Results and caveats are in `docs/performance.md`.

- Examples `schema_identity` and `merging_engines`, and rustdoc examples on `Schema::id`,
  `Schema::is_compatible_with` and `RollupEngine::merging` (compiled by `cargo test`).
- A CI workflow (`.github/workflows/ci.yml`): tests on Linux and Windows, a build on the minimum
  supported Rust version, clippy and rustfmt, and rustdoc with warnings denied.

#### Changed

- **Minimum supported Rust version is now 1.89** on every crate (the core declared 1.85, which it
  has not built with since it started using `if let` chains; the bindings declared none). 1.89 is
  the oldest toolchain the whole workspace was built and checked with. The workspace resolver is
  now `3`, so dependency updates respect it.

#### Unchanged

- `RollupEngine::new` still folds exactly one engine, does no translation, and still requires the
  same `Schema` instance. `AggregateSet::merge` is unchanged.

### Bindings

Updated to `0.3.5`. Bump the pinned `accreta` version to `0.7.0`. No binding source changes; the
merging rollup is not exposed through the bindings. `accreta-py` now requires PyO3 `0.29.3`, which
fixes `clippy::clone_on_copy` warnings that `#[pyclass(from_py_object)]` on `Copy` classes
triggered under `-D warnings`.

### Metrics (`accreta-metrics`)

Released as `0.3.5`. Updated the `accreta` dependency to `0.7.0`; no changes to the HTTP API.

---

## [0.6.0] - 2026-12-15

### Core (`accreta`)

#### Added

- **Explicit schema identity and compatibility** (phase 1 of `docs/schema-identity-and-sharding.md`).
  `Schema::same_instance` names the existing pointer-identity check, and
  `Schema::is_compatible_with` reports whether two independently built schemas define the same
  dimensions, measures and aggregates. `Schema::same_as` keeps its meaning (instance identity)
  and the pipeline still uses it. Dictionary contents are not part of compatibility.
- **Engine source binding** (phase 2 of the same document). Every `Engine` now stamps its batches
  with a `SourceId`, and a `RollupEngine` binds to the source of the first batch it applies
  (`RollupEngine::source`, `SealedBatch::source`). Dimension ids are local to an engine's
  dictionaries, so a `RollupEngine` that was handed a batch from a *different* engine used to
  accept it whenever the sequence and dictionary lengths happened to line up, and then resolved
  that engine's ids against the wrong dictionary. It is now rejected with
  `ApplyError::SourceMismatch`. A cloned `Engine` is a new source.
- **Stable `SchemaId`** (phase 3 of the same document). `Schema::id()` returns a 256-bit
  fingerprint (SHA-256) of a canonical, versioned encoding of the schema, and
  `Schema::descriptor()` returns that encoding so it can be exchanged and compared where
  correctness depends on it. Independently built equivalent schemas, in any process, get the same
  id. The encoding is documented in the new `schema_id` module and pinned by a test. It does not
  use `Hash`, `TypeId` or `type_name`. Computed once in `SchemaBuilder::build`.
- `Aggregator::canonical_config()` (default: empty) for settings that change an aggregate's
  results, such as precision. It is part of the descriptor and of `is_compatible_with`.
  `TDigest` reports its compression factor.
- `Aggregator::VERSION` (default `1`) and `AggregateFactory::version` /
  `AggregateFactory::is_compatible_with`. Bump `VERSION` when an aggregate's results change.

#### Changed

- `accreta` now depends on `sha2` (pure Rust) for the schema fingerprint.
- `Schema` carries one more `Arc`, so cloning it costs one extra reference-count increment.
- `ApplyError` has a new variant, `SourceMismatch`; exhaustive matches on it need an extra arm.
- A `RollupEngine` fed by one engine no longer accepts batches from another. Use one
  `RollupEngine` per engine and combine results by value
  (`RollupSnapshot::query_range_by_value`, `merge_grouped_by_value`).

### Bindings

Updated to `0.3.4`. Bump the pinned `accreta` version to `0.6.0`. No binding source changes; the new
schema compatibility API is not exposed through the bindings.

### Metrics (`accreta-metrics`)

Released as `0.3.4`.

#### Changed

- Updated the `accreta` dependency to `0.6.0`. No changes to the HTTP API.

---

## [0.5.1] - 2026-12-13

### Core (`accreta`)

#### Fixed

- **Dropped and malformed samples no longer grow the dimension dictionaries.** Dimension strings
  were interned before the engine decided that a sample was older than every retention window
  (and so discarded it), and, for iterators that do not report an exact length, before the
  number of dimensions was checked. Stale or malformed samples carrying unbounded identifiers
  therefore made the dictionaries grow forever although nothing was stored. A sample that will be
  dropped is now classified first; its shape is still validated, but nothing is interned.
  Exact-length iterators (arrays, slices, `Vec`s) are unchanged and allocation-free; other
  iterators are collected and counted before any value is interned. Ingest of a sample that is
  stored is about 4 ns slower in a whole-ingest microbenchmark (5-6%) and unchanged in the
  end-to-end ingest, seal and prune cycle.

#### Changed

- **`RollupEngine::snapshot()` and cloning a `RollupSnapshot` are now O(1) per level** instead of
  O(number of buckets). Each level is a persistent B+tree that snapshots share, and a write copies
  only the tree nodes on its path (at most 32 entries each) while a snapshot still shares them.
  No API change. Measured with 305,092 buckets: 10.6 ms -> 0.1 us. Plain apply speed is unchanged.
- The cost that remains while a snapshot is alive is now documented with measurements. The first
  apply after a snapshot is taken copies the open bucket of each of the six coarser levels with all
  of its groups (about 1.6 KB per group), which makes that apply about 1.5-1.65x slower at
  1,000-65,000 groups. It is paid on the thread that owns the `RollupEngine`, once per snapshot that
  is alive at the time of an apply, and it is inherent to isolating readers from aggregates that keep
  changing. Take snapshots at a modest rate and drop them when readers are done. The earlier
  descriptions of snapshots as "cheap" were too optimistic.

#### Added

- Example `snapshot_cost`.

### Bindings

Updated to `0.3.3`. Bump the pinned `accreta` version to `0.5.1`. No binding source changes.
The bindings embed the core, so rebuild them to pick up the fix.

### Metrics (`accreta-metrics`)

Released as `0.3.3`.

#### Changed

- Updated the `accreta` dependency to `0.5.1`. No changes to the HTTP API.

---

## [0.5.0] - 2026-12-13

### Core (`accreta`)

#### Fixed

- **Double counting in `rollup()` once retention had pruned children.** After a level had been
  pruned, the "merge into the existing parent" path merged each dirty child's *entire* state, so
  a child that was rolled up before and then received more data (late data, or simply the current
  minute accumulating) was added again on every sweep. Rollups now fold only each bucket's new
  contribution, exactly once. Regression test:
  `engine::tests::re_dirtied_child_is_not_double_counted_after_child_pruning`.

#### Added

- `Engine::ingest_with_outcome` (`IngestOutcome`: `Applied` / `LateFolded` / `Dropped`) and
  `Engine::stats()`. `ingest` keeps its signature and behaviour for non-pruned engines.
- `pipeline` module: `Engine::seal()` -> `SealedBatch`, `RollupEngine::apply`/`prune`/`snapshot`,
  and an immutable `RollupSnapshot`, for running ingestion, rollup and reads on different threads
  without locks. Plus `Engine::query_range_by_value` and `pipeline::merge_grouped_by_value` for
  combining results across shards.
- `Bucket::take_delta`/`has_pending_delta`, `Schema::same_as`, `DimensionDictionary::len`.
- Examples `shard_scaling` (multi-core scaling), `phase_cost` (cost and allocations per phase)
  and `hotpath_parts` (cost of each piece of one ingest).
- `tests/rollup_consistency.rs` (randomised differential tests against a brute-force oracle,
  including retention and heavy lateness) and `tests/pipeline_concurrency.rs` (multi-threaded).

#### Changed

- Rollup cost is proportional to new data instead of re-merging every child of each affected
  parent, and coarser levels are no longer rebuilt from children. In a 2M-sample run with a
  rollup every 5 simulated seconds, total rollup time went from 128 ms to 46 ms.
- `prune()` no longer depends on parent/child state: any bucket may be dropped except a second
  bucket with unfolded data.
- `ingest` reuses internal buffers and looks groups up by borrowed key, so the steady state
  allocates nothing (131 ns/sample vs 156 ns on the same machine and workload).
- Range queries start at the bucket containing the range instead of scanning every bucket.
- A wrong dimension count is rejected before anything is interned when the iterator reports an
  exact length (arrays, slices, `Vec`s).
- Maps keyed by engine-assigned integer ids (the per-bucket group maps) now use a fast, randomly
  seeded hasher (`foldhash`, Zlib licence) instead of SipHash, and the retention floor check on
  every sample no longer does generic time truncation. Measured on one thread (64 groups,
  retention on, ingest + seal + drop + prune): about 191 -> 164 ns/sample.
- New opt-in feature `fast-dictionary-hash` also uses the fast hasher for the string
  dictionaries (about 164 -> 140 ns/sample). It is off by default because dimension values are
  often client-supplied and the hasher is only minimally resistant to hash flooding.

#### Known issue

- Samples older than every level's retention window, and samples with the wrong number of
  dimensions passed as an iterator without an exact length, still interned their dimension
  strings before being discarded or rejected, so the dictionaries could grow without limit.
  Fixed in `0.5.1`.

### Bindings

Updated to `0.3.2`. Bump the pinned `accreta` version to `0.5.0` in each binding's manifest.
No binding source changes: engines built through the bindings pick up the rollup fix
automatically. The new core APIs (`ingest_with_outcome`, `seal` and the `pipeline` module) are
not exposed through the bindings yet.

### Metrics (`accreta-metrics`)

Released as `0.3.2`.

#### Changed

- Updated the `accreta` dependency to `0.5.0`. No changes to the HTTP API.

---

## [0.4.1] - 2026-10-14

### Core (`accreta`)

#### Added

- `Schema::dimensions()`, `Schema::dimension(id)` and `Schema::dimension_ids()`, mirroring the
  existing measure accessors. Dimension names are now readable from a built `Schema`.
- `Engine::resolve_dimension_value(dim, id)`, which resolves an interned `DimensionValueId` back
  to the string it was ingested as. It returns `None` for an unknown dimension or a value id the
  engine never issued, rather than panicking.
- Tests for both, and for `TDigest::quantile` interpolating between interior centroids and
  being monotonic in `q`.

#### Changed

- **BREAKING:** `DimensionDefinition::name` and `MeasureDefinition::name` are now
  `Arc<str>` instead of `&'static str`. Code that reads these fields by value must
  borrow or clone them (e.g. `&def.name`, `def.name.clone()`, `&*def.name`).
- `SchemaBuilder::dimension` and `SchemaBuilder::measure` now accept
  `impl Into<Arc<str>>` instead of `&'static str`. Existing callers passing string
  literals continue to compile unchanged; `String`, `&str`, `Box<str>` and
  `Cow<str>` are now accepted as well. Passing `&String` requires `.as_str()` or
  `.clone()`.
- `TDigest::quantile` results differ from earlier versions for the same input (smoothly
  interpolated instead of stepped). Code or tests that asserted on exact quantile values
  from `0.4.0` or earlier may need updating. The extremes (`q <= 0` and `q >= 1`) are
  unchanged and still return the exact `min` and `max`.

#### Fixed

- Schemas no longer require callers to leak memory to build a `Schema` from runtime
  strings. Previously every language binding and the HTTP service had to call
  `Box::leak` on each dimension and measure name, and those allocations were never
  reclaimed, even after the `Schema` and `Engine` were dropped. Names are now owned
  by the schema and freed with it.
- Bindings and services no longer need to mirror the engine's dimension dictionaries or track
  dimension names separately in order to resolve query results.
- `TDigest::quantile` no longer returns a flat step function. For quantiles falling between
  interior centroids, the interpolation start and end were both the left centroid's mean, so
  every `q` inside a centroid's weight range returned that centroid's mean. Quantiles are now
  linearly interpolated between neighbouring centroid means, with each mean placed at the
  midpoint of its weight span, `min` anchored at the lower end and `max` at the upper end.
  This also fixes the first and last centroids being treated asymmetrically, and a digest
  with a single centroid could previously never return a value below its mean.

#### Unchanged

- `Aggregator::NAME` and `AggregateFactory::name()` remain `&'static str`, since
  they come from types rather than runtime input.

#### Known issue

- `Engine::rollup()` could double count once retention had pruned the children of a bucket
  that was later updated again (late data, or a bucket still accumulating). Verified on `0.4.1`.
  Fixed in `0.5.0`.

### Bindings

Updated to `0.3.1`. Bump the pinned `accreta` version to `0.4.1` in each binding's manifest.
`TDigest` quantile queries through `accreta-ffi`, `accreta-node`, `accreta-wasm`, `accreta-py`
and `accreta-java` pick up the interpolation fix automatically; no binding source changes
are required for it.

#### `accreta-ffi`

- **Fixed:** `accreta_schema_builder_add_dimension` and `accreta_schema_builder_add_measure`
  no longer leak the name. The C string is borrowed and copied once, only if the builder keeps
  it. Duplicate dimensions and rejected measures (e.g. TDigest on a non-F64 measure) no longer
  allocate.
- **Fixed:** `accreta_schema_free` now releases all memory associated with a schema.
- **Removed:** `leak_c_str`.

#### `accreta-node`

- **Fixed:** `Engine::new` no longer leaks dimension, measure, or `__tdigest_shadow__<name>`
  names, including when construction fails partway through.
- **Changed:** removed the mirrored dimension dictionaries (`dict_names`, `dict_lookup`) and the
  lock-step update in `ingest`; dimension values are now resolved through
  `accreta::Engine::resolve_dimension_value`.
- **Changed:** removed the "one-time intentional leak" and "mirrored dictionaries" caveats from
  the module docs. Constructing engines repeatedly is now safe.

#### `accreta-wasm`

- **Removed:** the `INTERNED` name table and `intern()`, which are no longer needed. Module docs
  updated accordingly.

#### `accreta-py`

- **Fixed:** `SchemaBuilder.dimension()` and `SchemaBuilder.measure()` no longer leak names.
- **Removed:** `leak_str`.

#### `accreta-java`

- **Fixed:** `nativeDimension` and `nativeMeasureF64` no longer leak names.

### Metrics (`accreta-metrics`)

Released as `0.3.1`.

#### Changed

- Updated the `accreta` dependency to `0.4.1`.
- Dimension names are read from `Schema::dimensions()` instead of being tracked separately in
  `SchemaMeta`.
- Removed `dispatch::leak`. `register_measure` now takes `&str`.
- Updated module docs: schema names are no longer leaked, so the one-shot `POST /schema`
  restriction is no longer a memory-safety requirement (it remains a v1 API restriction).
- Quantile (`tdigest`) values returned by the API are now interpolated rather than stepped,
  via the `accreta` `0.4.1` fix. Expect small differences from previous responses for the
  same data.

---

## [0.4.0] - 2026-09-24

(unchanged)

## [0.3.0] - 2026-09-21

(unchanged)

## [0.2.0] - 2026-09-13

### Core (`accreta`)

#### Removed

- Removed the `average` aggregate. The mean can be calculated from `sum / count`.
