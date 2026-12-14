//! Hypothetical model constructed from permitted facts through the NEXUS provider contract
//! (OR-04.T1..T3; ORACLE 15, 15.1).

#![cfg(feature = "algorithms")]

mod common;

use common::{fact, MockWorld};
use nexus::{ErrorCode, Observer, Provider, Value};
use oracle::algorithms::mcts_search;
use oracle::model::{Assumptions, FactChange, FactPredicate, HypotheticalModel, ProviderAction, ProviderModel};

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

/// OR-04.T2: "Hidden authoritative facts do not enter the model unless the observer is authorized to receive them.
/// Unknown facts use explicit assumptions or sampling." (spec 15.1: "Construct the root from the decision subject's
/// authorized observations and beliefs. Do not clone the unrestricted live world and give the decision provider
/// access to hidden fields"; "A sampled hidden state shall be identified as hypothetical"). The world holds
/// `vault.gold` = 999 under the policy `secret:vault`.
/// - An observer holding only `public` does not receive it: the fact is absent, it has no effective value, and 999
///   appears nowhere in the model's view. Its value there is only what an assumption says: with a declared pool it
///   is a sample, and an Add to it starts from that sample; with none, an Add to it is refused with
///   `UNKNOWN_REFERENCE`, naming the fact, and the model is unchanged.
/// - An observer that also holds `secret:vault` receives 999 (the positive control), and an Add starts from it.
/// - An Add to a fact neither observed nor covered by an assumption is refused the same way, and so is one to a fact
///   observed as `Unknown` with no pool; a Set needs no prior value and applies.
/// - An objective that is neither observed nor covered by an assumption is refused when the model is built.
#[test]
fn a_hidden_fact_enters_the_model_only_for_an_authorized_observer_and_unknowns_only_through_assumptions() {
    let mut world = sample_world();
    world.facts.push(common::VisibleFact {
        fact: nexus::Fact::new("market", "rumour", Value::Unknown, 10, "r1", "mock:world"),
        policy: "public".into(),
    });
    let frontier = world.get_frontier("world").unwrap();
    let add = |id: &str, subject: &str, predicate: &str, delta: i64| ProviderAction {
        id: id.into(),
        subject: subject.into(),
        predicate: predicate.into(),
        change: FactChange::Add { delta, min: None, max: None },
    };
    let mentions_999 = |v: &Value| format!("{v:?}").contains("999");

    // Unauthorized, no assumption about the vault.
    let public = Observer::scoped("agent.1", &["public"]);
    let mut blind = ProviderModel::from_permitted(&world, &public, &frontier, &Assumptions::new(1)).unwrap();
    assert_eq!(blind.fact("vault", "gold"), None);
    assert_eq!(blind.effective_value("vault", "gold"), None);
    assert!(!mentions_999(&blind.observe(0)), "the hidden value is nowhere in the model: {:?}", blind.observe(0));
    let hash = blind.hash();
    let err = blind.apply(&add("rob", "vault", "gold", 1)).unwrap_err();
    assert_eq!(err.code, ErrorCode::UnknownReference, "{err}");
    assert!(err.message.contains("vault.gold"), "the refusal names the fact: {err}");
    assert_eq!(blind.hash(), hash, "a refused action leaves the model as it was");

    // Neither observed nor declared; observed as Unknown without a pool; a Set needs no prior value.
    for (subject, predicate) in [("market", "silver"), ("market", "rumour")] {
        let err = blind.apply(&add("guess", subject, predicate, 1)).unwrap_err();
        assert_eq!(err.code, ErrorCode::UnknownReference, "{subject}.{predicate}: {err}");
        assert!(err.message.contains(&format!("{subject}.{predicate}")), "{err}");
        assert_eq!(blind.hash(), hash);
    }
    let set = ProviderAction { id: "post".into(), subject: "market".into(), predicate: "silver".into(), change: FactChange::Set(Value::Int(4)) };
    blind.apply(&set).unwrap();
    assert_eq!(blind.fact("market", "silver"), Some(&Value::Int(4)));
    blind.apply(&add("more", "market", "silver", 2)).unwrap();
    assert_eq!(blind.fact("market", "silver"), Some(&Value::Int(6)));

    // Unauthorized, with an assumption: the value is a sample, and the Add starts from it.
    let assumed = Assumptions::new(2).with_unknown_pool("vault", "gold", vec![Value::Int(10)]).with_unknown_pool("market", "rumour", vec![Value::Int(3)]);
    let mut guessing = ProviderModel::from_permitted(&world, &public, &frontier, &assumed).unwrap();
    assert_eq!(guessing.fact("vault", "gold"), None, "a sample is not an observation");
    assert_eq!(guessing.effective_value("vault", "gold"), Some(&Value::Int(10)));
    guessing.apply(&add("rob", "vault", "gold", 5)).unwrap();
    assert_eq!(guessing.effective_value("vault", "gold"), Some(&Value::Int(15)), "the Add starts from the sample, not from zero");
    guessing.apply(&add("spread", "market", "rumour", 1)).unwrap();
    assert_eq!(guessing.effective_value("market", "rumour"), Some(&Value::Int(4)));
    assert!(!mentions_999(&guessing.observe(0)));
    guessing.undo().unwrap();
    guessing.undo().unwrap();
    assert_eq!(guessing.effective_value("vault", "gold"), Some(&Value::Int(10)), "undo returns to the sample");

    // Authorized: the observer receives the hidden fact, and the Add starts from it.
    let keyholder = Observer::scoped("agent.2", &["public", "secret:vault"]);
    let mut seeing = ProviderModel::from_permitted(&world, &keyholder, &frontier, &Assumptions::new(1)).unwrap();
    assert_eq!(seeing.fact("vault", "gold"), Some(&Value::Int(999)));
    seeing.apply(&add("rob", "vault", "gold", 1)).unwrap();
    assert_eq!(seeing.fact("vault", "gold"), Some(&Value::Int(1000)));

    // An objective nothing observes and no assumption covers is refused at the build.
    let err = ProviderModel::from_permitted(&world, &public, &frontier, &Assumptions::new(1).with_objective("vault", "gold")).unwrap_err();
    assert_eq!(err.code, ErrorCode::UnknownReference, "{err}");
    assert!(err.message.contains("vault.gold"), "{err}");
    let model = ProviderModel::from_permitted(&world, &keyholder, &frontier, &Assumptions::new(1).with_objective("vault", "gold")).unwrap();
    assert_eq!(model.evaluate(0), 999_000);
    let model = ProviderModel::from_permitted(&world, &public, &frontier, &assumed.clone().with_objective("vault", "gold")).unwrap();
    assert_eq!(model.evaluate(0), 10_000, "the objective is the sample");
    assert_eq!(world.draws.get(), 0);
}

/// OR-02.T2 on a model derived from permitted facts: "Identical permitted inputs and a fixed seed reproduce the
/// selected result. Branch evaluation does not change authoritative state or its random stream." (spec 15.1: "Chance
/// outcomes shall use the job's private random stream. Hypothetical sampling shall not advance the live world's random
/// stream"; spec 19: "Use stable iteration order and independent random streams"). Two models are built from the same
/// world, observer, frontier and assumptions; a seeded search over each gives the same estimates for every action
/// (visits, outcome distribution, mean) and the same selected action, `buy`, whose outcomes differ from `sell`'s.
/// Each model is unchanged by the search (its hash and its own stream), and the world is unchanged: its facts, its
/// frontier, its draws, and no query after the two builds.
#[test]
fn identical_permitted_inputs_and_a_fixed_seed_reproduce_the_selected_result() {
    let world = sample_world();
    let observer = Observer::scoped("agent.1", &["public"]);
    let frontier = world.get_frontier("world").unwrap();
    let facts_before = world.facts.clone();
    let change = |id: &str, delta: i64| ProviderAction {
        id: id.into(),
        subject: "market".into(),
        predicate: "grain".into(),
        change: FactChange::Add { delta, min: Some(0), max: Some(20) },
    };
    let assumptions = Assumptions::new(31).with_action(change("buy", 3)).with_action(change("sell", -2)).with_objective("market", "grain").with_max_steps(3);
    let first = ProviderModel::from_permitted(&world, &observer, &frontier, &assumptions).unwrap();
    let second = ProviderModel::from_permitted(&world, &observer, &frontier, &assumptions).unwrap();
    assert_eq!(first.hash(), second.hash());
    let (hash, rng) = (first.hash(), first.rng.clone());

    let a = oracle::algorithms::mcts_estimates(&first, 7, 40);
    let b = oracle::algorithms::mcts_estimates(&second, 7, 40);
    assert_eq!(a, b, "identical permitted inputs and seed, identical estimates");
    assert_eq!(a.best().map(|c| c.action.id.clone()), Some("buy".to_string()));
    assert_eq!(mcts_search(&first, 7, 40).best_action.map(|x| x.id), Some("buy".to_string()));
    let outcomes = |id: &str| a.candidates.iter().find(|c| c.action.id == id).unwrap().outcomes.keys().copied().collect::<Vec<_>>();
    assert_ne!(outcomes("buy"), outcomes("sell"), "two actions, two outcome distributions");
    assert!(a.candidates.iter().all(|c| c.visits == 20));

    assert_eq!(first.hash(), hash, "the search evaluates on branches");
    assert_eq!(first.rng, rng, "the model's own stream is untouched by the search");
    assert_eq!(world.facts, facts_before);
    assert_eq!(world.get_frontier("world").unwrap(), frontier);
    assert_eq!(world.draws.get(), 0);
    assert_eq!(world.queries.get(), 2, "two builds, and nothing read during the searches");
}

/// A fact as the mock world holds it, with arguments.
fn fact_with(subject: &str, predicate: &str, arguments: Vec<Value>, value: i64) -> common::VisibleFact {
    let mut f = fact(subject, predicate, value, "public", 10);
    f.fact.arguments = arguments;
    f
}

/// OR-04.T1: "A caller can evaluate a sequence of hypothetical actions against a model derived from permitted facts."
/// Derived faithfully: a NEXUS fact is its subject, predicate and arguments, and facts that differ only in their
/// arguments (a predicate of cardinality many: what the camp holds, per item) are different facts. The world serves
/// `camp.holds(axe)` = 5, `camp.holds(rope)` = 2 and `camp.holds` = 9 with no arguments: all three are in the model,
/// each under its own address. An action names the fact it changes by subject, predicate and arguments
/// (`FactPredicate::with_arguments`): taking an axe changes `holds(axe)` only, and an action whose predicate is a plain
/// string changes the fact with no arguments only. A sequence of the two is evaluated and undone step by step. An
/// assumption and an objective can address a fact with arguments too. A page that serves one address twice is two
/// facts at one frontier (a predicate of cardinality many): both are kept, not one value silently kept.
#[test]
fn facts_that_differ_only_in_their_arguments_are_kept_apart_and_an_action_changes_only_the_one_it_names() {
    let axe = || vec![Value::from("axe")];
    let rope = || vec![Value::from("rope")];
    let world = MockWorld::new("r1", 10, vec![fact_with("camp", "holds", axe(), 5), fact_with("camp", "holds", rope(), 2), fact("camp", "holds", 9, "public", 10)]);
    let observer = Observer::scoped("agent.1", &["public"]);
    let frontier = world.get_frontier("world").unwrap();
    let take_axe = ProviderAction {
        id: "take_axe".into(),
        subject: "camp".into(),
        predicate: FactPredicate::with_arguments("holds", axe()),
        change: FactChange::Add { delta: -1, min: Some(0), max: None },
    };
    let stock_up = ProviderAction { id: "stock_up".into(), subject: "camp".into(), predicate: "holds".into(), change: FactChange::Add { delta: 3, min: None, max: None } };
    let assumptions = Assumptions::new(7)
        .with_action(take_axe.clone())
        .with_action(stock_up.clone())
        .with_unknown_pool_at("camp", "holds", &[Value::from("lamp")], vec![Value::Int(1), Value::Int(2)])
        .with_objective_at("camp", "holds", &axe());
    let mut model = ProviderModel::from_permitted(&world, &observer, &frontier, &assumptions).unwrap();

    let held = |m: &ProviderModel| (m.fact_at("camp", "holds", &axe()).cloned(), m.fact_at("camp", "holds", &rope()).cloned(), m.fact("camp", "holds").cloned());
    assert_eq!(held(&model), (Some(Value::Int(5)), Some(Value::Int(2)), Some(Value::Int(9))), "all three facts are in the model");
    let facts = model.observe(0).get("facts").and_then(Value::as_map).cloned().unwrap();
    assert_eq!(facts.len(), 3, "{facts:?}");
    assert_eq!(facts.get("camp.holds(\"axe\")"), Some(&Value::Int(5)));
    assert_eq!(facts.get("camp.holds"), Some(&Value::Int(9)));
    assert_eq!(model.evaluate(0), 5000, "the objective is the fact with arguments");
    let lamp = model.sampled_unknown_at("camp", "holds", &[Value::from("lamp")]).cloned().expect("an assumption addresses a fact with arguments");
    assert!(lamp == Value::Int(1) || lamp == Value::Int(2));
    assert_eq!(model.effective_value_at("camp", "holds", &[Value::from("lamp")]), Some(&lamp));

    let start = model.clone();
    model.apply(&take_axe).unwrap();
    assert_eq!(held(&model), (Some(Value::Int(4)), Some(Value::Int(2)), Some(Value::Int(9))), "taking an axe changes holds(axe) only");
    model.apply(&stock_up).unwrap();
    assert_eq!(held(&model), (Some(Value::Int(4)), Some(Value::Int(2)), Some(Value::Int(12))), "a plain predicate changes the fact with no arguments only");
    assert_eq!(model.evaluate(0), 4000);
    model.undo().unwrap();
    assert_eq!(held(&model), (Some(Value::Int(4)), Some(Value::Int(2)), Some(Value::Int(9))));
    model.undo().unwrap();
    assert_eq!(model, start);
    for _ in 0..5 {
        model.apply(&take_axe).unwrap();
    }
    assert_eq!(model.apply(&take_axe).unwrap_err().code, ErrorCode::PreconditionFailed, "holds(axe) is at its minimum");
    assert_eq!(held(&model), (Some(Value::Int(0)), Some(Value::Int(2)), Some(Value::Int(9))));

    // The same address served twice is two facts at one frontier (a predicate of cardinality many), both kept.
    let twice = MockWorld::new("r1", 10, vec![fact_with("camp", "holds", axe(), 5), fact_with("camp", "holds", axe(), 6)]);
    let both = ProviderModel::from_permitted(&twice, &observer, &twice.get_frontier("world").unwrap(), &Assumptions::new(7)).unwrap();
    assert_eq!(both.facts_at("camp", "holds", &axe()), vec![&Value::Int(5), &Value::Int(6)]);
}

/// Spec 15: `undo` gives "Restored prior state when reversible capability is supported", and the model declares
/// itself reversible. `sample` changes the model (its samples of the declared unknowns and its own stream), so `undo`
/// after a `sample` restores both: `sampled_unknown`, `effective_value`, the stream and `hash` are as they were before
/// the sample. Undo takes back the last `apply` or `sample`, in order: apply, sample, undo, undo is the start.
#[test]
fn sample_then_undo_restores_the_samples_the_stream_and_the_hash() {
    let world = sample_world();
    let observer = Observer::scoped("agent.1", &["public"]);
    let frontier = world.get_frontier("world").unwrap();
    let pool: Vec<Value> = (1..=6).map(Value::Int).collect();
    let buy = ProviderAction { id: "buy".into(), subject: "market".into(), predicate: "grain".into(), change: FactChange::Add { delta: 1, min: None, max: None } };
    let mut model = ProviderModel::from_permitted(&world, &observer, &frontier, &Assumptions::new(3).with_unknown_pool("vault", "gold", pool).with_action(buy.clone())).unwrap();
    assert!(model.describe_model().capabilities.reversible);
    let state = |m: &ProviderModel| (m.sampled_unknown("vault", "gold").cloned(), m.effective_value("vault", "gold").cloned(), m.rng.clone(), m.hash());

    let start = state(&model);
    let mut changed_value = false;
    for _ in 0..8 {
        let before = state(&model);
        let drawn = model.sample().unwrap();
        assert_eq!(drawn.get("hypothetical"), Some(&Value::Bool(true)));
        let after = state(&model);
        assert_ne!(after.2, before.2, "a sample draws from the model's stream");
        changed_value |= after.0 != before.0;
        model.undo().unwrap();
        assert_eq!(state(&model), before, "undo after sample restores the sample, the value, the stream and the hash");
    }
    assert!(changed_value, "some sample changed the value, so the restoration was tested on a real change");
    assert_eq!(state(&model), start);

    model.apply(&buy).unwrap();
    model.sample().unwrap();
    model.undo().unwrap();
    assert_eq!(model.fact("market", "grain"), Some(&Value::Int(6)), "undo takes back the sample, not the apply");
    model.undo().unwrap();
    assert_eq!(state(&model), start);
    assert_eq!(model.fact("market", "grain"), Some(&Value::Int(5)));
    assert_eq!(model.undo().unwrap_err().code, ErrorCode::InvalidTransition, "nothing left to undo");
}

/// A fact as a world without arguments serves it: subject, predicate and value, at revision `revision`.
fn served(subject: &str, predicate: &str, value: Value, revision: &str) -> common::VisibleFact {
    common::VisibleFact { fact: nexus::Fact::new(subject, predicate, value, 10, revision, "mock:world"), policy: "public".into() }
}

/// OR-04.T1: "A caller can evaluate a sequence of hypothetical actions against a model derived from permitted facts",
/// where a subject holds several facts of one predicate and the world serves them with no arguments, as EDICT serves
/// a predicate of cardinality many (its default): `camp:a` holds `"axe"` and `"rope"`, both `example:holds`. Several
/// values at one frontier are not "facts from different revisions" (spec 9), so:
/// - the model holds every permitted fact: `facts_at` gives both values; `fact_at` gives none, there being no one
///   value; the observation lists both; the other facts are there as before;
/// - an action names the fact it changes among those at the address by the value it holds
///   (`FactPredicate::holding`): trading the axe for a knife, then the knife for a saw, changes that fact alone, the
///   rope untouched; undo walks back to the root, its hash included; a fork is independent;
/// - an action naming a value the address does not hold is refused `UNKNOWN_REFERENCE`, and one naming no value at an
///   address holding several is refused `INVALID_SCHEMA` (it does not say which), each changing nothing;
/// - integer facts are changed the same way (an Add to the debt of 5 leaves the debt of 7), two facts holding the same
///   value are both kept and one of them changed, and the evaluation with no objective counts every fact;
/// - an objective at an address holding several values is refused `INVALID_SCHEMA` (there is no one value to score);
/// - what spec 9 forbids is refused: a page that combines facts from different revisions, `STALE_CURSOR`;
/// - none of it reached the world.
#[test]
fn two_facts_on_one_subject_and_predicate_with_no_arguments_are_both_in_the_model_and_an_action_changes_the_one_it_names() {
    let s = |v: &str| Value::from(v);
    let world = MockWorld::new(
        "r1",
        10,
        vec![
            served("camp:a", "example:holds", s("axe"), "r1"),
            served("camp:a", "example:holds", s("rope"), "r1"),
            served("camp:a", "example:strength", Value::Int(7), "r1"),
            served("camp:a", "example:owes", Value::Int(7), "r1"),
            served("camp:a", "example:owes", Value::Int(5), "r1"),
            served("camp:b", "example:holds", s("axe"), "r1"),
            served("camp:b", "example:holds", s("axe"), "r1"),
        ],
    );
    let observer = Observer::scoped("agent.1", &["public"]);
    let frontier = world.get_frontier("world").unwrap();
    let trade = |id: &str, subject: &str, from: &str, to: &str| ProviderAction {
        id: id.into(),
        subject: subject.into(),
        predicate: FactPredicate::from("example:holds").holding(s(from)),
        change: FactChange::Set(s(to)),
    };
    let pay = ProviderAction {
        id: "pay".into(),
        subject: "camp:a".into(),
        predicate: FactPredicate::from("example:owes").holding(Value::Int(5)),
        change: FactChange::Add { delta: -2, min: Some(0), max: None },
    };
    let assumptions = Assumptions::new(3)
        .with_action(trade("knife", "camp:a", "axe", "knife"))
        .with_action(trade("saw", "camp:a", "knife", "saw"))
        .with_action(pay.clone())
        .with_max_steps(8);
    let mut model = ProviderModel::from_permitted(&world, &observer, &frontier, &assumptions).unwrap();

    let held = |m: &ProviderModel| m.facts_at("camp:a", "example:holds", &[]).into_iter().cloned().collect::<Vec<_>>();
    assert_eq!(held(&model), vec![s("axe"), s("rope")], "both facts are in the model");
    assert_eq!(model.fact("camp:a", "example:holds"), None, "there is no one value at the address");
    assert_eq!(model.fact("camp:a", "example:strength"), Some(&Value::Int(7)), "the other facts are there as before");
    assert_eq!(model.facts_at("camp:a", "example:strength", &[]), vec![&Value::Int(7)]);
    let observed = model.observe(0);
    assert_eq!(
        observed.get("multi_valued_facts").and_then(|m| m.get("camp:a.example:holds")),
        Some(&Value::List(vec![s("axe"), s("rope")])),
        "the observation lists both: {observed:?}"
    );
    assert_eq!(model.evaluate(0), (7 + 7 + 5) * 1000, "every integer fact counts");

    // The sequence knife, saw changes the axe fact alone.
    let root = model.clone();
    let h0 = model.hash();
    let by_id = |m: &ProviderModel, id: &str| m.enumerate_actions(16).into_iter().find(|a| a.id == id).unwrap();
    model.apply(&by_id(&model, "knife")).unwrap();
    assert_eq!(held(&model), vec![s("knife"), s("rope")]);
    let fork = model.fork("branch");
    model.apply(&by_id(&model, "saw")).unwrap();
    assert_eq!(held(&model), vec![s("rope"), s("saw")], "two facts still, one changed");
    assert_eq!(held(&fork), vec![s("knife"), s("rope")], "a fork is independent");
    model.undo().unwrap();
    assert_eq!(held(&model), vec![s("knife"), s("rope")]);
    model.undo().unwrap();
    assert_eq!((model.hash(), &model), (h0, &root), "undo walks back to the root");

    // Refusals change nothing.
    let lamp = trade("lamp", "camp:a", "lamp", "oil");
    assert_eq!(model.apply(&lamp).unwrap_err().code, ErrorCode::UnknownReference);
    let unnamed = ProviderAction { id: "which".into(), subject: "camp:a".into(), predicate: "example:holds".into(), change: FactChange::Set(s("oil")) };
    let err = model.apply(&unnamed).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidSchema, "{err}");
    assert_eq!(model, root, "a refused action changes nothing");

    // Integer facts, and two facts holding one value.
    model.apply(&pay).unwrap();
    assert_eq!(model.facts_at("camp:a", "example:owes", &[]), vec![&Value::Int(3), &Value::Int(7)], "the debt of 5 is paid down, the debt of 7 is not");
    model.undo().unwrap();
    assert_eq!(model.facts_at("camp:b", "example:holds", &[]), vec![&s("axe"), &s("axe")], "two facts holding one value are both kept");
    model.apply(&trade("b_knife", "camp:b", "axe", "knife")).unwrap();
    assert_eq!(model.facts_at("camp:b", "example:holds", &[]), vec![&s("axe"), &s("knife")], "one of them is changed");

    // An objective needs one value.
    let err = ProviderModel::from_permitted(&world, &observer, &frontier, &Assumptions::new(3).with_objective("camp:a", "example:owes")).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidSchema, "{err}");

    // Facts from different revisions on one page are refused.
    let mixed = MockWorld::new("r2", 10, vec![served("camp:a", "example:holds", s("axe"), "r1"), served("camp:a", "example:holds", s("rope"), "r2")]);
    let err = ProviderModel::from_permitted(&mixed, &observer, &mixed.get_frontier("world").unwrap(), &Assumptions::new(3)).unwrap_err();
    assert_eq!(err.code, ErrorCode::StaleCursor, "{err}");

    assert_eq!(world.draws.get(), 0);
    assert_eq!(world.queries.get(), 2, "the builds read the world, nothing else did");
}
