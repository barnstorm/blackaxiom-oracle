# Decision Provider SDK

## Architecture and implementation specification

**Version:** 0.1 | **Status:** Implementation baseline

## 1. Purpose

Implement an engine-independent decision-provider contract and a set of optional native libraries. Enable a game developer to implement decisions directly in game code, use a supplied decision algorithm, integrate an existing AI system, or implement an external decision service.

Support real-time games, turn-based games, abstract games, persistent simulations, and conditional progression systems. Do not require spatial entities, characters, a game engine, a world simulation, or a specific decision algorithm.

Use `shall` for a mandatory requirement, `should` for a recommended requirement, and `may` for a permitted alternative. Each example defines a reference implementation or test case. Keep domain rules in domain content or a registered domain provider.

## 2. System objectives

- DEC-001: The SDK shall operate without PWSE, A-Life, CNG, or a game engine.
- DEC-002: A host shall be able to use its own decision code without linking to an algorithm library.
- DEC-003: A host shall be able to use an external decision provider without implementing its decision algorithm locally.
- DEC-004: A consumer shall be able to compose providers from different implementations in one decision profile.
- DEC-005: A decision provider shall not require direct access to another component's private state.
- DEC-006: A consumer shall be able to replace a provider without changing its action or outcome schemas.
- DEC-007: The SDK shall support synchronous decisions and resumable decision jobs through a common contract.
- DEC-008: The SDK shall distinguish a proposed decision from an authorized and committed operation.
- DEC-009: The SDK shall support bounded work, observer-scoped information, and reproducible execution.
- DEC-010: The SDK shall not prescribe goals, planning methods, world rules, or game-specific behavior.

## 3. Components and dependencies

| Component | Responsibility |
|---|---|
| `decision-protocol` | Versioned context, result, capability, job, and state schemas |
| `decision-core` | Optional job registry, scheduling, composition, arbitration, provider lifecycle |
| `decision-ffi` | Native ABI, callback registration, message-pump interface |
| `decision-model` | Hypothetical model and evaluation interfaces |
| `decision-algorithms-*` | Independently consumable generic algorithm implementations |
| `decision-adapters-*` | Consumer, engine, host, script, and transport adapters |
| `decision-testkit` | Conformance fixtures, fault injection, replay, and performance tests |
| `decision-tools` | Profile validation, trace inspection, benchmarking, and authoring APIs |

Compile each optional algorithm independently. Depend on common protocol types or small abstract interfaces, not on a simulation engine. Do not require the decision core for direct use of an algorithm. Implement compatibility with the Simulation Integration SDK as an optional adapter. Do not duplicate clock ownership, authoritative state, or action execution.

```mermaid
flowchart TD
    C[Game, A-Life, CNG, PWSE or custom consumer] --> P[Decision protocol]
    C --> O[Optional decision core]
    O --> P
    P --> H[Game-native provider]
    P --> N[Native plugin]
    P --> R[External service]
    P --> U[Human controller]
    P --> S[Script or sandboxed provider]
    H --> M[Optional model and algorithm libraries]
    N --> M
    S --> M
```

## 4. Deployment and integration modes

| Mode | Implementation | Dependency requirement |
|---|---|---|
| Game-native | Consumer implements decision functions in its own code | Protocol only; use generated types or an equivalent schema implementation |
| Direct algorithm | Game calls a generic algorithm directly | Selected algorithm library only |
| In-process provider | Consumer registers callbacks or a provider instance | Protocol and selected binding |
| Static plugin | Provider is linked into the application | Protocol and selected provider |
| Dynamic plugin | Provider is loaded from a shared library | Native ABI and selected provider |
| Sandboxed provider | Script or WebAssembly module uses a restricted host interface | Protocol and sandbox adapter |
| External service | Separate process or remote service returns decisions | Protocol and transport adapter |
| Human provider | UI supplies a decision in response to a prompt | Protocol and host UI |
| Composite | Different modes operate in the same profile | Selected providers; optional core |

The consumer may implement routing, scheduling, and arbitration directly. The consumer shall not require `decision-core` when it already implements those functions. A provider may implement the protocol without linking any SDK binary. Publish protocol schemas, canonical encoding fixtures, and conformance tests separately from the binaries.

### 4.1 Reference integration configurations

```text
Game A -> game-native decision code -> host action validator
Game B -> A-Life -> game-native callback -> world provider
Game C -> A-Life -> native GOAP plugin -> world provider
Game D -> A-Life -> external decision service -> world provider
Game E -> CNG -> external selection provider -> CNG arbitration
Game F -> game-native controller -> generic search library -> game model
```

The arrows identify logical calls and message exchanges. A provider shall return a decision result to the consumer. It shall not bypass the consumer to mutate live world state.

## 5. Terms and common data

| Term | Definition |
|---|---|
| Consumer | Component that requests and uses a decision |
| Provider | Component that computes or supplies a decision result |
| Decision subject | Identified individual, collective, system, or narrative scope for which a decision is requested |
| Decision stage | Typed operation in a decision pipeline |
| Profile | Configuration of stages, providers, scheduling, authority, and arbitration |
| Decision context | Immutable, authorized input view for a decision job |
| Frontier | Provider revision, event cursor, and logical time that identify an input view |
| Job | One bounded or resumable evaluation of a context |
| Proposal | Candidate result that has not received execution authorization |
| Decision lease | Revocable permission to supply decisions for a subject and scope |
| Hypothetical model | Isolated representation used to evaluate possible developments |
| Work unit | Declared, countable unit of provider computation |

Use stable qualified identifiers for consumers, subjects, providers, stages, profiles, jobs, and operations. Use opaque revisions. Use signed 64-bit logical ticks with an explicit tick unit. Use typed scalar values and declare numeric precision. Distinguish unknown, absent, null, false, and zero. Preserve canonical ordering of unordered collections for deterministic hashing.

## 6. Authority and state ownership

### 6.1 Default allocation

| State or function | Owner |
|---|---|
| World facts and committed effects | World authority or host |
| Observer access and persistent beliefs | Configured cognition or world authority |
| Agent motivations and goals | A-Life, host, or delegated decision authority |
| Active plans and decision commitments | Configured decision consumer |
| Algorithm continuation and private search state | Provider |
| Narrative eligibility, obligations and occurrences | CNG |
| Decision selection and authority scopes | Consumer or configured coordinator |
| Logical time | Host or designated clock authority |
| Physical execution | Authorized executor |

Register ownership when the consumer starts. A provider shall only write its private working state, unless an explicit authority contract delegates another scope. All externally visible changes shall pass through a typed result and the corresponding authority. A proposal shall not reserve a resource, transfer ownership, create a narrative occurrence, or modify a persistent belief by itself.

Decision authority and execution authority shall remain separate. A decision lease does not authorize a world mutation. An execution lease does not authorize selection of unrelated decisions.

### 6.2 Authority transfer

Transfer control between a human, game-native controller, plugin, or external service at a declared safe boundary.

1. Suspend new jobs in the affected scope.
2. Reconcile pending results and active commitments.
3. Revoke the old decision lease.
4. Increment the decision epoch.
5. Export transferable semantic state if required.
6. Register the new provider and validate required capabilities.
7. Grant a new lease and resume scheduling.

Reject a result with a revoked epoch. Define whether an existing action continues, reaches a safe point, or is cancelled. Do not implicitly cancel a committed action because the decision provider changes. Do not require transfer of private algorithm state between incompatible providers. Transfer canonical goals, commitments, beliefs, and plan references when permitted.

## 7. Provider discovery and lifecycle

A provider descriptor shall contain the following fields:

```yaml
id: example:local_tactical
implementation_version: 1.0.0
protocol: {major: 1, min_minor: 0, max_minor: 0}
stages: [candidate_generation, action_selection]
context_schemas: [decision:action_context@1]
result_schemas: [decision:action_proposal@1]
required_capabilities: [belief.read, action.enumerate]
optional_capabilities: [model.branch]
execution:
  modes: [immediate, resumable]
  concurrency: per_instance_serial
  determinism: deterministic
  checkpoint: supported
  work_units: [candidate_evaluation]
state_schema: example:tactical_state@1
```

The registry shall verify protocol compatibility, supported stage types, schemas, trust profile, capability requirements, thread restrictions, and state migration support. Reject a profile that cannot satisfy mandatory capabilities. Do not silently substitute a provider with different semantics.

Use lifecycle states `created`, `configured`, `ready`, `draining`, `stopped`, and `failed`. Allow configuration changes only at declared boundaries. Cancel or reconcile outstanding jobs before unloading a plugin. Record provider identity, implementation version, configuration hash, and deterministic capability in each session manifest.

## 8. Decision stages and composition

A consumer may use a complete end-to-end provider or a pipeline of independently replaceable stages. Define a stage by its input schema, output schema, capabilities, authority scope, and execution contract.

| Stage | Input | Output |
|---|---|---|
| Observation processing | Authorized observation batch | Normalized observations |
| Inference | Belief view and evidence | Proposed belief changes with provenance |
| Motivation | Needs, preferences, commitments | Ranked motivations |
| Goal selection | Candidate goals and priorities | Goal proposal |
| Candidate generation | Goals, capabilities, permitted operations | Candidate set |
| Planning | Goal, model, action definitions | Plan or partial plan |
| Evaluation | Candidate or hypothetical state | Score, confidence, or vector of objectives |
| Action selection | Candidate set and evaluations | Ranked proposals or selected intent |
| Assignment | Tasks, subjects, constraints | Proposed allocation |
| Arbitration | Competing proposals, commitments | Selected proposal set |
| Adaptation | Committed outcomes, observations | Proposed policy or memory update |

An execution controller shall use the execution interface, not the decision interface, to perform an operation. A behavior tree may operate as a decision provider, execution controller, or both through separate registered interfaces.

A pipeline shall declare dataflow edges and result mappings. Validate stage compatibility before activation. Reject dependency cycles unless a bounded feedback stage explicitly defines iteration limit and termination. Support optional stages, branching, fan-out, fan-in, and hierarchical composition. A consumer may omit every default stage and use one provider that directly produces an action proposal.

### 8.1 Profile example

```yaml
id: demo:combatant
version: 1
providers:
  - {id: reflex, implementation: host:local_reactions}
  - {id: motivation, implementation: native:utility}
  - {id: planner, implementation: native:goap}
  - {id: advisory, implementation: remote:custom_decider}
stages:
  - id: urgent_reaction
    type: action_selection
    provider: reflex
    trigger: urgent_observation
    scope: local_action
    budget: {candidate_evaluation: 32}
  - id: choose_goal
    type: goal_selection
    provider: motivation
    interval_ticks: 20
  - id: create_plan
    type: planning
    provider: planner
    inputs: [choose_goal]
    trigger: goal_changed
    budget: {node_expansion: 2000}
  - id: alternative_plan
    type: planning
    provider: advisory
    inputs: [choose_goal]
    trigger: explicit_request
    fallback: create_plan
arbitration:
  policy: priority_with_commitment
  ordered_classes: [urgent, assigned, routine]
```

This configuration mixes native game logic, reusable algorithm plugins, and an external decider. The host shall bind implementation IDs to registered providers. Reject unresolved IDs. The profile shall not include transport credentials.

## 9. Decision context

The consumer shall create an immutable context for each job. Include only the information permitted for the subject and provider. Declare optional model capabilities separately from authoritative queries.

```json
{
  "job_id": "session:job:42",
  "subject": {"namespace": "game", "id": "agent.17"},
  "stage": "planning",
  "profile": "demo:combatant@1",
  "decision_epoch": 3,
  "logical_tick": 120,
  "frontier": {"world": "r108", "beliefs": "b52"},
  "observer_scope": "agent.17",
  "goals": ["restore_resources"],
  "belief_view": {"id": "view.42", "hash": "example-content-hash"},
  "action_schema_refs": ["demo:travel@1", "demo:trade@1"],
  "commitment_refs": ["commitment.4"],
  "model_capabilities": ["model.branch"],
  "budget": {"node_expansion": 2000, "query": 30},
  "random_stream": {"id": "agent.17/job.42", "counter": 0}
}
```

Bind query tokens to the job, observer scope, frontier, permitted schemas, and expiry. A provider shall not use a token to access live state outside its frontier. If a snapshot becomes unavailable, return `STALE_CONTEXT` and request a new decision. Do not silently combine facts from different revisions. Include units, confidence, provenance, freshness, and unknown values when required by the schema.

A context may use a packed array view for local performance, a serialized projection for remote operation, or an opaque query handle. The representations shall expose equivalent authorized values. A host shall not transmit a raw pointer to a remote provider.

## 10. Decision result contract

| Result kind | Meaning |
|---|---|
| `action_proposal` | Attempt a typed operation |
| `plan_proposal` | Proposed ordered or dependency-linked actions |
| `goal_proposal` | Establish or revise a desired condition |
| `assignment_proposal` | Delegate an objective or task |
| `belief_update` | Proposed observation or inference update |
| `candidate_set` | Bounded alternatives for another stage |
| `evaluation` | Score or objective vector |
| `information_request` | Request permitted observations or clarification |
| `wait` | Reevaluate at a tick or matching event |
| `no_decision` | No recommendation from this provider |

```json
{
  "job_id": "session:job:42",
  "result_id": "session:result:42:1",
  "decision_epoch": 3,
  "status": "completed",
  "kind": "action_proposal",
  "frontier": {"world": "r108", "beliefs": "b52"},
  "proposal": {
    "action_type": "demo:trade@1",
    "parameters": {"source": "market.2", "quantity": 5}
  },
  "dependencies": ["belief.market_available", "commitment.4"],
  "score": {"scale": "demo:utility@1", "value": 700},
  "work_used": {"node_expansion": 125},
  "reason_code": "GOAL_PROGRESS",
  "valid_until_tick": 125
}
```

Use explicit job status values `queued`, `running`, `waiting_input`, `completed`, `partial`, `budget_exhausted`, `cancelled`, `expired`, `failed`, and `unsupported`. A partial result shall identify its completeness, dependencies, validity, and required continuation. Only dispatch a partial plan when the consumer policy explicitly permits its executable prefix.

A score shall declare its units or scale, direction, and interpretation. Do not compare unrelated scores without an explicit normalization or arbitration rule. Preserve unknown estimates. Do not require an algorithm to provide a meaningful numeric confidence when it has no calibrated confidence model.

The consumer shall validate result schemas, job identity, decision epoch, authority scope, dependencies, deadline, and action parameter types before acceptance. Revalidate the selected operation against authoritative conditions before dispatch. Record the decision result separately from the action outcome.

## 11. Job lifecycle and scheduling

```mermaid
stateDiagram-v2
    [*] --> Queued
    Queued --> Running
    Queued --> Cancelled
    Running --> WaitingInput
    WaitingInput --> Running
    Running --> Partial
    Partial --> Running
    Running --> Completed
    Running --> BudgetExhausted
    Running --> Failed
    WaitingInput --> Expired
    Running --> Cancelled
    Partial --> Cancelled
    WaitingInput --> Cancelled
```

A job shall have a stable identifier, context hash, provider version, decision epoch, deadline, budget, and current status. A job shall transition to one terminal status. `partial` is a nonterminal state unless the consumer explicitly closes the job and accepts the partial result. A completed job may return `no_decision`.

### 11.1 Immediate provider

1. Construct the authorized context.
2. Call the provider with a finite work budget.
3. Receive a result or a declared limit condition.
4. Validate the result.
5. Submit the accepted proposal to the consumer's normal arbitration and action path.

An immediate provider shall not wait for network I/O. It shall return `waiting_input` through a resumable adapter or reject unsupported asynchronous work. A host may run trusted immediate code inline on its designated decision thread.

### 11.2 Resumable provider

Call `begin` once for each job. Call `advance` with bounded work slices until completion, cancellation, expiration, or failure. Preserve the continuation between calls. Deliver requested observations and model responses through the job's message interface. A job waiting for input shall not consume scheduling slices continuously.

Use triggers, logical schedules, explicit requests, and dependency invalidation to schedule jobs. Apply minimum reevaluation intervals, commitment periods, hysteresis, and cooldowns where specified by the profile. Cancel obsolete jobs when the decision epoch changes. Apply a deterministic order when several jobs are ready: `(due_tick, priority_class, subject_id, stage_id, job_id)`. Define descending priority-class comparison explicitly in the profile.

## 12. Work budgets and operational limits

A provider shall declare the units that it consumes. Examples include node expansions, evaluated candidates, solver iterations, hypothetical transitions, model queries, and generated tokens. Do not treat different units as interchangeable. The consumer shall allocate separate limits for each unit and optionally measure wall-clock time for operational protection.

A work slice shall include the remaining job budget and a per-call limit. The provider shall report cumulative consumption. The consumer shall reject decreasing consumption counters. A provider shall stop at a documented safe point before exceeding a hard work limit. A native algorithm shall not rely on a scheduler callback to interrupt arbitrary code.

For an untrusted provider, enforce memory, CPU, message, and query limits outside the provider. For a trusted in-process callback, require cooperative limits. Run a provider that cannot return within the required execution time in an isolated process or worker. A consumer shall not forcibly unload code while a callback executes.

Use fair scheduling across subjects. Define priority classes and aging rules. Preserve pending job state when a frame budget is exhausted. Report queue depth, oldest job age, budget exhaustion, and expired results. A fallback shall be explicit. It may retain the current valid plan, select a configured local policy, wait, or produce no action. A fallback shall not bypass world validation.

## 13. Arbitration, commitments, and interruptions

Arbitration shall select a compatible set of proposals from one or more providers. Each proposal shall declare the scope of its requested action, resource requirements, mutually exclusive activities, dependencies, and interruption policy when applicable.

The reference arbiter shall perform these steps:

1. Remove invalid, expired, or unauthorized proposals.
2. Check hard constraints and active commitments.
3. Group proposals by incompatible control scope.
4. Rank eligible alternatives with the configured comparison policy.
5. Resolve equal ranks with stable identifiers or a declared random stream.
6. Select a compatible set within its resource and dispatch budget.
7. Record selected and rejected proposal IDs with reason codes.
8. Submit selected proposals to the applicable action authority.

Use a declared comparison policy for multi-objective scores. Implement lexicographic, weighted-normalized, and Pareto candidate policies as optional reference policies. A hard constraint shall not become a score penalty. An arbiter shall not change the meaning of a provider's proposed action.

An interruption request shall identify the active commitment, requested replacement, interruption class, and safe-point rule. An emergency priority shall not override an uninterruptible transaction. The execution owner shall acknowledge cancellation or suspension before an incompatible operation starts. A refused interruption shall leave the original operation in its declared state.

## 14. Hierarchical and collective decisions

A decision subject may represent an individual, a squad, an organization, a game player, a set of resources, or a narrative scope. The consumer shall define subject identity, accessible information, controlled scope, and available capabilities. Do not assume that a subject has a body or a location.

Represent delegated work as an assignment proposal. Include issuer, recipient, goal, constraints, resources, deadline, priority, refusal policy, and reporting requirements. Validate the issuer's assignment authority. An accepted assignment shall establish a commitment through the appropriate authority, not through a direct mutation by the planning module.

A subordinate provider may plan within its assigned scope. It shall not assume access to the delegator's private knowledge or resources. Report progress and outcomes through the declared interface. Detect delegation cycles and bound hierarchy depth. Define authority for overlapping assignments. Permit a shared plan to contain per-subject roles and action dependencies without duplicating the plan for every subject.

## 15. Hypothetical model contract

Provide a separate model interface for decision algorithms that evaluate alternative states. The model shall not require an authoritative transaction for each hypothetical operation. An application may implement its own compact board, card, grid, graph, economic, or symbolic model. PWSE may provide isolated branches when full domain fidelity is required.

| Operation | Result |
|---|---|
| `describe_model` | Capabilities, model version, numeric semantics |
| `create_root` | Model handle from an authorized decision context |
| `enumerate_actions` | Bounded, typed candidate page |
| `fork` | Independent child handle |
| `apply` | Hypothetical outcome or rejection |
| `undo` | Restored prior state when reversible capability is supported |
| `sample` | Hypothetical stochastic outcome |
| `observe` | Authorized model view for a specified perspective |
| `evaluate` | Domain-defined score or objective vector |
| `terminal` | Terminal state and permitted result |
| `hash` | Canonical model identity for equivalence testing |
| `release` | Release model resources |

Negotiate capabilities independently. A provider may implement a deterministic successor function without sampling or undo. A generic algorithm shall declare the capabilities it requires. A transition model shall identify legal actions or validate candidates before applying them. An invalid model action shall not mutate its input state. A branch shall not modify its parent or send live requests.

Support immutable, copy-on-write, reversible, and application-specific state representations. Do not impose a universal object representation on high-performance model implementations. Use opaque model handles and typed actions across the boundary. Define hash collision handling when a hash is used to identify equivalent search states.

### 15.1 Hidden information

Construct the root from the decision subject's authorized observations and beliefs. Do not clone the unrestricted live world and give the decision provider access to hidden fields. A belief-sampling provider shall generate possible hidden states consistent with permitted evidence. A sampled hidden state shall be identified as hypothetical, not as knowledge of the actual state. The algorithm shall use information-set or other declared observation semantics when required by its decision model.

Chance outcomes shall use the job's private random stream. Hypothetical sampling shall not advance the live world's random stream. The consumer shall revalidate the selected action against the current world before execution. A hypothetical outcome shall not appear in a live world journal or become an agent belief solely because the algorithm evaluated it.

## 16. Standard algorithm libraries

The baseline SDK shall provide reference implementations for the following algorithms as separate modules. A consumer may replace any module with its own implementation. Each module shall expose a direct library API and an optional decision-provider adapter. Do not require an A-Life agent object to call a generic algorithm.

| Module | Required abstract input | Required output |
|---|---|---|
| Rules | Ordered typed conditions and operations | Matching rule and proposal |
| State machine | State, events, guards, transitions | Next state and proposed effects |
| Behavior tree | Node definitions, blackboard, tick input | Running, success, or failure; proposals |
| Utility | Candidates, normalized factors, scoring policy | Ranked candidates |
| GOAP | Finite symbolic state, actions, goal, cost | Plan, partial plan, or search disposition |
| HTN | Tasks, methods, guards, primitive actions | Task decomposition and plan |
| Adversarial search | Successor model, players, terminal and evaluation functions | Ranked moves and search statistics |
| Monte Carlo tree search | Successor and sampling model, selection policy | Candidate estimates and visit statistics |
| Constraints | Variables, finite domains, constraints | Assignment, infeasibility proof, or unknown |
| Optimization | Objective function, feasible domain, work bounds | Feasible solution and bound if available |

Probabilistic inference, learned policies, and external model-backed providers shall use the same provider contract. Their implementations may be separate packages. Define model artifact versions and deterministic capabilities for each package. An inference or learned-policy adapter shall return typed results, not arbitrary executable code.

### 16.1 Reference algorithm semantics

Rules shall use explicit evaluation order and match policy. State machines shall define transition priority and entry/exit effects. Behavior trees shall define sequence, selector, condition, action, and interruption behavior, including continuation state.

Utility evaluation shall expose normalization, weights, curves, tie-breaking, and hard eligibility. GOAP shall support nonnegative action costs and bounded search with an admissible heuristic when optimality is requested. HTN shall validate recursive methods and enforce a decomposition limit.

Adversarial search shall provide minimax and alpha-beta pruning for supported deterministic two-player zero-sum models. Other game classes shall use compatible algorithms. MCTS shall define selection, expansion, simulation, and backup policies. The model shall define chance and perspective semantics. Constraint and optimization modules shall distinguish a feasible result, proven infeasibility, proven optimum, and exhausted search without proof.

Every algorithm shall return a disposition that reflects the actual search result. Budget exhaustion shall not establish impossibility. Return a best-known result only when a valid candidate exists. Include the required model assumptions, search bounds, and relevant statistics.

## 17. Native integration interface

Provide a stable C ABI and a transport-neutral message protocol. The ABI is the convenience interface for native integration. Implementations that use only the message protocol shall not require the native library.

Use opaque handles and fixed-width integer status types. Use versioned structure sizes for callback tables. Use pointer-and-length views. A borrowed input view shall remain valid only for the duration of its call. Copy data that must survive the call. Allocate returned buffers through their documented owner and release them through that owner's release operation. Do not transfer language-specific objects, exceptions, or allocator ownership across the ABI.

```c
#ifndef DECISION_SDK_H
#define DECISION_SDK_H
#include <stdint.h>
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif

typedef struct dec_runtime dec_runtime;
typedef struct dec_provider dec_provider;
typedef struct dec_job dec_job;
typedef int32_t dec_status;
typedef struct { const uint8_t *data; size_t len; } dec_view;
typedef struct { uint8_t *data; size_t len; } dec_buffer;
typedef struct dec_writer dec_writer;

/* The SDK owns the writer. Valid only during the callback. */
dec_status dec_write(dec_writer *writer, dec_view message);

typedef struct {
    uint32_t abi_version;
    uint32_t struct_size;
    void *user_data;
    dec_status (*describe)(void *, dec_writer *);
    dec_status (*configure)(void *, dec_view);
    dec_status (*begin)(void *, dec_view, void **);
    dec_status (*advance)(void *, void *, dec_view, dec_writer *);
    dec_status (*receive)(void *, void *, dec_view);
    dec_status (*cancel)(void *, void *);
    dec_status (*checkpoint)(void *, dec_writer *);
    dec_status (*restore)(void *, dec_view);
    void (*release_job)(void *, void *);
    void (*release_provider)(void *);
} dec_provider_api_v1;

uint32_t dec_abi_version(void);
dec_status dec_create(dec_view config, dec_runtime **out);
dec_status dec_register_callbacks(dec_runtime *r,
    const dec_provider_api_v1 *api, dec_provider **out);
dec_status dec_register_endpoint(dec_runtime *r,
    dec_view descriptor, dec_provider **out);
dec_status dec_begin(dec_runtime *r, dec_provider *p,
    dec_view context, dec_job **out);
dec_status dec_advance(dec_runtime *r, dec_job *job, dec_view budget);
dec_status dec_receive(dec_runtime *r, dec_view message);
dec_status dec_poll(dec_runtime *r, dec_buffer *out);
dec_status dec_result(dec_runtime *r, dec_job *job, dec_buffer *out);
dec_status dec_cancel(dec_runtime *r, dec_job *job);
dec_status dec_checkpoint(dec_runtime *r, dec_buffer *out);
dec_status dec_restore(dec_runtime *r, dec_view checkpoint);
void dec_release_job(dec_runtime *r, dec_job *job);
void dec_destroy(dec_runtime *r);
void dec_buffer_free(dec_buffer buffer);
#ifdef __cplusplus
}
#endif
#endif
```

The SDK shall copy the callback table during registration. The host shall keep callback code and `user_data` valid until provider release. The provider shall release every private job handle exactly once through `release_job`. The runtime shall call `release_provider` after all jobs terminate or are safely discarded. On successful registration, the runtime acquires responsibility for these release calls. On failure, ownership remains with the caller. Optional callback fields shall be null only when the descriptor does not advertise the capability. All callback calls shall obey the declared threading policy.

The writer shall accept one or more schema-validated messages and copy their bytes before returning. The provider shall not retain the writer pointer. `advance` shall return without waiting for remote responses. A result buffer shall be initialized to null and zero length on error. `dec_result` shall return `PENDING` when no result is available. Define stable status codes including `OK`, `PENDING`, `EMPTY`, `INVALID_ARGUMENT`, `INVALID_STATE`, `UNSUPPORTED`, `STALE_CONTEXT`, `REVOKED_EPOCH`, `BUDGET_EXHAUSTED`, `BACKPRESSURE`, and `INTERNAL_ERROR`.

Serialize mutating calls per runtime instance by default. Prevent callbacks from reentering the same runtime unless the ABI explicitly permits the operation. Deliver world queries through the consumer's separate authorized context service or the message pump. Provide a query service adapter that does not require recursive entry into `dec_advance`.

### 17.1 Dynamic provider loading

Export a versioned registration entry point from each provider library. The entry point shall return its descriptor and callback table through an agreed ABI. Validate the ABI version and structure size before calling other functions. Resolve the library from an approved path. Do not load arbitrary paths declared in untrusted content. Drain jobs before unloading. Statically linked plugins shall register the same callback table directly.

### 17.2 Host bindings

Provide C, C++, Rust, and C# bindings. Provide reference integrations for Unity, Unreal, Godot, Bevy, and raylib. Keep all host types outside protocol and core libraries. A Unity or Unreal developer shall be able to register a game-native provider without compiling a separate plugin. A Bevy developer shall be able to call a Rust algorithm directly. A C application shall be able to register a plain callback table. Respect host thread restrictions for callbacks that read game-owned projections or require host APIs.

## 18. External decision service protocol

Use the same typed context and result schemas for external providers. A remote service may be implemented in any language and shall not require a native SDK binary. Support a local process transport and a reliable authenticated remote transport.

| Message | Direction | Function |
|---|---|---|
| `decision.describe` | Both | Negotiate schema and capabilities |
| `decision.configure` | Consumer to provider | Establish profile and limits |
| `decision.begin` | Consumer to provider | Create job with immutable context |
| `decision.advance` | Consumer to provider | Allocate work slice |
| `decision.query` | Provider to consumer | Request authorized context or model operation |
| `decision.query_result` | Consumer to provider | Return permitted result |
| `decision.result` | Provider to consumer | Return proposal, disposition, or progress |
| `decision.cancel` | Consumer to provider | Revoke job |
| `decision.status` | Both | Reconcile job and result state |
| `decision.outcome` | Consumer to provider | Report authorized committed outcome |
| `decision.checkpoint` | Both | Export or restore provider state |

Use the shared Integration SDK envelope when available. In a standalone deployment, use an equivalent envelope with protocol version, schema ID and version, session ID, sender, recipient, message ID, job ID, decision epoch, sequence, and payload. Define stable message correlation and canonical encoding. Authenticate the sender and validate its registered scope. A claimed subject ID shall not grant access.

Treat delivery as at-least-once. Use a stable job ID and context hash. Repeated begin messages with the same ID and hash shall identify the same job. Reject a conflicting hash. Deduplicate result IDs. A cancellation or expiration shall revoke acceptance of late proposals even when a remote worker continues computing. Reconcile after disconnect. A repeated outcome notification shall not apply an adaptation twice.

A remote provider shall not receive a direct live action-commit credential through the decision interface. Limit data disclosure to its required context. Support timeouts, message size limits, queue limits, heartbeat, reconnect, and explicit fallback. Separate transport failure from a valid no-decision result.

## 19. Determinism, persistence, and recovery

Classify each provider as deterministic, seeded deterministic, or externally nondeterministic. Record its implementation version, configuration, model version, content hash, context hash, and work allocation. Use stable iteration order and independent random streams. Derive streams from the instance seed, provider ID, subject ID, stage ID, and job sequence. Persist stream state or counters.

Deterministic simulation shall not select a result on the basis of worker completion order. At a decision barrier, collect results according to the declared scheduling policy. For a strict deterministic run, use a fixed logical work budget. For a recorded real-time run, record deadline dispositions and accepted results. A replay of an external nondeterministic provider shall consume its recorded responses. It shall not query the external provider again.

A checkpoint shall contain provider descriptors, job contexts or restorable references, job status, continuation state, consumed budgets, private random state, decision epochs, accepted result IDs, outstanding requests, outcome cursor, and profile versions. A provider that does not support continuation checkpointing shall declare a restart or drain policy. A restart shall preserve job identity or allocate a new job ID according to the reconciliation rule. Do not repeat an accepted effect when a job restarts.

At a save barrier, suspend new jobs, reconcile outstanding results, export provider state, and record the consumer frontier. Publish a manifest only after all required checkpoint components are durable. On restore, validate versions and hashes, restore the consumer and providers, reconcile pending jobs, then resume scheduling. Do not dispatch proposals during restore.

A provider shall support explicit state migration or rejection of incompatible checkpoints. Do not interpret old private state with a new algorithm version without a registered migration. Do not require two different providers to share private-state formats. Export portable semantic state separately from private state.

## 20. Provisional state and integrated decision phases

Support two decision collection profiles.

| Profile | Context | Acceptance boundary |
|---|---|---|
| Committed frontier | Last committed state and permitted observations | Next permitted logical boundary |
| Same-tick collection | Immutable phase view before intent resolution | Current tick commit |

In the same-tick profile, evaluate each selected provider against the same phase view. A provider may create provisional continuation, memory, goal, and plan changes. It shall not expose those changes as committed provider state before the enclosing tick commits.

Use a decision transaction identifier. The provider shall support `prepare`, `commit`, and `abort` semantics or an adapter that evaluates an isolated copy and commits it at the barrier. The coordinator shall persist the transaction decision before notifying remote participants. Commit and abort shall be idempotent. If the world tick fails, discard provisional results and state. Do not consume committed random-stream counters for an aborted decision.

An external provider that cannot support provisional state shall operate as a stateless provider in the same-tick profile or use the committed-frontier profile. A remote response that misses the barrier shall receive a declared deadline disposition. Do not insert it into an already committed tick. Define whether it may be revalidated for a future boundary.

## 21. A-Life integration

Extend A-Life's planner contract in Section 10.2 with the typed stage and result contracts in this specification. Retain the existing GOAP implementation as the reference planning provider. Retain the A-Life intent envelope, action execution, reservations, and outcome processing as the execution authority path.

| A-Life service | Decision SDK integration |
|---|---|
| Perception and beliefs | Authorized context and optional inference provider |
| Motivation model | Motivation stage |
| Goal evaluator | Goal selection stage |
| Action registry | Candidate and action schemas |
| Planner | Planning stage |
| Scheduler | Job triggers, budgets, deadlines |
| Execution coordinator | Validate and convert selected action proposals to intents |
| Fidelity manager | Select decision profile and transfer provider state |
| Persistence | Save provider version, continuation, and result ledger |

Extend the A-Life provider registration mechanism with decision capability descriptors. Route decision jobs and results through `al_poll` and `al_receive` for message-based integrations. Provide an optional in-process adapter that maps the same messages to registered callbacks. Do not require a game developer to implement a remote service to supply custom game-native AI.

During initialization, resolve each agent archetype to a decision profile. An explicit per-agent or per-group override may replace the archetype profile. Reject conflicting decision scopes. On a fidelity transition, preserve identity, beliefs, goals, and active commitments. Transfer or restart only the decision state specified by the profile. Do not duplicate execution leases.

When a decision result becomes an A-Life intent, assign a stable intent ID and idempotency key. Preserve the source job, result, and provider references for causal inspection. Do not treat provider scores as authoritative action outcomes.

## 22. PWSE integration

Expose the Decision Provider SDK as an optional implementation of PWSE's autonomous decision-module interface. It shall not replace the world resolver or authoritative rules.

For PWSE's phase 6, construct observer-scoped views from the phase snapshot. Collect autonomous intents using the same phase view. Assign deterministic intent IDs. Submit the intent set to the configured PWSE sorting and resolution procedure. Recheck preconditions against authoritative state at resolution. Preserve PWSE's phase order and causal history.

Support a game-native PWSE decision module without A-Life. Support an external controller for selected PWSE entities. If A-Life owns decision authority for an entity and scope, disable PWSE's competing default decision module for that scope. Permit different decision providers for other entities.

A generic allocation or constraint solver may support PWSE's internal rules. Such a solver shall return a proposed assignment to the rule module. The rule module shall validate and commit the result through PWSE's normal command path. A solver shall not become a second resource authority.

## 23. CNG integration

Expose optional decision providers for candidate ranking, narrative selection, role assignment, constraint solving, and permitted intervention planning. CNG shall retain eligibility, control policy, lifecycle, obligation, and occurrence semantics.

Construct a context from CNG's authorized narrative projection and eligible candidates. Apply CNG hard constraints before selection and revalidate the selected result. A provider shall not create a new eligible candidate, change a binding, or resolve an obligation except through the configured CNG procedure. Preserve the distinction between an agent's accessible beliefs and CNG's authorized narrative information. Do not route narrative-only information to an agent decision provider.

A CNG selection provider may use generic utility, constraint, or optimization algorithms directly. CNG shall not link to A-Life for algorithm access. A narrative intervention provider shall produce a typed CNG request proposal. CNG and the appropriate world authority shall validate the request under the graph's control policy.

## 24. Game-native implementation procedure

A developer can integrate the contract without the optional decision runtime.

1. Define the game's decision subject and authorized context schema.
2. Define the candidate operations and result schema.
3. Implement a native decision function in the game.
4. Pass an immutable context to the function at each configured boundary.
5. Validate the returned proposal against authority, time, and action rules.
6. Execute through the existing game action path.
7. Deliver the committed outcome to the decision function or its state owner.
8. Record context and result IDs when replay is required.

The following pseudocode defines a direct integration:

```text
context = game.make_decision_context(unit_id)
proposal = game.choose_action(context, work_limit)
if game.accepts_decision(proposal, context):
    receipt = game.submit_action(proposal.action)
    game.report_outcome(proposal.id, receipt)
```

To replace the native function with a plugin, register the plugin against the same context and result schemas. To replace it with an external service, serialize the same authorized context and await its result through the host's nonblocking scheduler. Retain the action path in both cases. A change in provider shall not require new gameplay action definitions.

## 25. Configuration, authoring, and diagnostics

Store decision profiles as versioned content. Include provider identifiers, stages, schemas, dependencies, triggers, intervals, budgets, model capabilities, authority scopes, arbitration, interruption, fallback, and migration policy. Validate profile dependencies and required capabilities before publication. Pin a content hash for each active profile.

Expose a profile authoring API that supports creation, validation, semantic diff, and dependency inspection. Keep visual layout separate from semantic content. A graphical Decision Studio may consume the same API without becoming a runtime dependency. Provide a CLI for validation, isolated evaluation, replay, and benchmarking.

Record structured decision traces with context hash, provider version, stage, subject, selected and rejected result IDs, dependency references, reason codes, score terms, work use, and terminal disposition. Distinguish provider-reported explanations from independently validated facts. Record missing or truncated trace data. Do not fabricate explanations for opaque providers.

An inspector shall show pending jobs, active profiles, selected providers, authority scopes, current commitments, search statistics, budget exhaustion, fallback use, and result validation failures. Expose privileged diagnostic information only to authorized users. The inspector shall not advance time or consume provider random values.

## 26. Security and failure handling

| Condition | Required response |
|---|---|
| Unsupported capability | Reject profile activation or select declared fallback |
| Expired context | Cancel job or create a fresh context |
| Revoked decision epoch | Reject result |
| Invalid result schema | Reject result and record diagnostic |
| Duplicate result | Return prior acceptance disposition; do not dispatch twice |
| Provider timeout | Revoke or reconcile job according to deadline policy |
| Search limit | Return bounded disposition and valid partial result if available |
| Provider crash | Suspend affected jobs; restore or select declared fallback |
| Forbidden query | Reject request; record scope violation |
| Queue overflow | Apply backpressure; retain required outcome records |
| Model branch failure | Release affected branch; preserve live state |

Treat a native plugin as code executing with the process privileges. Load only approved native libraries. Use process isolation or a sandbox for untrusted code. Restrict file access, network access, memory, CPU, and context queries according to the trust profile. Do not pass raw authority credentials to an advisory provider.

Validate every provider output even when the provider runs inside the game. A model-generated string shall not execute as code. Use registered typed action and parameter schemas. Apply authorization checks at the consumer and at the authoritative mutation boundary.

## 27. Performance requirements

Keep the scheduling, provider registration, and message interfaces separate from algorithm implementations. Support bulk decision contexts for independent subjects and shared immutable data views. Avoid serializing a complete world for each local decision. Use a local typed view or model handle where permitted.

Permit parallel evaluation when providers declare thread safety and their contexts are immutable. Merge results in deterministic order. Do not permit parallel workers to mutate shared provider state without a declared synchronization contract. Measure serialization, query, planning, scheduling, and arbitration costs separately.

Benchmark 100, 1000, and 10000 independent lightweight subjects. Benchmark one deep adversarial search job and a mixed workload with remote latency. Record hardware, provider versions, limits, work units, memory, logical throughput, deadline misses, and result quality. Select production budgets from measured requirements. Do not mandate a fixed decision frequency for all games.

## 28. Reference applications

### 28.1 Top-down shooter

Use game-native code for immediate movement and reactions. Register a utility provider for goal selection and a GOAP provider for persistent activities. Replace the GOAP provider with an external service for one group. Preserve the same action definitions. Transfer an agent to a lower-fidelity profile and verify that its commitments remain valid.

### 28.2 RTS

Use a hierarchical provider for faction objectives, a constraint solver for task assignments, and game-native formation controllers. Transfer a formation between human control and autonomous control. Use the same observer-scoped context rules for human and automated controllers. Verify that overlapping authority is rejected.

### 28.3 Abstract card game

Use a game-specific compact state model with ordered and concealed collections. Register a heuristic provider and an adversarial or sampling-based provider. Sample possible hidden states from permitted observations. Verify that hypothetical branches do not mutate the match or advance its random stream. Replace the opponent with a separately implemented external decider without changing the match rules.

### 28.4 CNG standalone

Use a variable-based world provider and CNG graph. Register a custom role-assignment provider and a utility-based selection provider without A-Life or PWSE. Verify that the providers cannot bypass CNG eligibility or obligation rules.

### 28.5 Direct algorithm use

Call the constraint or search library from a game-native application without loading the decision runtime or any simulation engine. Verify identical algorithm results for equivalent input supplied through the provider adapter.

## 29. Verification requirements

| ID | Test | Acceptance condition |
|---|---|---|
| D-01 | Standalone protocol | A host and provider exchange valid decisions without linking any simulation engine |
| D-02 | Game-native implementation | Host callbacks produce valid proposals through the common contract |
| D-03 | Direct algorithm | Generic algorithm executes without the decision runtime |
| D-04 | Native plugin | Dynamically loaded provider uses the same context and result schemas as game-native code |
| D-05 | External provider | A separately implemented process supplies decisions without a native SDK dependency |
| D-06 | Mixed profile | Native callbacks, library providers, and remote providers operate in one profile |
| D-07 | Capability negotiation | Missing required capability prevents activation |
| D-08 | Authority | Overlapping decision scopes are rejected |
| D-09 | Proposal isolation | A provider result cannot mutate world state directly |
| D-10 | Information scope | Hidden facts do not reach unauthorized providers or model roots |
| D-11 | Context stability | Resumable queries use the original permitted frontier |
| D-12 | Typed results | Invalid action parameters and incompatible result types are rejected |
| D-13 | Work limits | Search stops within its declared hard work bound |
| D-14 | Resumable execution | Sliced search produces equivalent result to unsliced search with the same total work |
| D-15 | Cancellation | A late result from a cancelled job cannot dispatch an action |
| D-16 | Provider transfer | Human-to-AI and AI-to-AI transfer preserves identity and permitted commitments |
| D-17 | Fencing | Result from an old decision epoch is rejected |
| D-18 | Arbitration | Hard constraints and incompatible claims cannot be bypassed by scoring |
| D-19 | Interruption | Incompatible operation waits for required cancellation or safe point |
| D-20 | Hypothetical isolation | Branch operations leave parent and live state unchanged |
| D-21 | Random isolation | Hypothetical sampling does not advance live random streams |
| D-22 | Search correctness | Finite reference domains produce verified legal solutions or accurate dispositions |
| D-23 | Partial search | Exhaustion does not report infeasibility without proof |
| D-24 | Duplicate delivery | Repeated remote results cannot dispatch duplicate intents |
| D-25 | Replay | Recorded nondeterministic provider results reproduce the accepted decision trace |
| D-26 | Persistence | Restore retains required jobs, budgets, provider state, and outcome cursors |
| D-27 | Same-tick commit | Successful phase commits provisional decision state exactly once |
| D-28 | Same-tick abort | Failed phase discards provisional decision state and random changes |
| D-29 | A-Life | Custom provider replaces reference planner without changing execution contract |
| D-30 | PWSE | Decision module uses observer-scoped phase snapshot and normal intent resolver |
| D-31 | CNG | Custom selection provider cannot bypass eligibility or hard constraints |
| D-32 | ABI | C, C++, C#, and Rust clients respect handle and buffer ownership |
| D-33 | Failure isolation | One failed provider does not stop unrelated decision scopes |
| D-34 | Debug isolation | Inspection does not mutate provider or world state |
| D-35 | Profile validation | Incompatible stage schemas and unbounded cycles are rejected |

Add unit tests for lifecycle transitions and schema validation. Add property tests for deterministic ordering, budget accounting, result deduplication, branch isolation, and authority transfer. Add transport fault tests for delayed, repeated, conflicting, and missing messages. Test native ABI fixtures with sanitizers where supported. Test each reference algorithm against a small domain with verified results.

## 30. Implementation sequence

### Phase 1 — Contract and direct use

Implement protocol schemas, typed context and result definitions, capability negotiation, fixtures, and profile validation. Implement a game-native direct-call example without a runtime. Implement rules and utility libraries with direct APIs.

### Phase 2 — Native providers and scheduling

Implement callback registration, plugin loading, job handles, budgets, lifecycle, cancellation, and arbitration. Implement state machine, behavior tree, GOAP, and HTN modules. Integrate the A-Life reference planner through an adapter.

### Phase 3 — External providers

Implement nonblocking message routing, external endpoints, authentication, idempotency, status reconciliation, and explicit fallback. Publish a reference external provider in a language that does not link the native SDK.

### Phase 4 — Hypothetical models and specialized algorithms

Implement model capability negotiation, branch isolation, adversarial search, MCTS, constraint solving, and optimization. Implement the abstract card-game reference model. Add hidden-information conformance tests.

### Phase 5 — Engine integration and persistence

Implement PWSE and CNG adapters. Implement same-tick provisional state, coordinated checkpoints, deterministic replay, and provider authority transfer. Complete the mixed-provider reference applications.

### Phase 6 — Tools and optimization

Implement inspection, CLI, profile authoring API, benchmark harness, and regression fixtures. Profile direct calls, in-process callbacks, native plugins, and remote providers. Optimize measured bottlenecks. Publish supported platform builds and binding packages.

## 31. Definition of completion

All mandatory acceptance tests shall pass. Publish versioned schemas, native headers, reference bindings, independent algorithm packages, provider examples, model interface documentation, and conformance fixtures.

Demonstrate the same consumer and action contracts with game-native decision code, a separately compiled provider, and an external decider. Demonstrate mixed providers in one profile and direct use without the optional decision runtime. Demonstrate standalone use without PWSE, A-Life, and CNG, and integration with each engine independently.

A developer shall be able to implement, replace, or compose decision algorithms without rebuilding the consuming engine or changing its authoritative action rules.
