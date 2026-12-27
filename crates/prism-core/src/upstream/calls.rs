//! Counts what Prism really sends to its upstreams.
//!
//! `rpc_requests_total` counts each finished request of a client once. Hedging, consensus and
//! retries can turn it into several calls, and Prism also sends calls that no client asked for.
//! Every attempt is counted here, so the numbers can be compared with those of the provider.

use crate::{metrics::record_upstream_call, types::counted_method};
use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Why a call is sent to an upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallReason {
    /// To answer a request of a client. Includes hedging, consensus and retries.
    Client,
    /// For Prism itself: health checks, checks of the block height, and new blocks that are loaded
    /// into the cache.
    Internal,
}

impl CallReason {
    /// Returns the value of the label `reason` in the metrics.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Internal => "internal",
        }
    }
}

/// Under which upstream, method and reason a call is counted.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    /// Name of the upstream in the configuration.
    upstream: &'a str,
    method: &'static str,
    reason: CallReason,
}

impl<'a> Call<'a> {
    /// Describes a call with a method that clients can use. Methods that Prism does not support are
    /// counted together, because the number of labels in the metrics has to stay small.
    #[must_use]
    pub fn new(upstream: &'a str, method: &str, reason: CallReason) -> Self {
        Self { upstream, method: counted_method(method), reason }
    }

    /// Describes a call of Prism itself. It can have a method that clients cannot use.
    #[must_use]
    pub fn internal(upstream: &'a str, method: &'static str) -> Self {
        Self { upstream, method, reason: CallReason::Internal }
    }

    /// Describes a batch, which is one call with several requests.
    #[must_use]
    pub fn batch(upstream: &'a str) -> Self {
        Self { upstream, method: "batch", reason: CallReason::Client }
    }
}

/// Number of calls since the start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallTotals {
    /// See [`CallReason::Client`].
    pub client: u64,
    /// See [`CallReason::Internal`].
    pub internal: u64,
}

impl CallTotals {
    /// Returns the number of all calls.
    #[must_use]
    pub fn total(self) -> u64 {
        self.client.saturating_add(self.internal)
    }
}

#[derive(Default)]
struct Counts {
    client: AtomicU64,
    internal: AtomicU64,
}

impl Counts {
    fn totals(&self) -> CallTotals {
        CallTotals {
            client: self.client.load(Ordering::Relaxed),
            internal: self.internal.load(Ordering::Relaxed),
        }
    }
}

/// Counts the calls to each upstream since the start, for Prometheus and the admin API.
///
/// The counts belong to the name of an upstream. They stay when it is changed or removed, like the
/// counters in Prometheus, because the calls were sent.
#[derive(Default)]
pub struct CallCounter {
    upstreams: DashMap<String, Counts>,
}

impl CallCounter {
    /// Counts one attempt to send a call.
    pub(super) fn record(&self, call: Call<'_>) {
        record_upstream_call(call.upstream, call.method, call.reason.as_str());

        let add = |counts: &Counts| {
            let count = match call.reason {
                CallReason::Client => &counts.client,
                CallReason::Internal => &counts.internal,
            };
            count.fetch_add(1, Ordering::Relaxed);
        };
        if let Some(counts) = self.upstreams.get(call.upstream) {
            add(&counts);
            return;
        }
        add(&self.upstreams.entry(call.upstream.to_string()).or_default());
    }

    /// Returns the calls to the upstream with this name.
    #[must_use]
    pub fn of_upstream(&self, name: &str) -> CallTotals {
        self.upstreams
            .get(name)
            .map_or_else(CallTotals::default, |counts| counts.totals())
    }

    /// Returns the calls to all upstreams, including those that were removed.
    #[must_use]
    pub fn all(&self) -> CallTotals {
        self.upstreams.iter().fold(CallTotals::default(), |sum, counts| {
            let CallTotals { client, internal } = counts.totals();
            CallTotals { client: sum.client + client, internal: sum.internal + internal }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_calls_are_counted_by_upstream_and_reason() {
        let calls = CallCounter::default();
        assert_eq!(calls.of_upstream("a"), CallTotals::default());

        calls.record(Call::new("a", "eth_call", CallReason::Client));
        calls.record(Call::batch("a"));
        calls.record(Call::internal("a", "eth_subscribe"));
        calls.record(Call::new("b", "eth_blockNumber", CallReason::Internal));

        assert_eq!(calls.of_upstream("a"), CallTotals { client: 2, internal: 1 });
        assert_eq!(calls.of_upstream("b"), CallTotals { client: 0, internal: 1 });
        assert_eq!(calls.all(), CallTotals { client: 2, internal: 2 });
        assert_eq!(calls.all().total(), 4);
    }

    #[test]
    fn test_unknown_methods_do_not_become_labels() {
        assert_eq!(Call::new("a", "eth_call", CallReason::Client).method, "eth_call");
        assert_eq!(Call::new("a", "custom_method", CallReason::Client).method, "unsupported");
    }
}
