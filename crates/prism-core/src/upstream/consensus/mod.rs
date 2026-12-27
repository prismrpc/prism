//! # Consensus Algorithm Overview
//!
//! The consensus engine validates critical RPC responses by querying multiple
//! upstreams and requiring agreement.
//!
//! ## Algorithm Steps
//!
//! 1. **Upstream Selection**: Filter out sitting-out upstreams, select N participants
//! 2. **Parallel Query**: Send request to all selected upstreams concurrently
//! 3. **Response Grouping**: Hash each response and group by hash
//! 4. **Quorum Check**: Select the group with at least `min_count` responses
//! 5. **Dispute Handling**: Without a quorum, `dispute_behavior` decides
//!
//! ## Failure Modes
//!
//! - **Low participation**: Falls back based on `LowParticipantsBehavior` config
//! - **Failed upstreams**: Ignored or an error, based on `FailureBehavior`
//! - **No quorum**: Error or the answer of the most trusted upstream, based on `DisputeBehavior`
//!
//! ## Cache
//!
//! What the cache answers for a method with consensus was agreed on by at least `min_count`
//! upstreams. [`ConsensusEngine::may_cache`] decides what is stored.
//!
//! ## Penalty System
//!
//! Upstreams that disagree with a quorum receive two complementary penalties:
//! 1. **Scoring penalty**: `record_error()` reduces upstream score for selection
//! 2. **Misbehavior tracking**: `record_disputes()` accumulates toward sit-out
//!
//! # Module Organization
//!
//! - [`caching`]: Which data may be cached (`CachedData`)
//! - [`config`]: Configuration types (`ConsensusConfig`, behavior enums)
//! - [`types`]: Result types (`ConsensusResult`, `ResponseGroup`, etc.)
//! - [`engine`][]: Orchestration (`ConsensusEngine` - main entry point)
//! - [`quorum`]: Core consensus algorithm (response grouping, preference sorting)
//! - [`validation`]: Response validation and result processing

pub mod caching;
pub mod config;
pub mod engine;
pub mod quorum;
pub mod types;
pub mod validation;

#[cfg(test)]
mod tests;

// Re-export all public types to maintain backwards compatibility
pub use caching::CachedData;
pub use config::{ConsensusConfig, DisputeBehavior, FailureBehavior, LowParticipantsBehavior};
pub use engine::ConsensusEngine;
pub use types::{ConsensusMetadata, ConsensusResult, ResponseGroup, ResponseType, SelectionMethod};
