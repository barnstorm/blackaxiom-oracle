# BlackAxiom ORACLE

**What it is for.** ORACLE supplies decision algorithms and the contract for decision providers. It holds no authoritative state: ANIMUS, EDICT or a host calls it and acts on the answer. How the packages divide the work: [BlackAxiom architecture](https://github.com/barnstorm/blackaxiom-nexus/blob/main/ARCHITECTURE.md).

Engine-independent decision provider SDK, optional runtime, hypothetical model contract, generic decision algorithms, and native C ABI (`include/decision_sdk.h`).

Depends only on `blackaxiom-nexus` (`../blackaxiom-nexus`). Never links to EDICT, ANIMUS, OMEN, or any game engine (`DEC-001`).

```
cargo test
cargo run --release --bin oracle -- eval utility
cargo run --release --bin oracle -- eval goap
cargo run --release --bin oracle -- eval csp
cargo run --release --bin oracle -- bench 10000
```

## Implemented (full specification coverage)

- **Protocol (`oracle::protocol`)**: Versioned `ProviderDescriptor`, immutable `DecisionContext`, `DecisionResult`, `JobStatus`, `ResultKind`, `WorkBudget` (monotonic work accounting), and external `DecisionMessage` (§5, §7, §9–12, §18).
- **Providers (`oracle::provider`)**: `DecisionProvider` trait with `prepare`/`commit`/`abort` provisional state (§20), `HostCallbackProvider` (game-native callbacks), `RecordedProvider` (deterministic replay of nondeterministic responses), and `ExternalEndpointProvider` (nonblocking message pump).
- **Profiles & Arbitration (`oracle::profile`, `oracle::arbiter`)**: Versioned `DecisionProfile` with capability/schema/cycle validation and semantic diff; 8-step `Arbiter` enforcing hard constraints, incompatible scopes, resource budgets, multi-objective policies (`PriorityWithCommitment`, `Lexicographic`, `WeightedNormalized`, `Pareto`), and interruption policies.
- **Hypothetical Models (`oracle::model`)**: `HypotheticalModel` trait with isolated `BranchRng`, plus the `CardGameModel` hidden-information reference model (§15, §28.3).
- **Generic Algorithms (`oracle::algorithms`)**: Directly callable without `DecisionRuntime` and/or wrapped as providers — Utility AI (`UtilityEvaluator`, `UtilityProvider`), resumable A* GOAP (`GoapSearch`, `GoapProvider`), HTN (`decompose_htn`), Rules (`evaluate_rules`), State Machine (`StateMachine`), Behavior Tree (`tick_bt`), Alpha-Beta adversarial search (`alpha_beta`), seeded MCTS (`mcts_search`), and finite-domain CSP (`solve_csp`).
- **Runtime & C ABI (`oracle::runtime`, `oracle::abi`, `include/decision_sdk.h`)**: Provider lifecycle, `DecisionLease` fencing and safe authority transfer, resumable job execution, result deduplication, failure isolation, same-tick provisional commit/abort, checksummed checkpoints, read-only `RuntimeInspector`, and the full `dec_*` C ABI.
