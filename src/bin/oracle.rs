//! Headless ORACLE CLI: evaluate algorithms and benchmark independent subjects (spec 25, 27).
//!
//! oracle eval utility|goap|csp
//! oracle bench <subjects>

use nexus::{json, Value};
use oracle::algorithms::{plan_goap, solve_csp, Constraint, CspProblem, GoapAction, GoapState, UtilityCandidate, UtilityEvaluator};
use std::collections::BTreeMap;
use std::time::Instant;

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str).unwrap_or("") {
        "eval" => match args.get(1).map(String::as_str).unwrap_or("utility") {
            "utility" => {
                let eval = UtilityEvaluator::default();
                let cands = vec![
                    UtilityCandidate { id: "a:rest".into(), eligible: true, factors: BTreeMap::from([("need".into(), 400)]), payload: Value::Null },
                    UtilityCandidate { id: "a:forage".into(), eligible: true, factors: BTreeMap::from([("need".into(), 800)]), payload: Value::Null },
                ];
                let res = eval.evaluate(&cands, 32);
                println!("{}", json::encode(&Value::map([("best", res.ranked[0].0.as_str().into()), ("score", res.ranked[0].1.into())])));
            }
            "goap" => {
                let init = GoapState::from([("has_wood".into(), false.into()), ("has_fire".into(), false.into())]);
                let goal = GoapState::from([("has_fire".into(), true.into())]);
                let actions = vec![
                    GoapAction { id: "gather_wood".into(), cost: 2, preconditions: GoapState::new(), effects: GoapState::from([("has_wood".into(), true.into())]) },
                    GoapAction { id: "light_fire".into(), cost: 1, preconditions: GoapState::from([("has_wood".into(), true.into())]), effects: GoapState::from([("has_fire".into(), true.into())]) },
                ];
                let out = plan_goap(init, goal, actions, 64).map_err(|e| e.message)?;
                println!("{out:?}");
            }
            "csp" => {
                let prob = CspProblem {
                    domains: BTreeMap::from([("x".into(), vec![1, 2, 3]), ("y".into(), vec![1, 2, 3])]),
                    constraints: vec![Constraint::LessThan("x".into(), "y".into()), Constraint::SumAtMost(vec!["x".into(), "y".into()], 4)],
                };
                println!("{:?}", solve_csp(&prob, 100));
            }
            other => return Err(format!("unknown eval mode {other}")),
        },
        "bench" => {
            let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1000);
            let eval = UtilityEvaluator::default();
            let cands = vec![
                UtilityCandidate { id: "a:1".into(), eligible: true, factors: BTreeMap::from([("u".into(), 300)]), payload: Value::Null },
                UtilityCandidate { id: "a:2".into(), eligible: true, factors: BTreeMap::from([("u".into(), 700)]), payload: Value::Null },
                UtilityCandidate { id: "a:3".into(), eligible: true, factors: BTreeMap::from([("u".into(), 500)]), payload: Value::Null },
            ];
            let t0 = Instant::now();
            let mut total_evals = 0u64;
            for _ in 0..n {
                total_evals += eval.evaluate(&cands, 16).evaluated;
            }
            let ms = t0.elapsed().as_millis() as i64;
            println!("{}", json::encode(&Value::map([("subjects", (n as i64).into()), ("evaluations", (total_evals as i64).into()), ("elapsed_ms", ms.into())])));
        }
        _ => println!("usage: oracle eval <utility|goap|csp> | oracle bench <subjects>"),
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
