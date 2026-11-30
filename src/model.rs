//! Hypothetical model contract and lightweight reference models (spec 15, 28.3, D-20, D-21).
//!
//! Branch operations (`fork`, `apply`, `sample`) never mutate live state or advance parent RNG streams.

use nexus::{ErrorCode, NexusError, Result, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCapabilities {
    pub branchable: bool,
    pub reversible: bool,
    pub stochastic: bool,
    pub hidden_information: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelDescriptor {
    pub id: String,
    pub version: String,
    pub capabilities: ModelCapabilities,
}

/// Deterministic branch-local RNG (SplitMix64) so hypothetical sampling never advances live RNG (D-21).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchRng {
    pub state: u64,
    pub draws: u64,
}

impl BranchRng {
    pub fn seeded(seed: u64, branch_tag: &str) -> Self {
        let mut h = Sha256::new();
        h.update(b"oracle.branch.rng.v1");
        h.update(seed.to_le_bytes());
        h.update(branch_tag.as_bytes());
        let d = h.finalize();
        BranchRng { state: u64::from_le_bytes(d[..8].try_into().unwrap()), draws: 0 }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.draws += 1;
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        let zone = u64::MAX - (u64::MAX % bound);
        loop {
            let x = self.next_u64();
            if x < zone {
                return x % bound;
            }
        }
    }
}

/// Hypothetical model interface for search and sampling algorithms (spec 15).
pub trait HypotheticalModel: Clone {
    type Action: Clone + Ord + std::fmt::Debug;

    fn describe_model(&self) -> ModelDescriptor;
    fn current_player(&self) -> usize;
    fn enumerate_actions(&self, limit: usize) -> Vec<Self::Action>;
    fn fork(&self, branch_tag: &str) -> Self;
    fn apply(&mut self, action: &Self::Action) -> Result<()>;
    fn undo(&mut self) -> Result<()> {
        Err(NexusError::new(ErrorCode::Unsupported, "undo not supported"))
    }
    /// Perspective-scoped observation: hidden state of other players must be concealed (D-10).
    fn observe(&self, player: usize) -> Value;
    /// Evaluation score from `perspective` player's point of view (fixed-point integer).
    fn evaluate(&self, perspective: usize) -> i64;
    fn is_terminal(&self) -> bool;
}

/// Reference lightweight two-player abstract card game with hidden hands and isolated branch RNG (spec 28.3).
/// Proves ORACLE operates independently of EDICT and enforces D-10, D-20, D-21.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardGameModel {
    pub hands: [Vec<i64>; 2],
    pub scores: [i64; 2],
    pub deck: Vec<i64>,
    pub turn: usize,
    pub table_card: Option<i64>,
    pub rng: BranchRng,
    history: Vec<(usize, i64, Option<i64>, [i64; 2])>,
}

impl CardGameModel {
    pub fn new(seed: u64, hand0: Vec<i64>, hand1: Vec<i64>, deck: Vec<i64>) -> Self {
        CardGameModel {
            hands: [hand0, hand1],
            scores: [0, 0],
            deck,
            turn: 0,
            table_card: None,
            rng: BranchRng::seeded(seed, "root"),
            history: Vec::new(),
        }
    }

    /// Samples a hypothetical opponent hand using this branch's isolated RNG without touching the parent (D-21).
    pub fn sample_hidden_draw(&mut self) -> Option<i64> {
        if self.deck.is_empty() {
            return None;
        }
        let idx = self.rng.below(self.deck.len() as u64) as usize;
        Some(self.deck.remove(idx))
    }
}

impl HypotheticalModel for CardGameModel {
    type Action = i64; // card value played from current player's hand

    fn describe_model(&self) -> ModelDescriptor {
        ModelDescriptor {
            id: "reference:abstract_card_game".into(),
            version: "1.0.0".into(),
            capabilities: ModelCapabilities {
                branchable: true,
                reversible: true,
                stochastic: true,
                hidden_information: true,
            },
        }
    }

    fn current_player(&self) -> usize {
        self.turn
    }

    fn enumerate_actions(&self, limit: usize) -> Vec<i64> {
        let mut unique: BTreeSet<i64> = self.hands[self.turn].iter().copied().collect();
        let mut out = Vec::new();
        while let Some(c) = unique.pop_first() {
            out.push(c);
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    fn fork(&self, branch_tag: &str) -> Self {
        let mut child = self.clone();
        // Branch gets an independent RNG stream derived from parent state + branch_tag (D-21).
        child.rng = BranchRng::seeded(self.rng.state ^ self.rng.draws, branch_tag);
        child
    }

    fn apply(&mut self, action: &i64) -> Result<()> {
        let pos = self.hands[self.turn]
            .iter()
            .position(|c| c == action)
            .ok_or_else(|| NexusError::new(ErrorCode::PreconditionFailed, format!("player {} does not hold card {action}", self.turn)))?;
        self.history.push((self.turn, *action, self.table_card, self.scores));
        let card = self.hands[self.turn].remove(pos);
        match self.table_card.take() {
            None => {
                self.table_card = Some(card);
            }
            Some(first) => {
                let prev = 1 - self.turn;
                if card > first {
                    self.scores[self.turn] += card + first;
                } else if first > card {
                    self.scores[prev] += card + first;
                }
            }
        }
        self.turn = 1 - self.turn;
        Ok(())
    }

    fn undo(&mut self) -> Result<()> {
        let (player, card, prev_table, prev_scores) = self
            .history
            .pop()
            .ok_or_else(|| NexusError::new(ErrorCode::InvalidTransition, "nothing to undo"))?;
        self.turn = player;
        self.hands[player].push(card);
        self.table_card = prev_table;
        self.scores = prev_scores;
        Ok(())
    }

    fn observe(&self, player: usize) -> Value {
        let mut m = BTreeMap::new();
        m.insert("player".to_string(), (player as i64).into());
        m.insert("my_hand".into(), Value::List(self.hands[player].iter().map(|c| Value::Int(*c)).collect()));
        // Opponent's cards are concealed — only count is visible (D-10).
        m.insert("opponent_hand_count".into(), (self.hands[1 - player].len() as i64).into());
        m.insert("scores".into(), Value::List(vec![self.scores[0].into(), self.scores[1].into()]));
        m.insert("table_card".into(), self.table_card.map_or(Value::Null, Value::Int));
        m.insert("turn".into(), (self.turn as i64).into());
        Value::Map(m)
    }

    fn evaluate(&self, perspective: usize) -> i64 {
        let me = self.scores[perspective];
        let opp = self.scores[1 - perspective];
        (me - opp) * 1000
    }

    fn is_terminal(&self) -> bool {
        self.hands[0].is_empty() && self.hands[1].is_empty()
    }
}
