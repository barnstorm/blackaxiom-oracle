# `oracle:goap_planning_context@1`: the GOAP planning context

The context schema `GoapProvider` declares (`ProviderDescriptor::context_schemas`). It says what a host puts in a
planning job's `DecisionContext` (spec 9) for ORACLE's reference GOAP planner, and how time and resource constraints
enter it (BA-CAR-001 OR-03, the correction: "Define how time and resource constraints enter the decision context").
Nothing here is a new mechanism: time and resources are facts of the job's state, read by the planner's typed
conditions and changed by its arithmetic effects (`oracle::algorithms`: `Condition`, `Effect`).

## The keys a host fills

| Key | Holds |
|---|---|
| `stage` | `planning` |
| `logical_tick` | The tick the decision is taken at (spec 5: signed 64-bit logical ticks) |
| `budget.node_expansion` | The job's total work budget: a hard limit (spec 12); each `decision.advance` slice spends within what is left |
| `payload.initial` | The state the plan starts from: a map of fact name to value. Every fact a plan compares or adds to must be here, or be added to only by an effect with a declared `default`: an unknown is never read as zero |
| `payload.goal` | What the plan must reach: a list of conditions, or a map of fact to value (each an exact equality) |
| `payload.actions` | Optional: actions as data, beside the ones the provider was configured with; an id may not repeat |

A condition is `{fact, value}` (exact equality), `{fact, at_least}`, `{fact, at_most}` or `{left, op, right}` (`op` one
of `less`, `less_or_equal`, `greater`, `greater_or_equal`, `equal`, `not_equal`). An effect is `{fact, set}` or
`{fact, add, min?, max?, default?}`. An action is `{id, cost, preconditions, effects, requires_present?}`.

## Time

- The clock is a fact, `clock`, that the host sets in `payload.initial` to the context's `logical_tick`.
- An alternative's duration is an effect `{fact: "clock", add: <ticks>}`.
- A deadline is a goal condition `{fact: "clock", at_most: <tick>}`: an alternative that ends after it does not reach
  the goal, so a cheaper one that misses it is not chosen (OR-03.T1).
- An earliest start is a precondition `{fact: "clock", at_least: <tick>}`; a wait is an action that only adds to `clock`.

## Resources

- A resource is a fact holding the amount available, set by the host in `payload.initial` (for example `coin`).
- Spending it is an effect `{fact: "coin", add: -<amount>, min: 0}`: an Add that would take it below its minimum is
  refused, so the action is not applicable where the amount is not available. A precondition `{fact: "coin",
  at_least: <amount>}` says the same thing explicitly and may be added.
- A budget shared by several actions is one fact they all spend from; a capacity is an effect's `max` (an Add above it
  is held at it).
- Gaining a resource that may be unknown at the start needs a `default` on its Add, or its value in `payload.initial`.

## What comes back

`plan_proposal` (`steps`, `cost`) with reason `PLAN_FOUND`; `no_decision` with reason `PROVEN_INFEASIBLE` when no plan
meets the goal (no alternative is feasible); `wait` with status `partial` while a search is sliced; status
`budget_exhausted` with reason `BUDGET_EXHAUSTED_NO_PROOF` when the job's budget ran out first (OR-03.T3). Through the
NEXUS contract the receipt reads `completed`, `running`, or `failed` with `WORK_LIMIT_REACHED` (README, "Through the
NEXUS contract").

## Example

Three ways to deliver from tick 100 by tick 105 with 5 coin: by cart (cost 1, 10 ticks), by courier (cost 4, 3 ticks,
2 coin) and by express (cost 9, 1 tick, 2 coin). The plan is `by_courier` at cost 4: the cart is cheaper and misses
the deadline. Without the deadline it is `by_cart`; with 1 coin nothing is feasible (`PROVEN_INFEASIBLE`).
`tests/or03_runtime.rs` runs this example as written (`the_published_planning_context_example_plans_as_documented`),
and the same fixture through `submit` (`a_low_cost_alternative_that_misses_the_deadline_is_rejected_and_a_feasible_one_is_selected`,
`typed_actions_given_as_data_in_the_context_plan_as_the_configured_ones_do`).

```json
{
  "job_id": "job:deliver",
  "subject_id": "agent:1",
  "stage": "planning",
  "decision_epoch": 1,
  "logical_tick": 100,
  "budget": {"node_expansion": 100},
  "payload": {
    "initial": {"delivered": false, "clock": 100, "coin": 5},
    "goal": [{"fact": "delivered", "value": true}, {"fact": "clock", "at_most": 105}],
    "actions": [
      {"id": "by_cart", "cost": 1,
       "preconditions": [{"fact": "delivered", "value": false}],
       "effects": [{"fact": "delivered", "set": true}, {"fact": "clock", "add": 10}]},
      {"id": "by_courier", "cost": 4,
       "preconditions": [{"fact": "delivered", "value": false}],
       "effects": [{"fact": "delivered", "set": true}, {"fact": "clock", "add": 3}, {"fact": "coin", "add": -2, "min": 0}]},
      {"id": "by_express", "cost": 9,
       "preconditions": [{"fact": "delivered", "value": false}],
       "effects": [{"fact": "delivered", "set": true}, {"fact": "clock", "add": 1}, {"fact": "coin", "add": -2, "min": 0}]}
    ]
  }
}
```
