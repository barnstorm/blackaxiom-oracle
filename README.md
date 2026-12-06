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
- **Hypothetical Models (`oracle::model`)**: `HypotheticalModel` trait (`create_root`, `from_permitted`, `sample`, `terminal_result`, canonical `hash`, `release`) with isolated `BranchRng`, `ProviderModel` constructed from permitted facts through `nexus::Provider` (`SharedQuery::Facts`) with `Assumptions`, `source_frontier()`, and `is_stale()`, plus the `CardGameModel` hidden-information reference model (§15, §15.1, §28.3).
- **Generic Algorithms (`oracle::algorithms`)**: Directly callable without `DecisionRuntime` and/or wrapped as providers — Utility AI (`UtilityEvaluator`, `UtilityProvider`); resumable minimum-cost GOAP (`GoapSearch`, `GoapProvider`) with a zero admissible heuristic, where a condition is an exact `Condition::Is` (the compatible mode, also `GoapAction::exact` and a `GoapState` goal), `AtLeast`/`AtMost` on an integer fact or `Compare` between two facts, and an effect is a `Set` or a bounded `Effect::Add` (an unknown value makes a comparison false and an Add start from zero unless the action `requires_present`; a fact used as a number is refused with `InvalidSchema` when the problem gives it another type); HTN (`decompose_htn`), Rules (`evaluate_rules`), State Machine (`StateMachine`), Behavior Tree (`tick_bt`), Alpha-Beta adversarial search (`alpha_beta`), seeded MCTS (`mcts_search`), and finite-domain CSP (`solve_csp`, which refuses a constraint on an unknown variable with `UnknownReference`).
- **Runtime & C ABI (`oracle::runtime`, `oracle::abi`, `include/decision_sdk.h`)**: Provider lifecycle, `DecisionLease` fencing and safe authority transfer, resumable job execution, job scheduling with triggers (`Interval`, `Deadline`, `UnexpectedOutcome`, `Event`), outcome-driven reevaluation, `STALE_CONTEXT` frontier validation, obsolete job cancellation, fair round-robin scheduling with aging, queue depth and oldest job age reporting, result deduplication, failure isolation, same-tick provisional commit/abort, checksummed checkpoints, read-only `RuntimeInspector`, and the full `dec_*` C ABI.
