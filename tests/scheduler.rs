//! Scheduler triggers, outcome-driven reevaluation, stale context detection,
//! obsolete job cancellation, and fair scheduling with aging (OR-02.T3; ORACLE 9, 10, 11.2, 12).

mod common;

use common::{fact, MockWorld};
use nexus::{ErrorCode, Value};
use oracle::protocol::{DecisionContext, DecisionResult, DecisionStage, JobStatus, ResultKind, WorkBudget};
use oracle::provider::HostCallbackProvider;
use oracle::runtime::{DecisionRuntime, JobTrigger, ScheduledJob};

fn action_provider(id: &str) -> HostCallbackProvider {
    HostCallbackProvider::new(id, &[DecisionStage::ActionSelection], |ctx, _| {
        // Choose based on confirmed_outcome if present in payload; otherwise default to "approach_market".
        let action = match ctx.payload.get("confirmed_outcome").and_then(Value::as_str) {
            Some("blocked") => "take_detour",
            Some("succeeded") => "continue_route",
            _ => "approach_market",
        };
        Ok(DecisionResult::completed(
            ctx,
            &format!("res:{}", ctx.job_id),
            ResultKind::ActionProposal,
            Value::map([
                ("action", action.into()),
                ("predicted_outcome", "reached_market".into()),
            ]),
        ))
    })
    .unwrap()
}

#[test]
fn an_unexpected_confirmed_outcome_queues_a_new_job_and_the_choice_changes() {
    let mut rt = DecisionRuntime::new(11);
    rt.register_provider(Box::new(action_provider("host:nav"))).unwrap();

    let ctx = DecisionContext::new("job:nav:1", "agent.1", DecisionStage::ActionSelection, 1, 1);
    let scheduled = ScheduledJob::new("host:nav", ctx, 10, 1, 1)
        .with_trigger(JobTrigger::UnexpectedOutcome { predicted: "reached_market".into() });
    rt.schedule_job(scheduled).unwrap();

    // Run initial job at tick 1 -> proposes "approach_market".
    let ran = rt.step_scheduler(1, 1, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].job_id, "job:nav:1");
    assert_eq!(ran[0].proposal.get("action").and_then(Value::as_str), Some("approach_market"));
    assert_eq!(rt.queue_depth(), 0);

    // Deliver an EXPECTED confirmed outcome for another id? No, first test that an unexpected
    // confirmed outcome ("blocked" != "reached_market") queues a reevaluation job for agent.1.
    let applied = rt
        .deliver_outcome(
            "host:nav",
            "out:1",
            &Value::map([
                ("job_id", "job:nav:1".into()),
                ("subject_id", "agent.1".into()),
                ("outcome", "blocked".into()),
            ]),
        )
        .unwrap();
    assert!(applied);
    assert_eq!(rt.queue_depth(), 1, "unexpected confirmed outcome must queue a reevaluation job");

    // Duplicate delivery of the same outcome_id must be idempotent and not queue another job.
    let dup = rt
        .deliver_outcome(
            "host:nav",
            "out:1",
            &Value::map([
                ("job_id", "job:nav:1".into()),
                ("subject_id", "agent.1".into()),
                ("outcome", "blocked".into()),
            ]),
        )
        .unwrap();
    assert!(!dup);
    assert_eq!(rt.queue_depth(), 1);

    // Step scheduler at tick 2 -> reevaluation job runs and changes choice to "take_detour".
    let reeval = rt.step_scheduler(2, 4, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert_eq!(reeval.len(), 1);
    assert_ne!(reeval[0].job_id, "job:nav:1");
    assert_eq!(reeval[0].proposal.get("action").and_then(Value::as_str), Some("take_detour"));

    // An expected confirmed outcome matching the prediction must NOT queue a reevaluation job.
    let ctx2 = DecisionContext::new("job:nav:2", "agent.2", DecisionStage::ActionSelection, 3, 1);
    let sched2 = ScheduledJob::new("host:nav", ctx2, 10, 3, 3)
        .with_trigger(JobTrigger::UnexpectedOutcome { predicted: "reached_market".into() });
    rt.schedule_job(sched2).unwrap();
    let ran2 = rt.step_scheduler(3, 1, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert_eq!(ran2.len(), 1);
    assert_eq!(rt.queue_depth(), 0);

    rt.deliver_outcome(
        "host:nav",
        "out:2",
        &Value::map([
            ("job_id", "job:nav:2".into()),
            ("subject_id", "agent.2".into()),
            ("outcome", "reached_market".into()),
        ]),
    )
    .unwrap();
    assert_eq!(rt.queue_depth(), 0, "expected confirmed outcome must not queue reevaluation");
}

#[test]
fn a_predicted_outcome_is_not_confirmed_until_delivered() {
    let mut rt = DecisionRuntime::new(12);
    rt.register_provider(Box::new(action_provider("host:nav"))).unwrap();

    let ctx = DecisionContext::new("job:pred:1", "agent.1", DecisionStage::ActionSelection, 1, 1);
    let sched = ScheduledJob::new("host:nav", ctx, 5, 1, 1)
        .with_trigger(JobTrigger::UnexpectedOutcome { predicted: "reached_market".into() });
    rt.schedule_job(sched).unwrap();

    let ran = rt.step_scheduler(1, 1, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].status, JobStatus::Completed);
    assert_eq!(ran[0].kind, ResultKind::ActionProposal);

    // Completing the job produces a proposal with a predicted outcome; it is NOT confirmed yet.
    assert!(!rt.is_outcome_confirmed("job:pred:1"));
    assert!(rt.confirmed_outcomes().is_empty());

    // Only deliver_outcome records a confirmed outcome.
    rt.deliver_outcome(
        "host:nav",
        "out:pred:1",
        &Value::map([
            ("job_id", "job:pred:1".into()),
            ("subject_id", "agent.1".into()),
            ("outcome", "reached_market".into()),
        ]),
    )
    .unwrap();
    assert!(rt.is_outcome_confirmed("job:pred:1"));
    assert_eq!(rt.confirmed_outcomes().len(), 1);
    assert_eq!(rt.confirmed_outcomes()[0].outcome, Value::Str("reached_market".into()));
}

#[test]
fn a_job_whose_frontier_is_gone_is_stale_context() {
    let mut world = MockWorld::new("r1", 1, vec![fact("market", "stock", 10, "public", 1)]);
    let mut rt = DecisionRuntime::new(13);
    rt.register_provider(Box::new(action_provider("host:nav"))).unwrap();
    rt.sync_frontier("world", &world).unwrap();

    // Job 1 is bound to frontier r1, while world is still at r1.
    let mut ctx1 = DecisionContext::new("job:stale:1", "agent.1", DecisionStage::ActionSelection, 1, 1);
    ctx1.frontier.insert("world".into(), "r1".into());
    rt.schedule_job(ScheduledJob::new("host:nav", ctx1, 5, 2, 1)).unwrap();

    // World advances to r2 before job 1 runs.
    world.advance("r2", 2);
    rt.sync_frontier("world", &world).unwrap();

    // Stepping the scheduler cancels the obsolete stale job and records STALE_CONTEXT.
    let ran = rt.step_scheduler(2, 4, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert!(ran.is_empty(), "stale job must not execute");
    assert_eq!(rt.queue_depth(), 0, "stale job must be removed from queue");
    assert!(
        rt.traces().iter().any(|t| t.job_id == "job:stale:1" && t.status == JobStatus::Cancelled && t.reason_code == "STALE_CONTEXT"),
        "stale job must be cancelled with STALE_CONTEXT trace"
    );

    // Direct begin_job with a stale frontier also returns ErrorCode::StaleCursor (STALE_CONTEXT).
    let mut ctx2 = DecisionContext::new("job:stale:2", "agent.1", DecisionStage::ActionSelection, 2, 1);
    ctx2.frontier.insert("world".into(), "r1".into());
    let err = rt.begin_job("host:nav", ctx2).unwrap_err();
    assert_eq!(err.code, ErrorCode::StaleCursor);
    assert!(err.message.contains("STALE_CONTEXT"));

    // Obsolete queued jobs are also cancelled when a lease is transferred (epoch increments) or deadline passes.
    rt.grant_lease("agent.2", "action_selection", "host:nav").unwrap();
    let ctx3 = DecisionContext::new("job:ep:1", "agent.2", DecisionStage::ActionSelection, 2, 1);
    rt.schedule_job(ScheduledJob::new("host:nav", ctx3, 5, 3, 2)).unwrap();
    assert_eq!(rt.queue_depth(), 1);
    rt.transfer_lease("agent.2", "action_selection", "host:nav").unwrap();
    assert_eq!(rt.queue_depth(), 0, "obsolete queued job must be cancelled on lease transfer");
}

#[test]
fn jobs_are_fair_across_subjects_and_their_age_is_reported() {
    let mut rt = DecisionRuntime::new(14);
    rt.register_provider(Box::new(action_provider("host:nav"))).unwrap();

    // Enqueue 2 jobs each for subjects A, B, C at equal priority (10) at tick 1.
    for (subj, n) in [("agent.a", 2), ("agent.b", 2), ("agent.c", 2)] {
        for i in 1..=n {
            let ctx = DecisionContext::new(&format!("job:{subj}:{i}"), subj, DecisionStage::ActionSelection, 1, 1);
            rt.schedule_job(ScheduledJob::new("host:nav", ctx, 10, 1, 1)).unwrap();
        }
    }

    assert_eq!(rt.queue_depth(), 6);
    assert_eq!(rt.oldest_job_age(5), 4);

    // Run 3 jobs at tick 1 -> round-robin serves A, B, C (one each, not all of A first).
    let round1 = rt.step_scheduler(1, 3, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    let subjects1: Vec<&str> = round1
        .iter()
        .map(|r| r.job_id.split(':').nth(1).unwrap())
        .collect();
    assert_eq!(subjects1, vec!["agent.a", "agent.b", "agent.c"]);
    assert_eq!(rt.queue_depth(), 3);

    // Run remaining 3 jobs at tick 2 -> A, B, C again.
    let round2 = rt.step_scheduler(2, 3, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    let subjects2: Vec<&str> = round2
        .iter()
        .map(|r| r.job_id.split(':').nth(1).unwrap())
        .collect();
    assert_eq!(subjects2, vec!["agent.a", "agent.b", "agent.c"]);
    assert_eq!(rt.queue_depth(), 0);
    assert_eq!(rt.oldest_job_age(2), 0);

    // Aging prevents starvation: a low-priority job enqueued at tick 10 (priority 1)
    // overtakes a newly-enqueued high-priority job (priority 5) at tick 16 (age 6 -> effective 7 > 5).
    let low_ctx = DecisionContext::new("job:low:1", "agent.low", DecisionStage::ActionSelection, 10, 1);
    rt.schedule_job(ScheduledJob::new("host:nav", low_ctx, 1, 10, 10)).unwrap();

    // At tick 10, a high-priority job runs first.
    let high1 = DecisionContext::new("job:high:1", "agent.high", DecisionStage::ActionSelection, 10, 1);
    rt.schedule_job(ScheduledJob::new("host:nav", high1, 5, 10, 10)).unwrap();
    let r10 = rt.step_scheduler(10, 1, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert_eq!(r10[0].job_id, "job:high:1");

    // Inspector reports queue_depth = 1 and oldest_job_age at tick 16 = 6.
    assert_eq!(rt.queue_depth(), 1);
    assert_eq!(rt.oldest_job_age(16), 6);

    // At tick 16, another high-priority job arrives (priority 5, age 0 -> eff 5),
    // but agent.low has age 6 (priority 1 + 6 = 7), so agent.low runs first!
    let high2 = DecisionContext::new("job:high:2", "agent.high", DecisionStage::ActionSelection, 16, 1);
    rt.schedule_job(ScheduledJob::new("host:nav", high2, 5, 16, 16)).unwrap();
    let r16 = rt.step_scheduler(16, 1, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert_eq!(r16[0].job_id, "job:low:1", "aging must allow long-waiting low-priority job to run");

    let insp = rt.inspect();
    assert_eq!(insp.queue_depth, 1);
    assert_eq!(insp.oldest_job_age, 0);

    // Interval, Deadline, and Event triggers:
    // 1. Interval trigger reschedules the next occurrence automatically.
    let int_ctx = DecisionContext::new("job:int:1", "agent.int", DecisionStage::ActionSelection, 20, 1);
    rt.schedule_job(
        ScheduledJob::new("host:nav", int_ctx, 10, 20, 20)
            .with_trigger(JobTrigger::Interval { every_ticks: 5 }),
    )
    .unwrap();
    let r20 = rt.step_scheduler(20, 2, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert!(r20.iter().any(|r| r.job_id == "job:int:1"));
    assert_eq!(rt.queue_depth(), 1, "interval trigger must schedule next occurrence at tick 25");
    // Not due at tick 24
    let r24 = rt.step_scheduler(24, 2, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert!(r24.is_empty());
    // Due at tick 25
    let r25 = rt.step_scheduler(25, 2, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert_eq!(r25.len(), 1);

    // 2. Event trigger makes a waiting job due immediately on notify_event.
    let ev_ctx = DecisionContext::new("job:ev:1", "agent.ev", DecisionStage::ActionSelection, 25, 1);
    rt.schedule_job(
        ScheduledJob::new("host:nav", ev_ctx, 10, 100, 25)
            .with_trigger(JobTrigger::Event { event_type: "alarm.raised".into() }),
    )
    .unwrap();
    let triggered = rt.notify_event("alarm.raised", Some("agent.ev"), 26);
    assert_eq!(triggered, vec!["job:ev:1".to_string()]);
    let r26 = rt.step_scheduler(26, 2, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert!(r26.iter().any(|r| r.job_id == "job:ev:1"));

    // 3. Deadline trigger expires a job if current_tick > deadline.
    let dl_ctx = DecisionContext::new("job:dl:1", "agent.dl", DecisionStage::ActionSelection, 26, 1);
    rt.schedule_job(
        ScheduledJob::new("host:nav", dl_ctx, 1, 30, 26)
            .with_trigger(JobTrigger::Deadline { tick: 28 }),
    )
    .unwrap();
    let _ = rt.step_scheduler(29, 2, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert!(rt.traces().iter().any(|t| t.job_id == "job:dl:1" && t.status == JobStatus::Expired));
}

/// OR-02.T3 ("An unexpected confirmed outcome causes reevaluation") when the first delivery fails (spec 18: "A repeated
/// outcome notification shall not apply an adaptation twice"; spec 26, queue overflow: "retain required outcome
/// records"). A delivery addressed to a provider that is not registered is refused with `UNKNOWN_REFERENCE` and
/// records nothing: the outcome is not confirmed and nothing is queued. Delivered again, correctly addressed, it is
/// not taken for a duplicate: it is applied once, confirmed, and queues the reevaluation; a third delivery is the
/// duplicate.
#[test]
fn a_failed_outcome_delivery_is_not_taken_for_a_duplicate_when_it_is_retried() {
    let mut rt = DecisionRuntime::new(15);
    rt.register_provider(Box::new(action_provider("host:nav"))).unwrap();
    let ctx = DecisionContext::new("job:retry:1", "agent.1", DecisionStage::ActionSelection, 1, 1);
    rt.schedule_job(ScheduledJob::new("host:nav", ctx, 10, 1, 1).with_trigger(JobTrigger::UnexpectedOutcome { predicted: "reached_market".into() }))
        .unwrap();
    rt.step_scheduler(1, 1, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    let blocked = Value::map([("job_id", "job:retry:1".into()), ("subject_id", "agent.1".into()), ("outcome", "blocked".into())]);

    let err = rt.deliver_outcome("host:missing", "out:retry", &blocked).unwrap_err();
    assert_eq!(err.code, ErrorCode::UnknownReference);
    assert!(!rt.is_outcome_confirmed("job:retry:1"));
    assert_eq!(rt.queue_depth(), 0);

    assert!(rt.deliver_outcome("host:nav", "out:retry", &blocked).unwrap(), "the retry is applied, not taken for a duplicate");
    assert!(rt.is_outcome_confirmed("job:retry:1"));
    assert_eq!(rt.confirmed_outcomes().len(), 1);
    assert_eq!(rt.queue_depth(), 1, "the unexpected outcome queues the reevaluation");
    assert!(!rt.deliver_outcome("host:nav", "out:retry", &blocked).unwrap(), "a third delivery is the duplicate");
    assert_eq!(rt.queue_depth(), 1);
    let reeval = rt.step_scheduler(2, 1, &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert_eq!(reeval[0].proposal.get("action").and_then(Value::as_str), Some("take_detour"));
}
