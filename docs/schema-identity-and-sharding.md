# Accreta: Schema Identity and Sharding

**Purpose. **Establish the design principles for parallel aggregation and a future high-throughput processing runtime, while preserving correctness and keeping synchronization out of the ingestion hot path.

# **1. Context and objective**

Accreta is designed to provide efficient, mergeable aggregation over time periods while keeping memory consumption low. The next architectural step is to support parallel and eventually distributed processing.

**Guiding principle: **Share immutable definitions; keep mutable ingestion and aggregation state local to each worker; merge results through explicit compatibility checks.

# **2. Schema identity: three distinct concepts**

| **Concept** | **Meaning** | **Example** |
| - | - | - |
| **Instance identity** | Two schemas share the same underlying allocation. | Both reference the same Arc. |
| **Structural equality** | Two schemas have identical definitions. | Same dimensions, measures and periods. |
| **Semantic compatibility** | Two schemas produce interchangeable aggregation results. | Same definitions, aggregator versions and configurations. |

The current `Schema::same_as()` uses `Arc::ptr_eq()` for dimensions and measures. This is a fast instance-identity check, but independently constructed equivalent schemas can fail it.

**Proposed direction: **Retain pointer identity as a fast path, but add an explicit semantic compatibility check. Do not silently change the meaning of `same_as()`.

Illustrative API:

```rust
impl Schema {
    pub fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.definition, &other.definition)
    }

    pub fn is_compatible_with(&self, other: &Self) -> bool {
        self.definition.id == other.definition.id
            && self.definition == other.definition
    }
}
```

Compatibility must cover every property that can affect results, including:

- Dimension definitions, ordering, types and relevant encoding/null semantics.

- Measure definitions, ordering and types.

- Aggregator identity, version and configuration.

- Time-period, calendar and timezone semantics.

- Relevant overflow, NaN and floating-point behavior.

- Any other option that changes aggregation results.

Custom aggregators need stable, explicit identifiers and versions. Rust TypeId is not a suitable cross-process identity.

# **3. Stable schema identity across processes**

Pointer identity is useful within a process, but cannot identify equivalent schemas across processes or machines. For future serialization and distributed processing, consider a stable SchemaId, for example a 256-bit fingerprint derived from a canonical representation of the schema definition.

- Use canonical serialization; do not rely on Rust’s default Hash implementation for stable cross-process identity.

- Include aggregator IDs, versions and canonical configuration in the fingerprint input.

- Treat the fingerprint as an identifier, not an infallible proof: retain or exchange the canonical descriptor for validation where correctness requires it.

This does not necessarily need to be implemented immediately. First agree on the compatibility contract; introduce the stable ID when serialization or cross-process exchange becomes a concrete requirement.

# **4. Dimension dictionaries: the sharding problem**

Dimension dictionaries translate logical values into compact integer IDs. If each worker builds its own dictionary, the same logical value can receive different IDs.

| **Worker** | **Local ID 0** | **Local ID 1** | **Local ID 2** |
| - | - | - | - |
| **Worker 1** | Bulgaria | Germany | France |
| **Worker 2** | Germany | France | Bulgaria |

**Correctness rule: **Dictionary IDs are local implementation details. Never compare or merge IDs from different dictionaries as if they were globally meaningful.

# **5. Dictionary ownership options**

## **Option A — Shared global dictionary**

- All workers use the same dictionary and therefore the same IDs.

- Simplifies merging and avoids dictionary translation.

- Introduces shared mutable state and potential synchronization/contention on dictionary updates.

## **Option B — Worker-local dictionaries**

- Each worker maintains its own dictionary and can ingest independently.

- Avoids a shared mutable dictionary on the hot path.

- Requires dictionary-ID translation when aggregation states are merged.

**Preferred direction: **Worker-local dictionaries, because they better support independent, high-throughput workers.

# **6. Proposed ownership boundaries**

| **Component** | **Ownership / responsibility** |
| - | - |
| **Schema definition** | Shared and immutable. |
| **Schema ID** | Derived from the schema definition. |
| **Dimension dictionary** | Local to an aggregation-state instance. |
| **Dictionary IDs** | Local implementation details; not part of schema compatibility. |
| **Buckets and aggregation state** | Mutable state owned by a worker. |
| **Snapshots** | Immutable read views. |
| **Cross-worker merge** | Explicit coordination, compatibility validation and dictionary remapping. |

Two workers can have different dictionary contents and still be schema-compatible. Dictionary contents describe the state accumulated by a worker; they do not define the aggregation semantics.

# **7. Cross-worker merge procedure**

1. Receive aggregation states or sealed batches from workers.

2. Validate schema compatibility.

3. Build a mapping from source dictionary IDs to destination dictionary IDs.

4. Translate dimension keys using that mapping.

5. Merge corresponding aggregate states.

6. Produce a consistent combined state or immutable snapshot.

The merge operation must preserve the semantics of every aggregation type. Custom aggregators must provide correct merge behavior; schema compatibility alone does not make an arbitrary state mergeable.

# **8. Sharding strategies**

## **A. Key-based partitioning**

- Route samples with the same logical dimension key to the same worker.

- Reduces duplicate aggregation states and merge work.

- Can overload one worker when keys are skewed or a hot key dominates.

- Requires consistent hashing and equality checks to handle hash collisions safely.

## **B. Independent local aggregation**

- Distribute input across workers; multiple workers may aggregate the same logical key independently.

- Keeps workers independent and handles skew more flexibly.

- Requires dictionary remapping and consolidation of duplicate logical keys.

**Recommendation: **Make independent local aggregation the fundamental capability. Treat key-based partitioning as an optional runtime optimization, not a requirement imposed on Accreta Core.

# **9. Relationship to the current Accreta architecture**

The existing Engine → SealedBatch → RollupEngine → Snapshot flow is a useful foundation: ingestion, rollup processing and immutable reads already have distinct ownership boundaries. The parallel architecture can extend this model:

- Workers own their mutable state.

- Sealing transfers ownership of pending contributions.

- Rollup processing remains independently executable.

- Snapshots provide immutable read views.

- A merge coordinator combines compatible worker states.

Preserve the existing design where possible. Avoid introducing a separate runtime abstraction before the current ownership and merge paths have been examined.

# **10. Suggested implementation sequence**

| **Phase** | **Work** | **Outcome** |
| - | - | - |
| **1** | Clarify schema identity and compatibility. | An explicit correctness contract. |
| **2** | Clarify ownership of schema definitions and dictionaries. | Clean immutable/mutable boundaries. |
| **3** | Introduce a stable SchemaId when needed. | Cross-instance identification. |
| **4** | Implement dictionary remapping. | Correct cross-worker merging. |
| **5** | Test independently aggregated states. | Evidence of merge correctness. |
| **6** | Benchmark multiple workers and merge costs. | Measured scaling behavior. |
| **7** | Add runtime scheduling, bounded queues and backpressure. | Production-oriented processing engine. |

# **11. Essential correctness tests**

- Independently constructed but semantically equivalent schemas can merge.

- Different aggregator configurations or custom aggregator versions cannot merge.

- Different dictionary insertion orders produce identical logical results.

- Empty and partially populated dictionaries merge correctly.

- Dimension values introduced after initial ingestion are handled correctly.

- Multiple workers aggregating the same key produce the same result as a single worker.

- Merge order does not change results where the aggregation operation is expected to be associative.

# **12. Decisions for the team**

1. Should `Schema::same_as()` remain an identity check, with a separate compatibility API?

2. Which schema properties belong in the compatibility contract?

3. Should dictionaries belong to aggregation-state instances rather than the ingestion layer alone?

4. Should worker-local dictionaries be the default architecture?

5. Should independent local aggregation be the fundamental sharding model?

6. Should `SchemaId` be introduced now, or when serialization and distributed processing become concrete requirements?

7. Where should dictionary remapping and cross-worker merging live: Accreta Core or the future runtime?

# **13. Overall recommendation**

Keep the architecture deliberately simple: Accreta Core defines aggregation semantics and provides mergeable aggregation state; schema definitions are immutable and shareable; dimension dictionaries are local to aggregation-state instances; workers own and modify their state independently; merging is explicit and validated; and the runtime handles partitioning, worker lifecycle, queues, backpressure and coordination.

**Most important architectural boundary: **Do not couple schema identity to dictionary identity. They represent different things and have different lifecycles.

This is an architectural proposal, not yet a mandate to refactor. Before implementation, inspect the current Schema, DictView, AggregateSet and pipeline ownership/merge paths. The objective is to establish sound contracts with the smallest necessary changes.

# **Implementation status**

| **Phase** | **Status** |
| - | - |
| **1** Schema identity and compatibility | Done in 0.6.0: `Schema::same_instance`, `Schema::is_compatible_with`, `Aggregator::VERSION`. |
| **2** Ownership of definitions and dictionaries | Done in 0.6.0: schema definitions are shared and immutable; dictionaries belong to the `Engine` that issued the ids, and a `RollupEngine` is bound to one source (`SourceId`, `ApplyError::SourceMismatch`). |
| **3** Stable `SchemaId` | Done in 0.6.0: `Schema::id`, `Schema::descriptor`, `Aggregator::canonical_config`. |
| **4** Dictionary remapping | Done in 0.7.0: `RollupEngine::merging` translates each engine's dictionary ids into the rollup's own dictionary. The mechanism lives in core; scheduling, queues and backpressure do not. |
| **5** Tests of independently aggregated states | Done in 0.7.0: `tests/multi_source_merge.rs` covers every test in section 11. |
| **6** Benchmarks of workers and merge cost | Done in 0.7.0 for merge cost and coordinator capacity (`merge_scaling`, `rollup_apply`; results in `docs/performance.md`). The live pipeline was measured on the 4-core laptop: one merging applier saturates at about 5 M samples/s, which bounds the pipeline from about 2 producers up; a second applier with groups split by key restored it to 0.93x of the producers' rate at 3 producers. |
| **7** Scheduling, bounded queues, backpressure | Not in core; belongs to the runtime. |

# **Using it**

The phases above are usable from `accreta` 0.7.0. The short version, with runnable programs in
`accreta/examples/`:

```rust
// Phase 1 and 3: is it the same instance, is it equivalent, what is its stable id?
assert!(a.is_compatible_with(&twin));      // independently built, same definition
assert_eq!(a.id(), twin.id());             // examples/schema_identity.rs

// Phase 2 and 4: one engine per worker, each with its own dictionary; one rollup to merge them.
let mut rollup = RollupEngine::merging(schema());
rollup.apply(worker_a.seal())?;            // examples/merging_engines.rs
rollup.apply(worker_b.seal())?;
```

`RollupEngine::new` stays the cheaper choice when one engine feeds the rollup, and it rejects
batches from any other engine. How many appliers a deployment needs, and how to split the groups
between them, is measured in `docs/performance.md` (`examples/merge_scaling.rs`).
