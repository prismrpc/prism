//! Answers requests for the state of an account with a proof.
//!
//! The answer to `eth_getBalance`, `eth_getTransactionCount`, `eth_getCode` and `eth_getStorageAt`
//! has no hash that could be checked. So the same values are requested with `eth_getProof`, and
//! compared with the state root of a block that the light client has proven.
//!
//! Without a proven block, or if no upstream offers proofs, the request is answered as usual.

use super::{extract_requested_block, smart::MAX_OTHERS, RoutingContext, SmartRouter};
use crate::{
    metrics::record_checked_request,
    types::{JsonRpcRequest, JsonRpcResponse},
    upstream::{endpoint::UpstreamEndpoint, errors::UpstreamError},
    utils::hex_buffer::format_hex_u64,
    verification::{
        proven::{BlockId, ProvenBlocks},
        state::{is_code_of, AccountProof, ProofError},
        Check,
    },
};
use alloy_primitives::{hex, Address, B256, U256};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::time::{timeout, Instant};
use tracing::debug;

/// How many upstreams are asked for a proof.
const MAX_ATTEMPTS: usize = 3;

/// How long all upstreams together may take for a proof.
const PROOF_TIMEOUT: Duration = Duration::from_secs(5);

/// With more slots than this, the check runs on another thread.
const MANY_SLOTS: usize = 50;

/// What the client wants to know about an account.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Wanted {
    Balance,
    Nonce,
    Code,
    Storage,
    /// The proof itself
    Proof,
}

/// A request for the state of an account.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StateRequest {
    wanted: Wanted,
    address: Address,
    slots: Vec<B256>,
}

/// The block that a request is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateBlock {
    Number(u64),
    Latest,
    Finalized,
}

/// Why an upstream did not prove the state.
enum NoProof {
    /// It failed or does not have the proof.
    Unavailable(UpstreamError),
    /// The values are not those of the block.
    Wrong(ProofError),
}

impl From<ProofError> for NoProof {
    fn from(error: ProofError) -> Self {
        match error {
            ProofError::Unreadable(reason) => {
                Self::Unavailable(UpstreamError::InvalidResponse(reason))
            }
            ProofError::Wrong(_) => Self::Wrong(error),
        }
    }
}

/// Reads a storage slot: a number, or a word with 32 bytes.
fn read_slot(value: &Value) -> Option<B256> {
    let digits = value.as_str()?.strip_prefix("0x")?;
    let is_valid =
        (1..=64).contains(&digits.len()) && digits.bytes().all(|digit| digit.is_ascii_hexdigit());
    is_valid.then(|| U256::from_str_radix(digits, 16).ok().map(B256::from))?
}

impl StateRequest {
    /// Returns `None` for other requests, and if the upstreams should explain what is wrong with
    /// the parameters.
    fn read(request: &JsonRpcRequest) -> Option<(Self, StateBlock)> {
        let params = request.params.as_ref()?.as_array()?;
        let (wanted, block) = match request.method.as_str() {
            "eth_getBalance" => (Wanted::Balance, 1),
            "eth_getTransactionCount" => (Wanted::Nonce, 1),
            "eth_getCode" => (Wanted::Code, 1),
            "eth_getStorageAt" => (Wanted::Storage, 2),
            "eth_getProof" => (Wanted::Proof, 2),
            _ => return None,
        };
        if params.len() != block + 1 {
            return None;
        }
        let address = params[0].as_str().filter(|text| text.starts_with("0x"))?.parse().ok()?;
        let slots = match wanted {
            Wanted::Storage => vec![read_slot(&params[1])?],
            Wanted::Proof => params[1].as_array()?.iter().map(read_slot).collect::<Option<_>>()?,
            _ => Vec::new(),
        };
        let block = match (extract_requested_block(request), params[block].as_str()) {
            (Some(number), _) => StateBlock::Number(number),
            // The client compares the proof with the block that it knows as the newest one, so
            // another one must not take its place
            _ if wanted == Wanted::Proof => return None,
            (None, Some("latest")) => StateBlock::Latest,
            (None, Some("finalized")) => StateBlock::Finalized,
            _ => return None,
        };
        Some((Self { wanted, address, slots }, block))
    }

    /// Returns the request for the proof at this block.
    fn proof_request(&self, block: u64) -> JsonRpcRequest {
        let params = json!([self.address, self.slots, format_hex_u64(block)]);
        JsonRpcRequest::new("eth_getProof", Some(params), json!(1))
    }

    /// Checks the proof, and returns the answer for the client. For the code of a contract, the
    /// proof only contains the hash.
    fn verify(
        &self,
        state_root: B256,
        answer: Value,
        code: Option<&Value>,
    ) -> Result<Value, ProofError> {
        let returned = (self.wanted == Wanted::Proof).then(|| answer.clone());
        let proof = AccountProof::read(answer)?;
        let account = proof.verify(state_root, self.address)?;
        let values = proof.verify_slots(&account, self.slots.iter().copied())?;
        Ok(match self.wanted {
            Wanted::Balance => json!(account.balance),
            Wanted::Nonce => json!(format_hex_u64(account.nonce)),
            Wanted::Storage => {
                json!(B256::from(values.first().copied().unwrap_or_default()))
            }
            Wanted::Code => {
                let unreadable = || ProofError::Unreadable("the code is not hex".into());
                let code = code.and_then(Value::as_str).ok_or_else(unreadable)?;
                let bytes = hex::decode(code).map_err(|_| unreadable())?;
                if !is_code_of(&account, &bytes) {
                    return Err(ProofError::Wrong("the code"));
                }
                json!(hex::encode_prefixed(bytes))
            }
            Wanted::Proof => {
                let returned = returned.unwrap_or_default();
                self.check_names(&returned)?;
                returned
            }
        })
    }

    /// Checks the address and the slots that the answer names. They are not needed for the check,
    /// but the client can rely on them.
    fn check_names(&self, answer: &Value) -> Result<(), ProofError> {
        let address = answer["address"].as_str().and_then(|text| text.parse().ok());
        if address != Some(self.address) {
            return Err(ProofError::Wrong("the address"));
        }
        let proofs = answer["storageProof"].as_array().map_or_default(Vec::as_slice);
        let keys = proofs.iter().map(|proof| read_slot(&proof["key"]));
        if keys.eq(self.slots.iter().copied().map(Some)) {
            Ok(())
        } else {
            Err(ProofError::Wrong("a storage slot"))
        }
    }
}

impl SmartRouter {
    /// Answers a request for the state of an account with values that are proven.
    ///
    /// Returns `None` if this is another request, or if there is no proof. Then the request has to
    /// be answered as usual.
    ///
    /// # Errors
    /// Returns [`UpstreamError::NoMatchingAnswer`] if an upstream has sent wrong values, and no
    /// other one has proven the right ones.
    pub(super) async fn proven_state(
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Option<Result<JsonRpcResponse, UpstreamError>> {
        let verifier = ctx.load_balancer.answer_checks().verifier();
        if !verifier.has_state_proofs() {
            return None;
        }
        let (state_request, block) = StateRequest::read(request)?;
        let result = match Self::proven_block(block, verifier.proven_blocks()) {
            Some(block) => Self::prove_state(request, state_request, block, ctx).await,
            None => Ok(None),
        };
        let outcome = match &result {
            Ok(Some(_)) => "checked",
            Ok(None) => "not_checked",
            Err(_) => "wrong",
        };
        record_checked_request(&request.method, outcome);
        result.transpose()
    }

    fn proven_block(block: StateBlock, proven: &ProvenBlocks) -> Option<BlockId> {
        match block {
            StateBlock::Latest => proven.newest(),
            StateBlock::Finalized => proven.finalized(),
            StateBlock::Number(number) => Some((number, proven.get(number)?.hash)),
        }
    }

    async fn prove_state(
        request: &JsonRpcRequest,
        state_request: StateRequest,
        (number, hash): BlockId,
        ctx: &RoutingContext,
    ) -> Result<Option<JsonRpcResponse>, UpstreamError> {
        let Some(state_root) = Self::state_root((number, hash), ctx).await else {
            return Ok(None);
        };
        let proof_request = state_request.proof_request(number);
        let mut candidates = ctx.get_capable_upstreams(&proof_request).await;
        let depth = ctx.chain_state.current_tip().saturating_sub(number);
        candidates.retain(|upstream| upstream.offers_proofs(depth));
        let state_request = Arc::new(state_request);
        let (mut wrong, start) = (Vec::<Arc<UpstreamEndpoint>>::new(), Instant::now());
        for _ in 0..MAX_ATTEMPTS {
            let left = PROOF_TIMEOUT.saturating_sub(start.elapsed());
            if left.is_zero() {
                break;
            }
            let Some(upstream) = Self::select_upstream(&candidates, ctx).await else {
                break;
            };
            candidates.retain(|candidate| !Arc::ptr_eq(candidate, &upstream));
            let proof =
                Self::request_proof(&upstream, &proof_request, &state_request, state_root, ctx);
            let name = &upstream.config().name;
            match timeout(left, proof).await {
                Ok(Ok(result)) => {
                    upstream.record_proven_state();
                    // It was possible, so the others are certainly wrong
                    for other in &wrong {
                        other.penalize_wrong(Check::State, number);
                    }
                    let mut response = JsonRpcResponse::success(result, Arc::clone(&request.id));
                    response.serving_upstream = Some(Arc::clone(name));
                    return Ok(Some(response));
                }
                Ok(Err(NoProof::Wrong(error))) => {
                    debug!(upstream = %name, block = number, %error, "the state is not proven");
                    upstream.record_wrong_state();
                    wrong.push(Arc::clone(&upstream));
                }
                Ok(Err(NoProof::Unavailable(error))) => {
                    debug!(upstream = %name, block = number, %error, "upstream has no proof");
                    if error.is_method_not_offered() {
                        upstream.pause_proofs();
                    } else if !error.is_rate_limit() {
                        upstream.limit_proofs(depth);
                    }
                }
                Err(_) => {
                    debug!(upstream = %name, block = number, "upstream is slow with a proof");
                    upstream.limit_proofs(depth);
                }
            }
        }
        if wrong.is_empty() {
            return Ok(None);
        }
        // If the block is not final, the upstreams may not have noticed a reorg
        let proven = ctx.load_balancer.answer_checks().verifier().proven_blocks();
        if proven.get(number).is_some_and(|proven| proven.is_final) {
            for other in &wrong {
                other.penalize_wrong(Check::State, number);
            }
        }
        Err(UpstreamError::NoMatchingAnswer(number))
    }

    /// Requests the proof from this upstream and checks it.
    async fn request_proof(
        upstream: &Arc<UpstreamEndpoint>,
        proof_request: &JsonRpcRequest,
        state_request: &Arc<StateRequest>,
        state_root: B256,
        ctx: &RoutingContext,
    ) -> Result<Value, NoProof> {
        let proof = Self::send_to_upstream(upstream, proof_request, ctx);
        let (proof, code) = if state_request.wanted == Wanted::Code {
            let block = proof_request.params.as_ref().map(|params| params[2].clone());
            let params = json!([state_request.address, block]);
            let code_request = JsonRpcRequest::new("eth_getCode", Some(params), json!(1));
            let code = Self::send_to_upstream(upstream, &code_request, ctx);
            let (proof, code) = tokio::try_join!(proof, code).map_err(NoProof::Unavailable)?;
            (proof, code.result)
        } else {
            (proof.await.map_err(NoProof::Unavailable)?, None)
        };
        let proof = proof.result.unwrap_or_default();
        if state_request.slots.len() <= MANY_SLOTS {
            return Ok(state_request.verify(state_root, proof, code.as_ref())?);
        }
        let state_request = Arc::clone(state_request);
        let check = tokio::task::spawn_blocking(move || {
            state_request.verify(state_root, proof, code.as_ref())
        });
        let result = check.await.map_err(|error| ProofError::Unreadable(error.to_string()))?;
        Ok(result?)
    }

    /// Returns the state root of a proven block. If it is not known yet, the block is requested.
    ///
    /// If its header cannot be read, for example because of an unknown field, other upstreams are
    /// asked. Otherwise one upstream could prevent every proof.
    async fn state_root((number, hash): BlockId, ctx: &RoutingContext) -> Option<B256> {
        let proven = ctx.load_balancer.answer_checks().verifier().proven_blocks();
        if let Some(state_root) = proven.state_root(&hash) {
            return Some(state_root);
        }
        let params = json!([format_hex_u64(number), false]);
        let request = JsonRpcRequest::new("eth_getBlockByNumber", Some(params), json!(1));
        let read = |header: &Value| -> Option<B256> {
            let is_proven = crate::verification::block_hash(header).map(B256::from) == Some(hash);
            header["stateRoot"].as_str().filter(|_| is_proven)?.parse().ok()
        };
        let mut asked = Vec::new();
        let mut answer = Self::route_with_failover(&request, ctx).await;
        for others in (0..=MAX_OTHERS).rev() {
            if let Ok(response) = answer {
                if let Some(state_root) = response.result.as_ref().and_then(read) {
                    proven.remember_state_root(hash, state_root);
                    return Some(state_root);
                }
                asked.extend(response.serving_upstream);
            }
            if others == 0 {
                break;
            }
            answer = Self::ask_next(&request, &mut asked, ctx).await?;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chain::ChainState,
        types::UpstreamConfig,
        upstream::{HedgeConfig, UpstreamManager, UpstreamManagerBuilder},
        verification::{
            state::tests::{address, slot, state, TestState},
            VerificationConfig,
        },
    };
    use mockito::{Server, ServerGuard};

    const NEWEST: BlockId = (100, B256::repeat_byte(100));
    const FINALIZED: BlockId = (90, B256::repeat_byte(90));

    fn read(method: &str, params: Value) -> Option<(StateRequest, StateBlock)> {
        StateRequest::read(&JsonRpcRequest::new(method, Some(params), json!(1)))
    }

    #[test]
    fn test_which_requests_are_answered_with_a_proof() {
        let account = json!(address(1));
        let of = |wanted, slots: &[B256]| StateRequest {
            wanted,
            address: address(1),
            slots: slots.to_vec(),
        };
        for (method, params, expected) in [
            (
                "eth_getBalance",
                json!([account, "latest"]),
                Some((of(Wanted::Balance, &[]), StateBlock::Latest)),
            ),
            (
                "eth_getTransactionCount",
                json!([account, "finalized"]),
                Some((of(Wanted::Nonce, &[]), StateBlock::Finalized)),
            ),
            (
                "eth_getCode",
                json!([account, {"blockNumber": "0x10"}]),
                Some((of(Wanted::Code, &[]), StateBlock::Number(16))),
            ),
            (
                "eth_getStorageAt",
                json!([account, "0x5", "0x10"]),
                Some((of(Wanted::Storage, &[slot(5)]), StateBlock::Number(16))),
            ),
            (
                "eth_getStorageAt",
                json!([account, slot(5), "0x10"]),
                Some((of(Wanted::Storage, &[slot(5)]), StateBlock::Number(16))),
            ),
            (
                "eth_getProof",
                json!([account, ["0x5", "0x1"], "0x10"]),
                Some((of(Wanted::Proof, &[slot(5), slot(1)]), StateBlock::Number(16))),
            ),
            ("eth_getProof", json!([account, [], "latest"]), None),
            ("eth_getTransactionCount", json!([account, "pending"]), None),
            ("eth_getBalance", json!([account, "safe"]), None),
            ("eth_getBalance", json!([account, {"blockHash": slot(1)}]), None),
            ("eth_getBalance", json!([account, slot(1)]), None),
            ("eth_getBalance", json!([account]), None),
            ("eth_getBalance", json!(["0x12", "latest"]), None),
            ("eth_getStorageAt", json!([account, "5", "latest"]), None),
            ("eth_getStorageAt", json!([account, "0x", "latest"]), None),
            ("eth_getStorageAt", json!([account, "0x+5", "latest"]), None),
            ("eth_call", json!([{"to": account}, "latest"]), None),
        ] {
            assert_eq!(read(method, params.clone()), expected, "{method} {params}");
        }
    }

    /// Answers like a provider that has this state in every block. `change` can falsify an answer.
    async fn provider(
        state: TestState,
        change: impl Fn(&str, &mut Value) + Send + Sync + 'static,
    ) -> ServerGuard {
        let mut server = Server::new_async().await;
        server
            .mock("POST", "/")
            .with_body_from_request(move |request| {
                let request: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                let params = &request["params"];
                let method = request["method"].as_str().unwrap();
                let mut answer = match method {
                    "eth_getProof" => {
                        let slots: Vec<B256> = serde_json::from_value(params[1].clone()).unwrap();
                        let address = serde_json::from_value(params[0].clone()).unwrap();
                        json!({"result": state.proof(address, &slots)})
                    }
                    "eth_getCode" if params[0] == json!(address(200)) => {
                        json!({"result": "0x6001"})
                    }
                    "eth_getCode" => json!({"result": "0x"}),
                    "eth_blockNumber" => json!({"result": "0x64"}),
                    // The answer without a proof
                    _ => json!({"result": "0xbad"}),
                };
                change(method, &mut answer);
                answer["jsonrpc"] = json!("2.0");
                answer["id"] = request["id"].clone();
                answer.to_string().into_bytes()
            })
            .create_async()
            .await;
        server
    }

    async fn honest() -> ServerGuard {
        provider(state(), |_, _| {}).await
    }

    fn manager(state_proofs: bool, providers: &[(&str, &ServerGuard)]) -> UpstreamManager {
        manager_with(Arc::default(), state_proofs, providers)
    }

    fn manager_with(
        chain_state: Arc<ChainState>,
        state_proofs: bool,
        providers: &[(&str, &ServerGuard)],
    ) -> UpstreamManager {
        let config = VerificationConfig { state_proofs, ..VerificationConfig::default() };
        let manager = UpstreamManagerBuilder::new()
            .chain_state(chain_state)
            .verification_config(config)
            // Tests count the requests, so a slow machine must not cause a hedged one
            .hedge_config(HedgeConfig { enabled: false, ..HedgeConfig::default() })
            .build()
            .unwrap();
        for (name, server) in providers {
            manager.add_upstream(UpstreamConfig {
                name: (*name).into(),
                url: server.url(),
                chain_id: 1,
                ..UpstreamConfig::default()
            });
        }
        let proven = manager.proven_blocks();
        proven.finalize(FINALIZED).unwrap();
        proven.replace_after_finalized(NEWEST, &[]).unwrap();
        for (_, hash) in [FINALIZED, NEWEST] {
            proven.remember_state_root(hash, state().root());
        }
        manager
    }

    async fn ask(
        manager: &UpstreamManager,
        method: &str,
        params: Value,
    ) -> Result<Value, UpstreamError> {
        let request = JsonRpcRequest::new(method, Some(params), json!(7));
        let response = manager.send_request_auto(&request).await?;
        assert_eq!(*response.id, json!(7));
        assert!(response.serving_upstream.is_some());
        Ok(response.result.unwrap())
    }

    #[tokio::test]
    async fn test_the_state_is_answered_from_the_proof() {
        let server = honest().await;
        let manager = manager(true, &[("node", &server)]);
        let word = |number: u64| json!(slot(number));
        for (method, params, expected) in [
            ("eth_getBalance", json!([address(3), "latest"]), json!("0x3eb")),
            ("eth_getBalance", json!([address(99), "latest"]), json!("0x0")),
            ("eth_getTransactionCount", json!([address(3), "0x5a"]), json!("0x3")),
            ("eth_getStorageAt", json!([address(200), "0x0", "finalized"]), word(7)),
            ("eth_getStorageAt", json!([address(200), "0x1", "latest"]), word(0)),
            ("eth_getCode", json!([address(200), "latest"]), json!("0x6001")),
            ("eth_getCode", json!([address(3), "latest"]), json!("0x")),
        ] {
            let answer = ask(&manager, method, params.clone()).await.unwrap();
            assert_eq!(answer, expected, "{method} {params}");
        }
        let proof = ask(&manager, "eth_getProof", json!([address(200), ["0x0"], "0x64"])).await;
        assert_eq!(proof.unwrap(), state().proof(address(200), &[slot(0)]));
    }

    #[tokio::test]
    async fn test_other_requests_are_answered_as_usual() {
        let server = honest().await;
        let with_proofs = manager(true, &[("node", &server)]);
        // Not proven yet, or not at all
        for block in ["0x65", "0x5f", "safe"] {
            let answer = ask(&with_proofs, "eth_getBalance", json!([address(3), block])).await;
            assert_eq!(answer.unwrap(), json!("0xbad"), "{block}");
        }
        // Only the finalized block is known, which is too old
        with_proofs.proven_blocks().forget_after_finalized();
        let answer = ask(&with_proofs, "eth_getBalance", json!([address(3), "latest"])).await;
        assert_eq!(answer.unwrap(), json!("0xbad"));

        let without_proofs = manager(false, &[("node", &server)]);
        let answer = ask(&without_proofs, "eth_getBalance", json!([address(3), "latest"])).await;
        assert_eq!(answer.unwrap(), json!("0xbad"));
    }

    #[tokio::test]
    async fn test_wrong_values_are_never_used() {
        let liar = provider(state(), |method, answer| {
            if method == "eth_getProof" {
                answer["result"]["balance"] = json!("0xffffff");
                answer["result"]["nonce"] = json!("0x1");
            }
        })
        .await;
        let alone = manager(true, &[("liar", &liar)]);
        for block in ["latest", "finalized"] {
            let answer = ask(&alone, "eth_getBalance", json!([address(3), block])).await;
            assert!(matches!(answer, Err(UpstreamError::NoMatchingAnswer(_))), "{answer:?}");
        }
        let (_, wrong_code) = (
            liar,
            provider(state(), |method, answer| {
                if method == "eth_getCode" {
                    answer["result"] = json!("0x6002");
                }
            })
            .await,
        );
        let alone = manager(true, &[("liar", &wrong_code)]);
        let answer = ask(&alone, "eth_getCode", json!([address(200), "latest"])).await;
        assert!(matches!(answer, Err(UpstreamError::NoMatchingAnswer(_))), "{answer:?}");
    }

    #[tokio::test]
    async fn test_another_provider_proves_the_right_value() {
        let liar = provider(state(), |method, answer| {
            if method == "eth_getProof" {
                answer["result"]["balance"] = json!("0xffffff");
            }
        })
        .await;
        let no_proofs = provider(state(), |method, answer| {
            if method == "eth_getProof" {
                *answer = json!({"error": {"code": -32601, "message": "method not found"}});
            }
        })
        .await;
        let honest = honest().await;
        let manager =
            manager(true, &[("liar", &liar), ("no proofs", &no_proofs), ("honest", &honest)]);
        for _ in 0..10 {
            let answer = ask(&manager, "eth_getBalance", json!([address(3), "latest"])).await;
            assert_eq!(answer.unwrap(), json!("0x3eb"));
        }
        let upstreams = manager.get_all_upstreams();
        for upstream in upstreams.iter() {
            // Only asked once, because after that it comes last
            let is_liar = *upstream.config().name == *"liar";
            assert_eq!(upstream.should_be_avoided(), is_liar);
        }
    }

    #[tokio::test]
    async fn test_a_provider_without_proofs_is_asked_as_usual() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let asked = Arc::clone(&count);
        let server = provider(state(), move |method, answer| {
            if method == "eth_getProof" {
                asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                *answer = json!({"error": {"code": -32601, "message": "method not found"}});
            }
        })
        .await;
        let manager = manager(true, &[("node", &server)]);
        for _ in 0..3 {
            let answer = ask(&manager, "eth_getBalance", json!([address(3), "latest"])).await;
            assert_eq!(answer.unwrap(), json!("0xbad"));
        }
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_old_blocks_are_not_requested_again_from_a_provider_without_their_state() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let asked = Arc::clone(&count);
        let server = provider(state(), move |method, answer| {
            if method == "eth_getProof" {
                asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                *answer = json!({"error": {"code": -32000, "message": "missing trie node"}});
            }
        })
        .await;
        let requests = || count.swap(0, std::sync::atomic::Ordering::Relaxed);
        // The proven blocks are 90 and 100
        for (tip, expected) in [(300, 1), (120, 3)] {
            let chain_state = Arc::new(ChainState::new());
            let _ = chain_state.update_tip_simple(tip).await;
            let manager = manager_with(chain_state, true, &[("node", &server)]);
            for _ in 0..3 {
                let answer = ask(&manager, "eth_getBalance", json!([address(3), "0x5a"])).await;
                assert_eq!(answer.unwrap(), json!("0xbad"));
            }
            assert_eq!(requests(), expected, "{tip}");
        }
    }

    #[tokio::test]
    async fn test_an_unknown_field_does_not_prevent_a_proof() {
        let json = include_str!("../../verification/test_data/hoodi-1049850.json");
        let mut block = serde_json::from_str::<Value>(json).unwrap()["block"].take();
        block["number"] = json!("0x5f");
        block["stateRoot"] = json!(state().root());
        block["transactions"] = json!([]);
        block["transactionsRoot"] = json!(alloy_consensus::EMPTY_ROOT_HASH);
        let hash = B256::from(crate::verification::block_hash(&block).unwrap());
        block["hash"] = json!(hash);
        let with_block = |has_unknown_field: bool| {
            let mut block = block.clone();
            if has_unknown_field {
                block["unknown"] = json!("0x1");
            }
            provider(state(), move |method, answer| {
                if method == "eth_getBlockByNumber" {
                    answer["result"] = block.clone();
                }
            })
        };
        let (liar, honest) = (with_block(true).await, with_block(false).await);
        for _ in 0..5 {
            let manager = manager(true, &[("liar", &liar), ("honest", &honest)]);
            manager.proven_blocks().add_older(&[(95, hash)]);
            let answer = ask(&manager, "eth_getBalance", json!([address(3), "0x5f"])).await;
            assert_eq!(answer.unwrap(), json!("0x3eb"));
        }
    }
}
