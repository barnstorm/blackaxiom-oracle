//! Hypothetical model constructed from permitted facts through the NEXUS provider contract
//! (OR-04.T1..T3; ORACLE 15, 15.1).

mod common;

use common::{fact, MockWorld};
use nexus::{ErrorCode, Observer, Provider, Value};
use oracle::algorithms::mcts_search;
use oracle::model::{Assumptions, FactChange, HypotheticalModel, ProviderAction, ProviderModel};

fn sample_world() -> MockWorld {
    MockWorld::new(
        "r1",
        10,
        vec![
            fact("market", "grain", 5, "public", 10),
            fact("agent.1", "coin", 12, "public", 10),
            // Restricted fact: only readable by an observer holding "secret:vault".
            fact("vault", "gold", 999, "secret:vault", 10),
        ],
    )
}

#[test]
fn a_sequence_of_hypothetical_actions_changes_only_the_model() {
    let world = sample_world();
    let observer = Observer::scoped("agent.1", &["public"]);
    let frontier = world.get_frontier("world").unwrap();

    let buy_grain = ProviderAction {
        id: "buy_grain".into(),
        subject: "market".into(),
        predicate: "grain".into(),
        change: FactChange::Add { delta: 3, min: Some(0), max: Some(20) },
    };
    let spend_coin = ProviderAction {
        id: "spend_coin".into(),
        subject: "agent.1".into(),
        predicate: "coin".into(),
        change: FactChange::Add { delta: -4, min: Some(0), max: None },
    };
    let invalid_overdraft = ProviderAction {
        id: "overdraft".into(),
        subject: "agent.1".into(),
        predicate: "coin".into(),
        change: FactChange::Add { delta: -100, min: Some(0), max: None },
    };

    let assumptions = Assumptions::new(42)
        .with_version("1.2.0")
        .with_action(buy_grain.clone())
        .with_action(spend_coin.clone())
        .with_objective("market", "grain")
        .with_max_steps(2);

    let mut root = ProviderModel::from_permitted(&world, &observer, &frontier, &assumptions).unwrap();
    assert_eq!(root.describe_model().version, "1.2.0");
    assert_eq!(root.source_frontier(), &frontier);

    let root_hash_before = root.hash();
    let mut branch = root.fork("plan_a");

    // Apply a sequence of hypothetical actions on the branch.
    branch.apply(&buy_grain).unwrap();
    branch.apply(&spend_coin).unwrap();
    assert_eq!(branch.fact("market", "grain"), Some(&Value::Int(8)));
    assert_eq!(branch.fact("agent.1", "coin"), Some(&Value::Int(8)));
    assert_ne!(branch.hash(), root_hash_before);

    // An invalid action must not mutate the branch.
    let hash_before_err = branch.hash();
    let err = branch.apply(&invalid_overdraft).unwrap_err();
    assert_eq!(err.code, ErrorCode::PreconditionFailed);
    assert_eq!(branch.hash(), hash_before_err);

    // Undo restores prior state.
    branch.undo().unwrap();
    assert_eq!(branch.fact("agent.1", "coin"), Some(&Value::Int(12)));

    // Root model and the live provider remain completely unchanged.
    assert_eq!(root.hash(), root_hash_before);
    assert_eq!(root.fact("market", "grain"), Some(&Value::Int(5)));
    assert_eq!(root.fact("agent.1", "coin"), Some(&Value::Int(12)));
    assert_eq!(world.facts[0].fact.value, Value::Int(5));
    assert_eq!(world.facts[1].fact.value, Value::Int(12));
    assert_eq!(world.draws.get(), 0);

    // Release clears resources and prevents further actions.
    root.release();
    assert!(root.is_released());
    assert!(root.enumerate_actions(10).is_empty());
    assert!(root.apply(&buy_grain).is_err());
}

#[test]
fn a_restricted_fact_is_absent_and_an_unknown_is_drawn_from_its_pool() {
    let world = sample_world();
    let observer = Observer::scoped("agent.1", &["public"]);
    let frontier = world.get_frontier("world").unwrap();

    let weather_pool = vec![Value::Str("clear".into()), Value::Str("rain".into()), Value::Str("fog".into())];
    let assumptions = Assumptions::new(777)
        .with_unknown_pool("region", "weather", weather_pool.clone())
        .with_unknown_pool("vault", "gold", vec![Value::Int(10), Value::Int(20)]);

    let model = <ProviderModel as HypotheticalModel>::create_root(&world, &observer, &frontier, &assumptions).unwrap();

    // Permitted facts are present.
    assert_eq!(model.fact("market", "grain"), Some(&Value::Int(5)));
    assert_eq!(model.fact("agent.1", "coin"), Some(&Value::Int(12)));

    // Restricted fact ("vault", "gold" = 999) is strictly ABSENT from observed facts.
    assert_eq!(model.fact("vault", "gold"), None, "restricted fact must not leak into model facts");

    // Unknowns are drawn from the declared pools using the model's own RNG, never the world's.
    let drawn_weather = model.sampled_unknown("region", "weather").expect("unknown must be drawn from pool");
    assert!(weather_pool.contains(drawn_weather));
    let drawn_vault = model.sampled_unknown("vault", "gold").expect("unknown pool for hidden fact");
    assert!(drawn_vault == &Value::Int(10) || drawn_vault == &Value::Int(20));
    assert_ne!(drawn_vault, &Value::Int(999), "sampled unknown must come from pool, not restricted truth");

    // Model RNG advanced, world RNG did NOT advance.
    assert!(model.rng.draws > 0);
    assert_eq!(world.draws.get(), 0, "hypothetical sampling must never draw from the live world RNG");

    // Same seed + assumptions reproduces the exact same canonical hash and draws.
    let model2 = ProviderModel::from_permitted(&world, &observer, &frontier, &assumptions).unwrap();
    assert_eq!(model.hash(), model2.hash());
    assert_eq!(model.sampled_unknown("region", "weather"), model2.sampled_unknown("region", "weather"));
}

#[test]
fn the_provider_is_unchanged_after_the_evaluation_and_a_moved_frontier_is_stale() {
    let mut world = sample_world();
    let observer = Observer::scoped("agent.1", &["public"]);
    let frontier = world.get_frontier("world").unwrap();

    let add_small = ProviderAction {
        id: "add_small".into(),
        subject: "market".into(),
        predicate: "grain".into(),
        change: FactChange::Add { delta: 1, min: Some(0), max: Some(50) },
    };
    let add_large = ProviderAction {
        id: "add_large".into(),
        subject: "market".into(),
        predicate: "grain".into(),
        change: FactChange::Add { delta: 5, min: Some(0), max: Some(50) },
    };

    let assumptions = Assumptions::new(99)
        .with_action(add_small)
        .with_action(add_large.clone())
        .with_objective("market", "grain")
        .with_max_steps(2);

    let model = ProviderModel::from_permitted(&world, &observer, &frontier, &assumptions).unwrap();
    let queries_after_build = world.queries.get();
    assert_eq!(queries_after_build, 1);
    assert!(!model.is_stale(&world).unwrap());

    // Run MCTS evaluation on the hypothetical model.
    let stats = mcts_search(&model, 99, 20);
    assert_eq!(stats.best_action.as_ref().map(|a| a.id.as_str()), Some("add_large"));

    // Provider was NOT queried or mutated during hypothetical search, and world RNG draws stayed 0.
    assert_eq!(world.queries.get(), queries_after_build);
    assert_eq!(world.draws.get(), 0);
    assert_eq!(world.facts[0].fact.value, Value::Int(5));

    // When the world advances to a new frontier, the model detects staleness and building at the old frontier fails.
    world.advance("r2", 11);
    assert!(model.is_stale(&world).unwrap(), "model must detect obsolete source frontier");

    let err = ProviderModel::from_permitted(&world, &observer, &frontier, &assumptions).unwrap_err();
    assert_eq!(err.code, ErrorCode::StaleCursor);
}

fn world_event(sequence: u64, event_type: &str) -> nexus::Event {
    nexus::Event {
        event_id: format!("mock:ev:{sequence}"),
        source: "mock:world".into(),
        sequence,
        tick: 10,
        event_type: event_type.into(),
        actor_id: None,
        subject_ids: vec!["market".into()],
        payload: Value::Null,
        cause_event_ids: vec![],
        correlation_id: None,
        visibility: "public".into(),
        schema_version: 1,
    }
}

/// OR-04.T1 and T3 with the rest of the model contract (spec 15: `sample` gives a "Hypothetical stochastic
/// outcome", `terminal` the "Terminal state and permitted result", `hash` a "Canonical model identity for
/// equivalence testing", `release` releases the model; spec 15.1: "A sampled hidden state shall be identified as
/// hypothetical"; "Hypothetical sampling shall not advance the live world's random stream"). A model is evaluated
/// over a sequence of actions to its horizon, where it is terminal and gives its result; `sample` draws again from
/// the declared pool on the model's own stream and marks the draw hypothetical; two models from the same world,
/// observer, frontier and assumptions hash the same and a changed one differently. Then the model and its branches
/// are released and dropped. Through all of it the world is unchanged: its facts, its frontier, its event log
/// (read through the contract before and after) and its random stream; nothing was queried after the build.
#[test]
fn evaluation_sampling_and_disposal_leave_the_world_its_state_event_log_and_random_stream() {
    let mut world = sample_world();
    world.events = vec![world_event(1, "market.opened"), world_event(2, "grain.delivered")];
    let observer = Observer::scoped("agent.1", &["public"]);
    let frontier = world.get_frontier("world").unwrap();
    let read_log = |w: &MockWorld| w.read_events("world", 0, None, &nexus::EventFilter::default(), &observer, 100).unwrap().events;
    let log_before = read_log(&world);
    assert_eq!(log_before.len(), 2);
    let facts_before = world.facts.clone();

    let buy = ProviderAction {
        id: "buy".into(),
        subject: "market".into(),
        predicate: "grain".into(),
        change: FactChange::Add { delta: 2, min: Some(0), max: Some(20) },
    };
    let assumptions = Assumptions::new(8)
        .with_unknown_pool("region", "weather", vec![Value::Str("clear".into()), Value::Str("rain".into())])
        .with_action(buy.clone())
        .with_objective("market", "grain")
        .with_max_steps(3);
    let root = ProviderModel::create_root(&world, &observer, &frontier, &assumptions).unwrap();
    let queries_after_build = world.queries.get();
    assert_eq!(root.hash(), ProviderModel::create_root(&world, &observer, &frontier, &assumptions).unwrap().hash(), "the same inputs, the same identity");
    let queries_after_build = queries_after_build + 1;

    // A sequence of actions to the horizon: terminal, with its result.
    let mut branch = root.fork("to_horizon");
    let mut values = Vec::new();
    while !branch.is_terminal() {
        assert_eq!(branch.terminal_result(), None);
        let acts = branch.enumerate_actions(8);
        assert_eq!(acts, vec![buy.clone()]);
        branch.apply(&acts[0]).unwrap();
        values.push(branch.evaluate(0));
    }
    assert_eq!(values, [7000, 9000, 11000]);
    assert_eq!(branch.terminal_result(), Some(Value::Int(11000)));
    assert!(branch.enumerate_actions(8).is_empty(), "a terminal model offers no action");
    assert_ne!(branch.hash(), root.hash());

    // Sampling: the model's own stream, marked hypothetical, from the declared pool.
    let mut sampler = root.fork("sampler");
    let draws_before = sampler.rng.draws;
    let s = sampler.sample().unwrap();
    assert_eq!(s.get("hypothetical"), Some(&Value::Bool(true)));
    let drawn = s.get("sampled").and_then(|m| m.get("region.weather")).cloned().unwrap();
    assert!(drawn == Value::Str("clear".into()) || drawn == Value::Str("rain".into()), "{drawn:?}");
    assert!(sampler.rng.draws > draws_before, "the draw is on the model's stream");
    assert_eq!(sampler.sampled_unknown("region", "weather"), Some(&drawn));
    assert_eq!(sampler.fact("region", "weather"), None, "a sample is not an observation");

    // Disposal.
    let mut root = root;
    for m in [&mut root, &mut branch, &mut sampler] {
        m.release();
        assert!(m.is_released());
        assert!(m.apply(&buy).is_err());
        assert!(m.sample().is_err());
    }
    drop((root, branch, sampler));

    assert_eq!(world.facts, facts_before);
    assert_eq!(world.get_frontier("world").unwrap(), frontier);
    assert_eq!(read_log(&world), log_before, "the event log is as it was");
    assert_eq!(world.draws.get(), 0);
    assert_eq!(world.queries.get(), queries_after_build, "evaluation and disposal read nothing from the world");
}
