//! Benchmarks for the check of blocks and receipts against their hashes, with a real block.

#![allow(clippy::unwrap_used)]

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use prism_core::verification::{Requested, RequestedBlock, Verifier};
use serde_json::Value;
use std::{hint::black_box, sync::Arc};

/// A block with 18 transactions and its receipts.
const DATA: &str = include_str!("../src/verification/test_data/hoodi-1712890.json");

const BLOCK: Requested = Requested::Block(RequestedBlock::Tag);
const RECEIPTS: Requested = Requested::Receipts(RequestedBlock::Tag);

fn bench_verification(c: &mut Criterion) {
    let data: Value = serde_json::from_str(DATA).unwrap();
    let (block, receipts) = (&data["block"], &data["receipts"]);
    let mut only_hashes = block.clone();
    for transaction in only_hashes["transactions"].as_array_mut().unwrap() {
        *transaction = transaction["hash"].take();
    }
    let upstream: Arc<str> = Arc::from("provider");
    let check = |verifier: &Verifier, requested: Requested, result: &Value| {
        verifier.check(1, &upstream, black_box(requested), black_box(result))
    };
    let mut group = c.benchmark_group("verification");

    group.bench_function("header", |b| {
        let verifier = Verifier::default();
        b.iter(|| check(&verifier, BLOCK, &only_hashes));
    });
    // Calculates the senders of all transactions
    group.bench_function("new_block", |b| {
        b.iter_batched(
            Verifier::default,
            |verifier| check(&verifier, BLOCK, block),
            BatchSize::SmallInput,
        );
    });
    group.bench_function("block_from_another_provider", |b| {
        let verifier = Verifier::default();
        let _ = check(&verifier, BLOCK, block);
        b.iter(|| check(&verifier, BLOCK, block));
    });
    group.bench_function("receipts", |b| {
        let verifier = Verifier::default();
        let _ = check(&verifier, BLOCK, block);
        b.iter(|| check(&verifier, RECEIPTS, receipts));
    });
    group.finish();
}

criterion_group!(benches, bench_verification);
criterion_main!(benches);
