//! A world that is not EDICT, for tests that read through the NEXUS contract: facts with visibility
//! policies, a frontier that can move, and counters that show what was read and that nothing was drawn.

#![allow(dead_code)]

use nexus::provider::{cap, EventPage, ProjectionPage};
use nexus::{Cursor, ErrorCode, Event, EventFilter, Fact, Frontier, Observer, Provider, Result, Revision, ServiceDescriptor, SharedQuery, Tick, Value};
use std::cell::Cell;

/// One fact of the mock world and the visibility policy that guards it (`public`, or one an observer must hold).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleFact {
    pub fact: Fact,
    pub policy: String,
}

/// A small world behind the provider contract. Reads never mutate it: `query_at` serves the facts the
/// observer may read at the frontier asked for, or `StaleCursor` when that frontier is not the current one.
pub struct MockWorld {
    pub frontier: Frontier,
    pub facts: Vec<VisibleFact>,
    /// Queries served.
    pub queries: Cell<u64>,
    /// A stand-in for the world's own random stream: a count that must stay at zero.
    pub draws: Cell<u64>,
    /// The world's event log, served by `read_events`.
    pub events: Vec<Event>,
}

impl MockWorld {
    pub fn new(revision: &str, tick: Tick, facts: Vec<VisibleFact>) -> Self {
        MockWorld {
            frontier: Frontier { revision: Revision(revision.into()), cursor: tick as Cursor, tick },
            facts,
            queries: Cell::new(0),
            draws: Cell::new(0),
            events: Vec::new(),
        }
    }

    /// The world advances: its frontier moves to `revision` at `tick`.
    pub fn advance(&mut self, revision: &str, tick: Tick) {
        self.frontier = Frontier { revision: Revision(revision.into()), cursor: tick as Cursor, tick };
    }
}

impl Provider for MockWorld {
    fn describe(&self) -> ServiceDescriptor {
        let mut d = ServiceDescriptor::new("mock:world", "mock", "1.0.0");
        d.capabilities = [cap::STATE_QUERY, cap::HISTORY_READ].iter().map(|s| s.to_string()).collect();
        d
    }

    fn get_frontier(&self, _scope: &str) -> Result<Frontier> {
        Ok(self.frontier.clone())
    }

    fn query_at(&self, frontier: Option<&Frontier>, query: &Value, observer: &Observer) -> Result<ProjectionPage> {
        if let Some(f) = frontier {
            if *f != self.frontier {
                return Err(nexus::NexusError::new(
                    ErrorCode::StaleCursor,
                    format!("frontier asked for is not the current {}", self.frontier.revision.0),
                ));
            }
        }
        let Some(SharedQuery::Facts { subject, predicate }) = SharedQuery::try_from_value(query)? else {
            return Err(nexus::NexusError::new(ErrorCode::Unsupported, "the mock world answers facts queries only"));
        };
        self.queries.set(self.queries.get() + 1);
        let items = self
            .facts
            .iter()
            .filter(|vf| observer.may_read(&vf.policy))
            .filter(|vf| subject.as_ref().map_or(true, |s| vf.fact.subject == *s))
            .filter(|vf| predicate.as_ref().map_or(true, |p| vf.fact.predicate == *p))
            .map(|vf| vf.fact.to_value())
            .collect();
        Ok(ProjectionPage { frontier: self.frontier.clone(), items })
    }

    fn read_events(&self, _scope: &str, after: Cursor, _through: Option<Cursor>, _filter: &EventFilter, _observer: &Observer, limit: usize) -> Result<EventPage> {
        let events: Vec<Event> = self.events.iter().filter(|e| e.sequence > after).take(limit).cloned().collect();
        let next_cursor = events.last().map_or(after, |e| e.sequence);
        Ok(EventPage { events: events.into_iter().map(Into::into).collect(), next_cursor, frontier: self.frontier.clone() })
    }
}

/// A fact as the mock world holds it, committed at `tick` by `mock:world`.
pub fn fact(subject: &str, predicate: &str, value: i64, policy: &str, tick: Tick) -> VisibleFact {
    VisibleFact { fact: Fact::new(subject, predicate, Value::Int(value), tick, "r1", "mock:world"), policy: policy.into() }
}
