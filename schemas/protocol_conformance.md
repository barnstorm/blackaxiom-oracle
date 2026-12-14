# ORACLE Protocol & NEXUS Provider Conformance Matrix

This document reconciles every ORACLE §18 external-service message, every ORACLE runtime contract operation, every
ORACLE §10 `JobStatus` value, and canonical/compatibility envelope routing against `nexus::Provider`,
`nexus::contract::Checkpoint`, `nexus::Envelope`, and the native C ABI (`include/decision_sdk.h`).

Pinned by `tests/protocol_conformance.rs :: or_r02_t1_conformance_matrix_matches_every_message_status_and_unsupported_refusal`.

---

## 1. Envelope ownership, versioning, and legacy migration (ORACLE §18, NEXUS §5, AGENTS Rule 2)

ORACLE uses **one shared message envelope**: `nexus::Envelope` (no alternate `DecisionMessage` struct exists).

| Aspect | Canonical rule | Refusal / compatibility behavior |
|---|---|---|
| Wire envelope | `nexus::Envelope` with `protocol = {major: 1, minor: 0}` | Incompatible major or minor fails `ErrorCode::IncompatibleVersion` (`DEC_UNSUPPORTED` in C ABI) |
| Schema identifier | `schema.id = "oracle:<message>"` (e.g. `"oracle:decision.begin"`, `"oracle:decision.result"`), `schema.version = 1` (`PROTOCOL_SCHEMA_VERSION`) | Foreign namespace fails `Unsupported`; schema version != 1 fails `IncompatibleVersion`; malformed schema fails `InvalidSchema` |
| Routing & tracing | Non-empty `message_id`, `session_id`, `source`, `destination`, `correlation_id`; optional `causation_refs` list; `logical_tick` | Empty routing/correlation fields fail `InvalidSchema`; `ExternalEndpointProvider` authenticates `env.source == desc.id` (`NotAuthorised` on mismatch) |
| Legacy v0 JSON migration | `oracle::protocol::decode_decision_envelope` explicitly migrates pre-canonical legacy v0 JSON (`{"type": "decision.*", "message_id", "session_id", "sender", "recipient", "job_id"?, "decision_epoch", "sequence", "payload"}` with no `protocol`/`schema`/`version`) into a canonical `nexus::Envelope` | Legacy JSON carrying an unknown `"version"` field fails `IncompatibleVersion`; malformed fields fail `InvalidSchema` |
| `nexus::Intent::schema_version` | `DecisionRuntime::submit` requires `intent.schema_version == 1` (`PROTOCOL_SCHEMA_VERSION`) | Any other `schema_version` returns `Status::Rejected` with `ErrorCode::IncompatibleVersion` and mutates nothing |
| Checkpoint versioning | `DecisionRuntime::export_checkpoint` writes `CHECKPOINT_VERSION = 3` (`{body, checksum}`); explicit migration supports versions `1` and `2` | Version `< 1` or `> 3` fails `IncompatibleVersion`; tampered body/checksum fails `InvalidSchema`; restore is atomic/all-or-nothing |

---

## 2. ORACLE §18 message-to-operation matrix (all 11 messages)

| §18 Message | Direction | Public NEXUS contract route | Canonical `nexus::Envelope` (`schema.id`) & C ABI route | Receipt / response `details.oracle` & `ErrorCode`s | Disposition |
|---|---|---|---|---|---|
| `decision.describe` | Both | `Provider::describe()` (populates `ServiceDescriptor::schemas`), `Provider::query_at({"kind":"describe", "provider_id"?})`, and `Provider::submit("decision.describe")` | `oracle:decision.describe` (`dec_provider_api_v1.describe` callback) | `details.oracle.providers` (list of `ProviderDescriptor` + `lifecycle`); `UnknownReference`, `InvalidSchema` | **SUPPORTED** |
| `decision.configure` | Consumer -> Provider | `Provider::submit("decision.configure")` (`{provider_id, config}`) | `oracle:decision.configure` via `dec_receive` (`dec_provider_api_v1.configure` callback) | `details.oracle.{provider_id, configured, lifecycle}`; `UnknownReference`, `InvalidSchema`, `InvalidTransition` (mid-tx or active job), `ProviderUnavailable` | **SUPPORTED** |
| `decision.begin` | Consumer -> Provider | `Provider::submit("decision.begin")` (`{provider_id, context, triggers?, priority?, due_tick?}`) | `oracle:decision.begin` emitted on `ExternalEndpointProvider::poll_outbox` / `dec_poll`; `dec_begin` | `Status::Accepted`, `external_task_id = job_id`; `InvalidSchema`, `UnknownReference`, `NotAuthorised`, `StaleCursor` (`STALE_CONTEXT`), `DuplicateConflict`, `RevisionConflict`, `IncompatibleVersion` | **SUPPORTED** |
| `decision.advance` | Consumer -> Provider | `Provider::submit("decision.advance")` (`{job_id, budget}` or `{tick, max_jobs?, budget}`) | `dec_advance` | `Status::Completed`, `details.oracle.results`, `event_refs`; `InvalidSchema`, `UnknownReference`, `NotAuthorised`, `StaleCursor`, `InvalidTransition`, `WorkLimitReached` | **SUPPORTED** |
| `decision.query` | Provider -> Consumer | Not advertised; `Provider::submit("decision.query")` and `Provider::query_at({"kind":"query"})` refuse `ErrorCode::Unsupported` | `oracle:decision.query` refused `DEC_UNSUPPORTED` in `dec_receive` | `ErrorCode::Unsupported` (`ProviderModel::from_permitted` queries `&dyn nexus::Provider` directly) | **UNSUPPORTED** (deferred / `OWNER OR-R02`) |
| `decision.query_result` | Consumer -> Provider | Not advertised; `Provider::submit("decision.query_result")` refuses `ErrorCode::Unsupported` | `oracle:decision.query_result` refused `DEC_UNSUPPORTED` in `dec_receive` | `ErrorCode::Unsupported` | **UNSUPPORTED** (deferred / `OWNER OR-R02`) |
| `decision.result` | Provider -> Consumer | `Provider::submit("decision.result")` (`{result}` or `DecisionResult` map) | `oracle:decision.result` via `ExternalEndpointProvider::deliver_envelope` and `dec_receive`; `dec_result` reads result | `Status::Completed`, `details.oracle.{accepted, job_id, result_id, job_status}`, `event_refs`; `UnknownReference`, `InvalidTransition` (cancelled), `NotAuthorised` (epoch/lease), `DuplicateConflict` (conflicting payload), `WorkLimitReached` | **SUPPORTED** |
| `decision.cancel` | Consumer -> Provider | **Mapped to `nexus::Provider::cancel(operation_id, reason)`** (`submit("decision.cancel")` refused `Unsupported` directing to `Provider::cancel`) | `oracle:decision.cancel` emitted on `ExternalEndpointProvider::poll_outbox` / `dec_poll`; `dec_cancel` | `Status::Cancelled`, `details.oracle.{job_status, reason_code, work_used, outcome_confirmed}`; `WITHDRAW_REASON` forgets operation (`status` -> `UnknownReference`); `UnknownReference`, `InvalidTransition` (already terminal) | **SUPPORTED** (via `Provider::cancel`) |
| `decision.status` | Both | **Mapped to `nexus::Provider::status(operation_id)`** and `Provider::query_at({"kind":"jobs"})` (`submit("decision.status")` refused `Unsupported` directing to `Provider::status`) | `dec_result` (`DEC_OK` / `DEC_PENDING`) | `details.oracle.{job_status, result_id?, result_kind?, reason_code?, work_used, outcome_confirmed}`; `UnknownReference` | **SUPPORTED** (via `Provider::status`) |
| `decision.outcome` | Consumer -> Provider | `Provider::submit("decision.outcome")` (`{provider_id, outcome_id, job_id?, subject_id?, outcome}`) | `oracle:decision.outcome` via `dec_receive` | `Status::Completed`, `details.oracle.applied` (`false` on identical duplicate); `DuplicateConflict` on conflicting payload for same `outcome_id`, `UnknownReference`, `InvalidSchema` | **SUPPORTED** |
| `decision.checkpoint` | Both | **Mapped to `nexus::contract::Checkpoint::{export_checkpoint, restore_checkpoint, state_hash}`** (`submit("decision.checkpoint")` refused `Unsupported` directing to `Checkpoint`) | `dec_checkpoint` / `dec_restore` (`dec_provider_api_v1.{checkpoint, restore}` callbacks) | Version 3 `{body, checksum}`, explicit v1/v2 migration; `InvalidSchema` (tamper/malformed), `IncompatibleVersion` | **SUPPORTED** (via `Checkpoint`) |

---

## 3. ORACLE runtime contract operations (public `nexus::Provider::submit` routes)

Every supported runtime operation specified outside §18's 11 core messages has one canonical name in
`oracle::protocol::messages` (Rule 2) so no supported spec-public operation requires an engine-private Rust shortcut:

| Operation (`action_type`) | Spec section | Parameters | Response (`details.oracle`) & `ErrorCode`s |
|---|---|---|---|
| `decision.event` | ORACLE §11.2 (`OR-R02.T3`) | `{event_type, tick?, subject_id?, scope?, event_id?, payload?}` (also accepted via C ABI `dec_receive` as `oracle:decision.event`) | `details.oracle.{triggered_jobs, reevaluation_jobs, skipped_revoked}`; wakes queued matching jobs and queues reevaluation for the scope's current active lease holder at its current epoch (skips & journals `REVOKED_EPOCH` when revoked); `InvalidSchema`, `NotAuthorised` |
| `decision.lease` | ORACLE §6.2 (`OR-R02.T5`) | `{op: "grant" \| "transfer" \| "revoke", subject_id, scope, provider_id?}` | `details.oracle.lease`; validates optional `intent.execution_epoch`; `UnknownReference`, `DuplicateConflict`, `NotAuthorised`, `InvalidSchema` |
| `decision.frontier` | ORACLE §9 (`OR-R02.T5`) | `{scope, revision, tick?}` (note: `sync_frontier` is a Rust helper over `Provider::get_frontier` + `decision.frontier`) | `details.oracle.{scope, revision}`; `InvalidSchema`, `PreconditionFailed` (past tick) |
| `decision.transaction` | ORACLE §20 (`OR-R02.T5`) | `{phase: "prepare" \| "commit" \| "abort", tx_id}` | `details.oracle.{tx_id, phase}`; `InvalidSchema`, `InvalidTransition` |

---

## 4. ORACLE §10 `JobStatus` mapping (all 10 status values)

| ORACLE §10 `JobStatus` | Terminal | `nexus::Status` (`Provider::status`) | `Receipt::code` | Decision journal `event_type` (`read_events`) | `details.oracle` guarantees |
|---|---|---|---|---|---|
| `queued` | No | `Status::Queued` | `None` | `decision.queued` | `job_status: "queued"`, `work_used: {}`, `outcome_confirmed: false` |
| `running` | No | `Status::Running` | `None` | `decision.running` | `job_status: "running"`, `work_used`, `outcome_confirmed` |
| `waiting_input` | No | `Status::Running` | `None` | `decision.waiting_input` | `job_status: "waiting_input"`, `reason_code: "AWAITING_EXTERNAL"`, `work_used`, `outcome_confirmed` |
| `completed` | Yes | `Status::Completed` | `None` | `decision.completed` | `job_status: "completed"`, `result_id`, `result_kind`, `reason_code`, `work_used`, `outcome_confirmed` |
| `partial` | No | `Status::Running` | `None` | `decision.partial` | `job_status: "partial"`, `result_id`, `result_kind`, `reason_code` (e.g. `"SLICE_COMPLETE"`), `work_used`, `outcome_confirmed` |
| `budget_exhausted` | Yes | `Status::Failed` | `Some(WorkLimitReached)` | `decision.budget_exhausted` | `job_status: "budget_exhausted"`, `reason_code` (`"BUDGET_EXHAUSTED_NO_PROOF"` or `"WORK_LIMIT_EXCEEDED"`), `work_used`, `outcome_confirmed` |
| `cancelled` | Yes | `Status::Cancelled` | `None` | `decision.cancelled` | `job_status: "cancelled"`, `reason_code` (cancellation reason, e.g. `"REVOKED_EPOCH"`, `"STALE_CONTEXT"`, caller reason; never stale partial reason), `work_used` (cumulative work before cancel), `outcome_confirmed` |
| `expired` | Yes | `Status::Expired` | `None` | `decision.expired` | `job_status: "expired"`, `reason_code: "DEADLINE_EXPIRED"`, `work_used`, `outcome_confirmed` |
| `failed` | Yes | `Status::Failed` | `Some(<job.failure \| Internal>)` | `decision.failed` | `job_status: "failed"`, `reason_code` (e.g. `"INTERNAL"`), `work_used` (cumulative work before failure), `outcome_confirmed` |
| `unsupported` | Yes | `Status::Failed` | `Some(Unsupported)` | `decision.unsupported` | `job_status: "unsupported"`, `reason_code`, `work_used`, `outcome_confirmed` |

---

## 5. Observer scoping (`query_at`, `read_events`) and withdrawal (`WITHDRAW_REASON`)

- **`query_at` (`state.query`)**:
  - `null`, `{}`, `{"kind":"summary"}`, `{"kind":"runtime"}`, `{"kind":"frontiers"}`: privileged inspection only (`observer.unrestricted || observer.may_read("inspection")`); restricted observers receive `ErrorCode::NotAuthorised`.
  - `{"kind":"describe", "provider_id"?}`: registered `ProviderDescriptor`s (`lifecycle` included only for privileged observers); unknown `provider_id` -> `UnknownReference`.
  - `{"kind":"jobs", "subject_id"?, "job_id"?}` and `{"kind":"leases", "subject_id"?}`: filtered strictly by observer visibility (`observer_scope` / `subject_id`); explicitly naming an unauthorized `subject_id` returns `NotAuthorised`.
  - `{"kind":"query"}`: refused `ErrorCode::Unsupported`.
  - Malformed queries or unknown `kind`: refused `ErrorCode::InvalidSchema`. Stale frontier: refused `ErrorCode::StaleCursor`.
- **`read_events` (`history.read`, scope `decision`)**:
  - Unknown scope -> `UnknownReference`; `after > head` or `through > head` -> `StaleCursor`.
  - Events carry real logical `tick`, `work_used`, `correlation_id`, `cause_event_ids`, and visibility derived from `observer_scope` (`"public"`, `"witnessed"` with `witnesses: [subject_id]`, or custom policy string), filtered exclusively through `nexus::provider::event_readable`. `next_cursor` advances past invisible events.
- **Withdrawal (`nexus::contract::WITHDRAW_REASON`)**:
  - Cancelling a non-terminal operation with `WITHDRAW_REASON` removes the job from `jobs`/`queue`, cancels it on the provider if started, and removes the receipt from `nexus_receipts` so `status(op)` returns `UnknownReference` and resubmitting `op` starts fresh.
  - Cancelling an already-terminal operation (with any reason, including `WITHDRAW_REASON`) fails `ErrorCode::InvalidTransition` without modifying the terminal receipt.
