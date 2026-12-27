//! Notices if a rule does not fit the chain.
//!
//! Prism knows how Ethereum calculates the hashes of a block, but not every chain does it like
//! this, and a hard fork can change it. Without this module, every answer would be requested from
//! several providers on such a chain, and nothing would be cached. So a rule is suspended
//!
//! - if two providers agree on content that does not fit, for three blocks, or
//! - if no answer has fitted for ten blocks, no matter who sent them.
//!
//! A single answer that fits ends this. Content that is wrong, because another one matches the same
//! hash, does not count.
//!
//! This only decides whether further providers are asked. A provider that lies on purpose can
//! prevent that a rule is suspended, or end it with an answer that fits, which costs calls. As long
//! as another provider answers correctly, it cannot suspend a rule that the others need. It can
//! suspend the one for a form of the data that nobody else has, for example headers without the
//! newest field. This helps it as little as an unknown field, which is not checked either.

use super::{rules::Rule, Check};
use alloy_primitives::B256;
use parking_lot::Mutex;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

/// On how many blocks two providers have to agree.
const BLOCKS: usize = 3;

/// After how many blocks without any match a rule is suspended although nobody agrees.
const BLOCKS_WITHOUT_MATCH: usize = 10;

/// How many blocks are remembered for a rule.
const MAX_REMEMBERED: usize = 32;

/// Content that does not fit a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Difference {
    pub(super) check: Check,
    /// Hash of the block or transaction.
    pub(super) subject: B256,
    pub(super) expected: B256,
    pub(super) found: B256,
}

/// A difference and who returned it.
struct Doubt {
    difference: Difference,
    upstream: Arc<str>,
    /// Whether another provider returned the same
    is_shared: bool,
}

#[derive(Default)]
struct RuleState {
    doubts: VecDeque<Doubt>,
    is_suspended: bool,
}

impl RuleState {
    /// Finds out if the rule is suspended. Returns `true` if it was not before.
    fn update(&mut self) -> bool {
        let count = |is_counted: fn(&Doubt) -> bool| {
            let doubts = self.doubts.iter().filter(|doubt| is_counted(doubt));
            doubts.map(|doubt| doubt.difference.subject).collect::<HashSet<_>>().len()
        };
        let was_suspended = self.is_suspended;
        self.is_suspended =
            count(|doubt| doubt.is_shared) >= BLOCKS || count(|_| true) >= BLOCKS_WITHOUT_MATCH;
        self.is_suspended && !was_suspended
    }
}

/// The rules that did not fit, by chain ID and the part of the answer. A rule can fit one part and
/// not another one.
#[derive(Default)]
pub(super) struct Doubts {
    rules: Mutex<HashMap<(u64, Check, Rule), RuleState>>,
}

impl Doubts {
    /// Forgets all doubts, because the rule fits an answer.
    pub(super) fn clear(&self, chain_id: u64, check: Check, rule: Rule) {
        self.rules.lock().remove(&(chain_id, check, rule));
    }

    pub(super) fn is_suspended(&self, chain_id: u64, check: Check, rule: Rule) -> bool {
        self.rules
            .lock()
            .get(&(chain_id, check, rule))
            .is_some_and(|state| state.is_suspended)
    }

    /// Remembers a difference. Returns `true` if this suspends the rule.
    pub(super) fn add(
        &self,
        chain_id: u64,
        rule: Rule,
        difference: Difference,
        upstream: &Arc<str>,
    ) -> bool {
        let mut rules = self.rules.lock();
        let state = rules.entry((chain_id, difference.check, rule)).or_default();
        let known = state.doubts.iter_mut().find(|doubt| doubt.difference == difference);
        if let Some(doubt) = known {
            doubt.is_shared |= doubt.upstream != *upstream;
        } else {
            if state.doubts.len() == MAX_REMEMBERED {
                state.doubts.pop_front();
            }
            let upstream = Arc::clone(upstream);
            state.doubts.push_back(Doubt { difference, upstream, is_shared: false });
        }
        state.update()
    }

    /// Forgets the doubts about a part of this block or about this transaction, because another
    /// content matches its hash.
    pub(super) fn forget(&self, chain_id: u64, check: Check, subject: B256) {
        self.retain(|other_chain, doubt| {
            let Difference { check: other_check, subject: other_subject, .. } = doubt.difference;
            (other_chain, other_check, other_subject) != (chain_id, check, subject)
        });
    }

    /// Forgets the doubts because of a provider that was removed or replaced. The same server can
    /// come back with another name, and must not agree with itself.
    pub(super) fn forget_upstream(&self, name: &str) {
        self.retain(|_, doubt| *doubt.upstream != *name);
    }

    fn retain(&self, is_kept: impl Fn(u64, &Doubt) -> bool) {
        self.rules.lock().retain(|(chain_id, _, _), state| {
            let count = state.doubts.len();
            state.doubts.retain(|doubt| is_kept(*chain_id, doubt));
            if state.doubts.len() < count {
                state.update();
            }
            !state.doubts.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: Rule = Rule::Position;

    fn difference(subject: u8, found: u8) -> Difference {
        let expected = B256::ZERO;
        Difference {
            check: Check::Receipts,
            subject: B256::repeat_byte(subject),
            expected,
            found: B256::repeat_byte(found),
        }
    }

    #[test]
    fn test_two_providers_have_to_agree_on_three_blocks() {
        let (a, b): (Arc<str>, Arc<str>) = ("a".into(), "b".into());
        let doubts = Doubts::default();
        for block in 1..=3 {
            assert!(!doubts.is_suspended(1, Check::Receipts, RULE));
            assert!(!doubts.add(1, RULE, difference(block, 7), &a));
            assert!(!doubts.add(1, RULE, difference(block, 7), &a));
            assert_eq!(doubts.add(1, RULE, difference(block, 7), &b), block == 3);
        }
        assert!(doubts.is_suspended(1, Check::Receipts, RULE));
        assert!(!doubts.is_suspended(2, Check::Receipts, RULE));
        // It is only reported once
        assert!(!doubts.add(1, RULE, difference(4, 7), &b));

        doubts.clear(1, Check::Receipts, RULE);
        assert!(!doubts.is_suspended(1, Check::Receipts, RULE));
        assert!(!doubts.add(1, RULE, difference(4, 7), &a));
        assert!(!doubts.add(1, RULE, difference(4, 7), &b));
        assert!(!doubts.is_suspended(1, Check::Receipts, RULE));
    }

    #[test]
    fn test_providers_that_do_not_agree_need_more_blocks() {
        let (a, b): (Arc<str>, Arc<str>) = ("a".into(), "b".into());
        let doubts = Doubts::default();
        for block in 1..=10 {
            let is_suspended = doubts.add(1, RULE, difference(block, 7), &a);
            assert_eq!(is_suspended, block == 10);
            assert!(!doubts.add(1, RULE, difference(block, 8), &b), "other content");
        }
        doubts.clear(1, Check::Receipts, RULE);
        for found in 0..100 {
            assert!(!doubts.add(1, RULE, difference(1, found), &a));
            assert!(!doubts.add(1, RULE, difference(1, found), &b), "only one block");
        }
    }

    #[test]
    fn test_a_provider_with_a_new_name_does_not_agree_with_itself() {
        let (a, b): (Arc<str>, Arc<str>) = ("a".into(), "b".into());
        let doubts = Doubts::default();
        for block in 1..=5 {
            assert!(!doubts.add(1, RULE, difference(block, 7), &a));
        }
        doubts.forget_upstream("a");
        for block in 1..=5 {
            assert!(!doubts.add(1, RULE, difference(block, 7), &b));
        }
    }

    #[test]
    fn test_content_that_is_wrong_does_not_count() {
        let (a, b): (Arc<str>, Arc<str>) = ("a".into(), "b".into());
        let doubts = Doubts::default();
        for block in 1..=10 {
            assert!(!doubts.add(1, RULE, difference(block, 7), &a));
            assert!(!doubts.add(1, RULE, difference(block, 7), &b));
            // The header says nothing about the receipts
            doubts.forget(1, Check::Header, B256::repeat_byte(block));
            assert!(!doubts.is_suspended(1, Check::Receipts, RULE));
            doubts.forget(1, Check::Receipts, B256::repeat_byte(block));
        }
        assert!(!doubts.is_suspended(1, Check::Receipts, RULE));
    }
}
