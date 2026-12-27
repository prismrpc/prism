use super::{
    test_data::{before_byzantium, hoodi, transactions, TestBlock},
    RequestedBlock::{Hash, Number, Tag},
    *,
};
use alloy_primitives::{keccak256, Address};
use serde_json::json;

const HOODI: u64 = 560_048;

fn hash(value: &Value) -> B256 {
    value.as_str().unwrap().parse().unwrap()
}

/// Asks a verifier in the name of a provider.
struct Provider<'a> {
    verifier: &'a Verifier,
    name: Arc<str>,
}

impl<'a> Provider<'a> {
    fn new(verifier: &'a Verifier, name: &str) -> Self {
        Self { verifier, name: name.into() }
    }

    fn check(&self, requested: Requested, result: &Value) -> Outcome {
        self.report(requested, result).outcome
    }

    fn report(&self, requested: Requested, result: &Value) -> Report {
        self.verifier.check(HOODI, &self.name, requested, result)
    }

    fn block(&self, block: &Value) -> Outcome {
        self.check(Requested::Block(Tag), block)
    }

    fn receipts(&self, receipts: &Value) -> Outcome {
        self.check(Requested::Receipts(Tag), receipts)
    }

    fn transaction(&self, transaction: &Value) -> Outcome {
        self.check(Requested::Transaction(hash(&transaction["hash"])), transaction)
    }

    /// Sends everything about this block, which has to be right.
    fn teach(&self, data: &TestBlock) {
        assert_eq!(content(&self.block(&data.block)), Some(Content::Block));
        assert_eq!(content(&self.receipts(&data.receipts)), Some(Content::Receipts));
    }
}

fn verified(outcome: &Outcome) -> Option<&Verified> {
    match outcome {
        Outcome::Verified(verified) => Some(verified),
        _ => None,
    }
}

fn content(outcome: &Outcome) -> Option<Content> {
    verified(outcome).map(|verified| verified.content)
}

fn mismatch(outcome: &Outcome) -> Option<(Check, &'static str)> {
    match outcome {
        Outcome::Mismatch(mismatch) => Some((mismatch.check, mismatch.what)),
        _ => None,
    }
}

fn part(report: &Report, check: Check) -> Option<PartOutcome> {
    report
        .parts
        .iter()
        .find(|(other, _)| *other == check)
        .map(|(_, outcome)| *outcome)
}

/// Returns a block and a verifier that has not seen anything.
fn setup() -> (Verifier, TestBlock) {
    let [data, _] = hoodi();
    (Verifier::default(), data)
}

/// Calculates the hash of a block again after a change, and changes it everywhere.
fn seal(data: &mut TestBlock) {
    let hash = json!(B256::from(block_hash(&data.block).unwrap()).to_string());
    let number = data.block["number"].clone();
    data.block["hash"] = hash.clone();
    let set = |item: &mut Value| {
        item["blockHash"] = hash.clone();
        item["blockNumber"] = number.clone();
    };
    data.block["transactions"].as_array_mut().unwrap().iter_mut().for_each(set);
    for receipt in data.receipts.as_array_mut().unwrap() {
        set(receipt);
        receipt["logs"].as_array_mut().unwrap().iter_mut().for_each(set);
    }
}

/// Changes the last digit of a hex string.
fn change(value: &mut Value) {
    let mut text = value.as_str().unwrap().to_string();
    let last = text.pop().unwrap();
    text.push(if last == '1' { '0' } else { '1' });
    *value = json!(text);
}

#[test]
fn test_real_blocks_match_their_hashes() {
    let verifier = Verifier::default();
    let provider = Provider::new(&verifier, "a");
    let [first, second] = hoodi();
    for data in [first, second, before_byzantium()] {
        provider.teach(&data);
        for transaction in data.block["transactions"].as_array().unwrap() {
            assert_eq!(content(&provider.transaction(transaction)), Some(Content::Transaction));
        }
    }
    for transaction in transactions() {
        assert_eq!(content(&provider.transaction(&transaction)), Some(Content::Transaction));
    }
}

#[test]
fn test_only_the_header_is_checked_without_the_transactions() {
    let (verifier, data) = setup();
    let provider = Provider::new(&verifier, "a");
    assert_eq!(content(&provider.block(&data.with_hashes())), Some(Content::Header));

    // The hashes can be compared once the transactions are known
    assert_eq!(content(&provider.block(&data.block)), Some(Content::Block));
    assert_eq!(content(&provider.block(&data.with_hashes())), Some(Content::Block));
    let mut block = data.with_hashes();
    block["transactions"].as_array_mut().unwrap().swap(0, 1);
    assert_eq!(mismatch(&provider.block(&block)).unwrap().0, Check::Transactions);
}

#[test]
fn test_one_change_in_a_block_is_found() {
    let transaction = |field: &str| format!("/transactions/3/{field}");
    for (field, check) in [
        ("/parentHash".to_string(), Check::Header),
        ("/miner".to_string(), Check::Header),
        ("/stateRoot".to_string(), Check::Header),
        ("/receiptsRoot".to_string(), Check::Header),
        ("/logsBloom".to_string(), Check::Header),
        ("/number".to_string(), Check::Header),
        ("/timestamp".to_string(), Check::Header),
        ("/gasUsed".to_string(), Check::Header),
        ("/requestsHash".to_string(), Check::Header),
        ("/hash".to_string(), Check::Header),
        (transaction("value"), Check::Transactions),
        (transaction("to"), Check::Transactions),
        (transaction("from"), Check::Transactions),
        (transaction("r"), Check::Transactions),
        (transaction("hash"), Check::Transactions),
        (transaction("blockHash"), Check::Transactions),
        (transaction("transactionIndex"), Check::Transactions),
    ] {
        let (verifier, data) = setup();
        let mut block = data.block.clone();
        change(block.pointer_mut(&field).unwrap());
        let outcome = Provider::new(&verifier, "b").block(&block);
        assert_eq!(mismatch(&outcome).map(|(check, _)| check), Some(check), "{field}");
        // The right block is still right
        assert_eq!(
            content(&Provider::new(&verifier, "b").block(&data.block)),
            Some(Content::Block)
        );
    }
}

#[test]
fn test_missing_or_moved_content_is_found() {
    let removed = |list: &mut Vec<Value>| drop(list.remove(2));
    let last_removed = |list: &mut Vec<Value>| drop(list.pop());
    let swapped = |list: &mut Vec<Value>| list.swap(1, 2);
    let none = |list: &mut Vec<Value>| list.clear();
    for change in [removed, last_removed, swapped, none] {
        let (verifier, data) = setup();
        let provider = Provider::new(&verifier, "b");

        let mut block = data.block.clone();
        change(block["transactions"].as_array_mut().unwrap());
        let expected = Some((Check::Transactions, "root of the transactions"));
        assert_eq!(mismatch(&provider.block(&block)), expected);

        assert!(content(&provider.block(&data.block)).is_some());
        let mut receipts = data.receipts.clone();
        change(receipts.as_array_mut().unwrap());
        let requested = Requested::Receipts(Hash(hash(&data.block["hash"])));
        let found = mismatch(&provider.check(requested, &receipts));
        assert_eq!(found.map(|(check, _)| check), Some(Check::Receipts));
    }
}

#[test]
fn test_one_change_in_receipts_is_found() {
    let root = (Check::Receipts, "root of the receipts");
    let position = (Check::Receipts, "position in the block");
    let transaction = (Check::ReceiptTransactions, "transaction of a receipt");
    for (field, expected) in [
        ("/7/status", root),
        ("/7/cumulativeGasUsed", root),
        ("/7/logsBloom", root),
        ("/7/logs/2/data", root),
        ("/7/logs/2/address", root),
        ("/7/logs/2/topics/0", root),
        ("/7/transactionIndex", position),
        ("/7/logs/2/blockHash", position),
        ("/7/logs/2/transactionIndex", position),
        ("/7/transactionHash", transaction),
        ("/7/logs/2/transactionHash", transaction),
        ("/7/from", transaction),
        ("/7/to", transaction),
    ] {
        let (verifier, data) = setup();
        let provider = Provider::new(&verifier, "a");
        assert_eq!(content(&provider.block(&data.block)), Some(Content::Block));
        let mut receipts = data.receipts.clone();
        change(receipts.pointer_mut(field).unwrap_or_else(|| panic!("{field}")));
        assert_eq!(mismatch(&provider.receipts(&receipts)), Some(expected), "{field}");
    }

    let (verifier, data) = setup();
    let provider = Provider::new(&verifier, "a");
    assert!(content(&provider.block(&data.block)).is_some());
    let mut receipts = data.receipts.clone();
    receipts[7]["logs"].as_array_mut().unwrap().remove(1);
    assert_eq!(mismatch(&provider.receipts(&receipts)), Some(root));
}

#[test]
fn test_address_of_a_new_contract() {
    let [_, data] = hoodi();
    let verifier = Verifier::default();
    let provider = Provider::new(&verifier, "a");
    provider.teach(&data);
    let created = &data.receipts[4]["contractAddress"];
    let (none, zero) = (Value::Null, json!(Address::ZERO.to_string()));
    let other = &data.receipts[4]["from"];
    for (index, address, is_right) in [
        (4, created, true),
        // Then it is not compared
        (4, &none, true),
        (4, other, false),
        // Nothing was created
        (5, &none, true),
        (5, &zero, true),
        (5, created, false),
    ] {
        let mut receipts = data.receipts.clone();
        receipts[index]["contractAddress"] = address.clone();
        let expected = (Check::ReceiptTransactions, "address of a new contract");
        let outcome = provider.receipts(&receipts);
        assert_eq!(mismatch(&outcome), (!is_right).then_some(expected), "{index} {address}");
    }
}

#[test]
fn test_one_change_in_a_transaction_is_found() {
    let (verifier, data) = setup();
    let provider = Provider::new(&verifier, "b");
    for field in ["value", "gas", "nonce", "s", "from", "hash"] {
        let original = &data.block["transactions"][3];
        let mut transaction = original.clone();
        change(&mut transaction[field]);
        let requested = Requested::Transaction(hash(&original["hash"]));
        let outcome = provider.check(requested, &transaction);
        assert_eq!(mismatch(&outcome).map(|(check, _)| check), Some(Check::Transaction), "{field}");
    }

    // The position can only be checked if the block is known
    let mut transaction = data.block["transactions"][3].clone();
    change(&mut transaction["transactionIndex"]);
    assert_eq!(content(&provider.transaction(&transaction)), Some(Content::Transaction));
    assert_eq!(content(&provider.block(&data.block)), Some(Content::Block));
    let expected = Some((Check::Transaction, "position in the block"));
    assert_eq!(mismatch(&provider.transaction(&transaction)), expected);
}

#[test]
fn test_another_block_than_the_requested_one_is_found() {
    let [older, newer] = hoodi();
    let verifier = Verifier::default();
    let provider = Provider::new(&verifier, "a");
    let number = u64::from_str_radix(&older.block["number"].as_str().unwrap()[2..], 16).unwrap();
    for (requested, what) in [
        (Hash(hash(&older.block["hash"])), "requested hash"),
        (Number(number), "requested block number"),
    ] {
        let block = Requested::Block(requested);
        assert!(content(&provider.check(block, &older.block)).is_some());
        let found = mismatch(&provider.check(block, &newer.block));
        assert_eq!(found, Some((Check::Header, what)));
        let receipts = Requested::Receipts(requested);
        assert!(content(&provider.check(receipts, &older.receipts)).is_some());
        let found = mismatch(&provider.check(receipts, &newer.receipts));
        assert_eq!(found, Some((Check::Receipts, what)));
    }
    let other = Requested::Transaction(hash(&older.block["transactions"][0]["hash"]));
    let found = mismatch(&provider.check(other, &older.block["transactions"][1]));
    assert_eq!(found, Some((Check::Transaction, "requested hash")));
}

#[test]
fn test_content_is_only_wrong_if_another_provider_had_other_content() {
    let (verifier, data) = setup();
    let (a, b) = (Provider::new(&verifier, "a"), Provider::new(&verifier, "b"));
    let mut changed = data.block.clone();
    changed["transactions"].as_array_mut().unwrap().pop();
    let is_wrong = |outcome: Outcome| match outcome {
        Outcome::Mismatch(mismatch) => mismatch.is_wrong,
        outcome => panic!("{outcome:?}"),
    };

    assert!(!is_wrong(a.block(&changed)));
    // One name can stand for several servers, so the same provider proves nothing
    assert!(content(&a.block(&data.block)).is_some());
    assert!(!is_wrong(a.block(&changed)));
    assert!(is_wrong(b.block(&changed)));
    // The hashes of the transactions cannot be compared without the block
    let verifier = Verifier::default();
    let (a, b) = (Provider::new(&verifier, "a"), Provider::new(&verifier, "b"));
    assert_eq!(content(&b.block(&data.with_hashes())), Some(Content::Header));
    assert!(!is_wrong(a.block(&changed)));
    assert!(content(&b.block(&data.block)).is_some());
    assert!(is_wrong(a.block(&changed)));
}

/// Two providers have the same content that does not fit, for several blocks.
#[test]
fn test_a_calculation_that_does_not_fit_the_chain_is_suspended() {
    let [data, _] = hoodi();
    let verifier = Verifier::default();
    let providers = ["a", "b"].map(|name| Provider::new(&verifier, name));
    let block = |number: u64, has_other_root: bool| {
        let mut data = data.clone();
        data.block["number"] = json!(format!("{number:#x}"));
        if has_other_root {
            change(&mut data.block["receiptsRoot"]);
        }
        seal(&mut data);
        data
    };
    for number in 1..=5 {
        let data = block(number, true);
        for (index, provider) in providers.iter().enumerate() {
            assert_eq!(content(&provider.block(&data.block)), Some(Content::Block));
            // The header says nothing about the receipts
            let report = provider.report(Requested::Receipts(Tag), &data.receipts);
            if number < 3 || (number == 3 && index == 0) {
                assert!(mismatch(&report.outcome).is_some(), "{number}");
            } else if number > 3 {
                assert_eq!(report.outcome, Outcome::Unchecked(Reason::Suspended), "{number}");
                assert_eq!(part(&report, Check::Receipts), Some(PartOutcome::Suspended));
            }
        }
    }

    // One answer that fits is enough to use the calculation again
    let [a, _] = &providers;
    a.teach(&block(6, false));
    let data = block(7, true);
    assert!(content(&a.block(&data.block)).is_some());
    assert!(mismatch(&a.receipts(&data.receipts)).is_some());
}

/// The networks of the OP Stack store something else in this field, and their lists are empty.
#[test]
fn test_withdrawals() {
    const OPTIMISM: u64 = 10;
    let [data, _] = hoodi();
    let expected = Some((Check::Withdrawals, "root of the withdrawals"));
    for (chain_id, is_known) in [(1, true), (HOODI, true), (100, true), (OPTIMISM, false)] {
        let verifier = Verifier::default();
        let check =
            |block: &Value| verifier.check(chain_id, &"a".into(), Requested::Block(Tag), block);
        let mut changed = data.block.clone();
        change(&mut changed["withdrawals"][3]["amount"]);
        assert_eq!(mismatch(&check(&changed).outcome), expected);
        let mut changed = data.block.clone();
        changed["withdrawals"].as_array_mut().unwrap().remove(0);
        assert_eq!(mismatch(&check(&changed).outcome), expected);

        let mut empty = data.block.clone();
        empty["withdrawals"] = json!([]);
        let report = check(&empty);
        if is_known {
            assert_eq!(mismatch(&report.outcome), expected, "{chain_id}");
        } else {
            assert_eq!(content(&report.outcome), Some(Content::Block));
            assert_eq!(part(&report, Check::Withdrawals), Some(PartOutcome::Differs));
            assert!(verified(&report.outcome).unwrap().not_compared.contains(&"withdrawals"));
        }
        // The header is known anyway, so the receipts can be checked
        let report =
            verifier.check(chain_id, &"a".into(), Requested::Receipts(Tag), &data.receipts);
        assert_eq!(content(&report.outcome), Some(Content::Receipts));

        let mut missing = data.block.clone();
        missing.as_object_mut().unwrap().remove("withdrawals");
        let report = check(&missing);
        assert_eq!(part(&report, Check::Withdrawals), Some(PartOutcome::Unchecked));
        assert!(verified(&report.outcome).unwrap().not_compared.contains(&"withdrawals"));

        let report = check(&data.block);
        assert_eq!(part(&report, Check::Withdrawals), Some(PartOutcome::Verified));
        assert!(!verified(&report.outcome).unwrap().not_compared.contains(&"withdrawals"));
    }
}

/// Client software can have the same data in another form. It does not match, but it is not wrong.
#[test]
fn test_another_form_of_the_data_is_not_wrong() {
    let old = before_byzantium();
    let verifier = Verifier::default();
    let (a, b) = (Provider::new(&verifier, "a"), Provider::new(&verifier, "b"));
    b.teach(&old);
    let mut with_status = old.receipts.clone();
    for receipt in with_status.as_array_mut().unwrap() {
        receipt.as_object_mut().unwrap().remove("root");
        receipt["status"] = json!("0x1");
    }
    let mut without_new_field = hoodi()[0].block.clone();
    without_new_field.as_object_mut().unwrap().remove("requestsHash");
    assert!(content(&b.block(&hoodi()[0].block)).is_some());
    for outcome in [a.receipts(&with_status), a.block(&without_new_field)] {
        let Outcome::Mismatch(mismatch) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(!mismatch.is_wrong);
    }
    let mut wrong = old.receipts.clone();
    change(&mut wrong[0]["root"]);
    assert!(matches!(a.receipts(&wrong), Outcome::Mismatch(Mismatch { is_wrong: true, .. })));
}

/// Most blocks have no new contract. That there is no address says nothing about how it is
/// calculated.
#[test]
fn test_nothing_is_no_match() {
    let [without_contract, with_contract] = hoodi();
    let verifier = Verifier::default();
    let provider = Provider::new(&verifier, "a");
    provider.teach(&with_contract);
    let mut seen = 0;
    for number in 1..=20 {
        let mut data = with_contract.clone();
        data.block["number"] = json!(format!("{number:#x}"));
        seal(&mut data);
        assert!(content(&provider.block(&data.block)).is_some());
        data.receipts[4]["contractAddress"] = data.receipts[4]["from"].clone();
        let outcome = provider.receipts(&data.receipts);
        seen += u32::from(mismatch(&outcome).is_some());

        let mut data = without_contract.clone();
        data.block["number"] = json!(format!("{number:#x}"));
        seal(&mut data);
        provider.teach(&data);
    }
    assert_eq!(seen, 10);
}

/// Blocks and receipts have a position, but only the one in the receipts does not fit.
#[test]
fn test_a_match_in_blocks_says_nothing_about_receipts() {
    let [data, _] = hoodi();
    let verifier = Verifier::default();
    let provider = Provider::new(&verifier, "a");
    let mut seen = 0;
    for number in 1..=20 {
        let mut data = data.clone();
        data.block["number"] = json!(format!("{number:#x}"));
        seal(&mut data);
        assert_eq!(content(&provider.block(&data.block)), Some(Content::Block));
        data.receipts[7]["transactionIndex"] = json!("0x1");
        seen += u32::from(mismatch(&provider.receipts(&data.receipts)).is_some());
    }
    assert_eq!(seen, 10);
}

#[test]
fn test_content_that_is_wrong_is_found_although_the_calculation_is_suspended() {
    let [data, _] = hoodi();
    let verifier = Verifier::default();
    let (a, b) = (Provider::new(&verifier, "a"), Provider::new(&verifier, "b"));
    a.teach(&data);
    let block = |number: u64| {
        let mut other = data.clone();
        other.block["number"] = json!(format!("{number:#x}"));
        change(&mut other.block["receiptsRoot"]);
        seal(&mut other);
        other
    };
    for number in 1..=4 {
        let other = block(number);
        assert!(content(&a.block(&other.block)).is_some());
        for provider in [&a, &b] {
            let _ = provider.receipts(&other.receipts);
        }
    }
    assert_eq!(b.receipts(&block(4).receipts), Outcome::Unchecked(Reason::Suspended));
    let mut wrong = data.receipts.clone();
    change(&mut wrong[7]["status"]);
    assert!(matches!(b.receipts(&wrong), Outcome::Mismatch(Mismatch { is_wrong: true, .. })));
}

/// The encoding does not contain the names of the fields. With a gap, one value could stand for
/// another field.
#[test]
fn test_optional_fields_of_a_header_cannot_be_exchanged() {
    let verifier = Verifier::default();
    let provider = Provider::new(&verifier, "a");
    let mut data = hoodi()[0].clone();
    let block = data.block.as_object_mut().unwrap();
    for field in [
        "withdrawalsRoot",
        "withdrawals",
        "blobGasUsed",
        "excessBlobGas",
        "parentBeaconBlockRoot",
        "requestsHash",
    ] {
        block.remove(field);
    }
    seal(&mut data);
    assert!(content(&provider.block(&data.block)).is_some());

    let mut exchanged = data.block.clone();
    exchanged["blobGasUsed"] = exchanged["baseFeePerGas"].take();
    assert_eq!(provider.block(&exchanged), Outcome::Unchecked(Reason::Unreadable));
    assert_eq!(block_hash(&exchanged), None);
}

#[test]
fn test_unknown_content_is_never_wrong() {
    // Also with a value that would be a mismatch otherwise
    let unknown = |outcome: Outcome, reason: Reason| {
        assert_eq!(outcome, Outcome::Unchecked(reason));
    };
    let (verifier, data) = setup();
    let provider = Provider::new(&verifier, "b");

    let mut block = data.block.clone();
    change(&mut block["gasUsed"]);
    block["fieldOfANewFork"] = json!("0x1");
    unknown(provider.block(&block), Reason::UnknownField);

    // Gnosis before the merge
    let mut block = data.block.clone();
    block.as_object_mut().unwrap().remove("mixHash");
    unknown(provider.block(&block), Reason::Unreadable);
    block["auraStep"] = json!("0x1");
    unknown(provider.block(&block), Reason::UnknownField);

    let mut block = data.block.clone();
    block["hash"] = Value::Null;
    unknown(provider.block(&block), Reason::Pending);

    // A new type, a deposit of the OP Stack, and a transaction that Polygon adds
    let transaction = &data.block["transactions"][3];
    let mut new_type = transaction.clone();
    new_type["type"] = json!("0x5");
    let mut deposit = transaction.clone();
    deposit["type"] = json!("0x7e");
    deposit["sourceHash"] = transaction["hash"].clone();
    let unsigned = ["0x0", "0x1", "0xffffffffffffffffffffffffffffffff"].map(|placeholder| {
        let mut unsigned = transaction.clone();
        unsigned["r"] = json!(placeholder);
        unsigned["s"] = json!(placeholder);
        unsigned
    });
    for changed in [new_type, deposit].into_iter().chain(unsigned) {
        unknown(provider.transaction(&changed), Reason::UnknownType);
        let mut block = data.block.clone();
        block["transactions"][3] = changed;
        assert_eq!(content(&provider.block(&block)), Some(Content::Header));
    }
    // The hash matches, but nobody can have signed this
    let mut invalid = transaction.clone();
    invalid["r"] = json!(format!("0x{}", "ff".repeat(32)));
    let Outcome::Mismatch(difference) = provider.transaction(&invalid) else {
        panic!("the change was not found");
    };
    invalid["hash"] = json!(difference.found.to_string());
    unknown(provider.transaction(&invalid), Reason::UnknownType);

    let mut new_field = transaction.clone();
    new_field["feeCurrency"] = json!("0x1");
    unknown(provider.transaction(&new_field), Reason::UnknownField);

    assert!(content(&provider.block(&data.block)).is_some());
    let mut receipts = data.receipts.clone();
    change(&mut receipts[7]["status"]);
    receipts[0]["type"] = json!("0x7e");
    receipts[0]["depositNonce"] = json!("0x1");
    unknown(provider.receipts(&receipts), Reason::UnknownType);
    receipts[0]["type"] = json!("0x2");
    unknown(provider.receipts(&receipts), Reason::UnknownField);

    // Polygon adds a receipt that is not part of the block
    let mut receipts = data.receipts.clone();
    let mut additional = receipts[0].clone();
    additional["from"] = json!(format!("0x{:040x}", 0));
    receipts.as_array_mut().unwrap().push(additional);
    unknown(provider.receipts(&receipts), Reason::UnknownType);
}

#[test]
fn test_receipts_need_a_checked_header() {
    let (verifier, data) = setup();
    let provider = Provider::new(&verifier, "b");
    assert_eq!(provider.receipts(&data.receipts), Outcome::Unchecked(Reason::UnknownBlock));

    // The hash of this header is wrong, so it does not help
    let mut block = data.block.clone();
    change(&mut block["receiptsRoot"]);
    assert!(mismatch(&provider.block(&block)).is_some());
    assert_eq!(provider.receipts(&data.receipts), Outcome::Unchecked(Reason::UnknownBlock));

    // It is enough without the transactions
    assert_eq!(content(&provider.block(&data.with_hashes())), Some(Content::Header));
    assert_eq!(content(&provider.receipts(&data.receipts)), Some(Content::ReceiptsRoot));
}

/// Some client software returns the status for blocks that do not contain it. This has its own
/// calculation, so it cannot suspend the one for newer blocks.
#[test]
fn test_status_before_byzantium() {
    let old = before_byzantium();
    let verifier = Verifier::default();
    let provider = Provider::new(&verifier, "a");
    provider.teach(&old);
    let mut with_status = old.receipts.clone();
    for receipt in with_status.as_array_mut().unwrap() {
        receipt.as_object_mut().unwrap().remove("root");
        receipt["status"] = json!("0x1");
    }
    let expected = Some((Check::Receipts, "root of the receipts"));
    assert_eq!(mismatch(&provider.receipts(&with_status)), expected);
    let rule = |receipts: &Value, is_before_london| Rule::ReceiptsRoot {
        types: std::iter::once(0).collect(),
        has_status: receipts[0].get("status").is_some(),
        is_before_london,
    };
    assert_ne!(rule(&with_status, true), rule(&with_status, false));
    assert_ne!(rule(&with_status, true), rule(&old.receipts, true));
}

/// No hash covers these fields. Client software fills them in different ways, also if it was the
/// same in an answer before.
#[test]
fn test_fields_without_a_hash_are_only_reported() {
    let (verifier, data) = setup();
    let provider = Provider::new(&verifier, "a");
    provider.teach(&hoodi()[1]);
    provider.teach(&data);
    let mut block = data.block.clone();
    for transaction in block["transactions"].as_array_mut().unwrap() {
        if transaction["maxFeePerGas"].is_string() {
            transaction["gasPrice"] = transaction["maxFeePerGas"].clone();
        }
    }
    let report = provider.report(Requested::Block(Tag), &block);
    assert_eq!(content(&report.outcome), Some(Content::Block));
    assert_eq!(part(&report, Check::Fields), Some(PartOutcome::Differs));

    for field in ["/7/logs/2/logIndex", "/7/gasUsed", "/7/effectiveGasPrice", "/0/blobGasUsed"] {
        let mut receipts = data.receipts.clone();
        change(receipts.pointer_mut(field).unwrap());
        let report = provider.report(Requested::Receipts(Tag), &receipts);
        assert_eq!(content(&report.outcome), Some(Content::Receipts), "{field}");
        assert_eq!(part(&report, Check::Fields), Some(PartOutcome::Differs), "{field}");
        assert_eq!(part(&report, Check::Receipts), Some(PartOutcome::Verified), "{field}");
    }
}

#[test]
fn test_the_result_says_what_was_compared() {
    let (verifier, data) = setup();
    let provider = Provider::new(&verifier, "a");
    let report = provider.report(Requested::Block(Tag), &data.with_hashes());
    assert_eq!(part(&report, Check::Header), Some(PartOutcome::Verified));
    assert_eq!(part(&report, Check::Transactions), Some(PartOutcome::Unchecked));

    // Without the transactions, nothing shows which ones the receipts belong to
    let report = provider.report(Requested::Receipts(Tag), &data.receipts);
    assert_eq!(content(&report.outcome), Some(Content::ReceiptsRoot));
    assert_eq!(part(&report, Check::Receipts), Some(PartOutcome::Verified));
    assert_eq!(part(&report, Check::ReceiptTransactions), Some(PartOutcome::Unchecked));

    let mut block = data.block.clone();
    block["l1BlockNumber"] = json!("0x1");
    block["transactions"][0].as_object_mut().unwrap().remove("blockHash");
    let report = provider.report(Requested::Block(Tag), &block);
    let expected = Verified {
        content: Content::Block,
        not_compared: vec!["blockHash", "l1BlockNumber", "size"],
        hash: hash(&data.block["hash"]),
    };
    assert_eq!(report.outcome, Outcome::Verified(expected));
    assert_eq!(part(&report, Check::Transactions), Some(PartOutcome::Unchecked));

    let report = provider.report(Requested::Receipts(Tag), &data.receipts);
    assert_eq!(content(&report.outcome), Some(Content::Receipts));
    let mut receipts = data.receipts.clone();
    receipts[7].as_object_mut().unwrap().remove("to");
    let report = provider.report(Requested::Receipts(Tag), &receipts);
    assert_eq!(part(&report, Check::ReceiptTransactions), Some(PartOutcome::Unchecked));
    assert!(verified(&report.outcome).unwrap().not_compared.contains(&"to"));
}

#[test]
fn test_remembered_transactions_are_limited() {
    let sender = Address::repeat_byte(1);
    let transaction = content::KnownTransaction::for_test(sender);
    let mut memory = TransactionMemory { blocks: LruCache::unbounded(), count: 0 };
    let hash = |number: usize| keccak256(number.to_string());
    let block: KnownTransactions = vec![transaction; KNOWN_TRANSACTIONS / 4].into();
    for number in 0..100 {
        memory.put(hash(number), Arc::clone(&block));
        assert!(memory.count <= KNOWN_TRANSACTIONS);
    }
    assert_eq!(memory.blocks.len(), 3);
    assert!(memory.blocks.contains(&hash(99)));
    memory.put(hash(99), Arc::clone(&block));
    assert_eq!(memory.blocks.len(), 3);

    let too_many: KnownTransactions = [&*block; 5].concat().into();
    memory.put(hash(100), too_many);
    assert!(!memory.blocks.contains(&hash(100)));
    assert_eq!(memory.blocks.len(), 3);
}

#[test]
fn test_large_answers_take_long() {
    let [data, _] = hoodi();
    assert!(!Verifier::takes_long(&data.with_hashes()));
    assert!(!Verifier::takes_long(&data.block["transactions"][0]));
    // The signatures take long
    let mut block = data.block.clone();
    block["transactions"].as_array_mut().unwrap().truncate(1);
    assert!(Verifier::takes_long(&block));
    let mut block = data.with_hashes();
    let withdrawal = block["withdrawals"][0].clone();
    block["withdrawals"] = vec![withdrawal; 1000].into();
    assert!(Verifier::takes_long(&block));
    let mut transaction = data.block["transactions"][0].clone();
    transaction["input"] = json!(format!("0x{}", "00".repeat(100_000)));
    assert!(Verifier::takes_long(&transaction));
}

#[test]
fn test_fields_that_are_null_count_as_missing() {
    let (verifier, data) = setup();
    let provider = Provider::new(&verifier, "b");
    let mut block = data.block.clone();
    block["fieldOfANewFork"] = Value::Null;
    block["blockAccessListHash"] = Value::Null;
    let mut transactions = block["transactions"].as_array_mut().unwrap().iter_mut();
    let oldest_type = transactions.find(|transaction| transaction["type"] == "0x0").unwrap();
    oldest_type["accessList"] = Value::Null;
    assert_eq!(content(&provider.block(&block)), Some(Content::Block));
}

#[test]
fn test_requests_that_can_be_checked() {
    let requested = |method: &str, params: Value| {
        Requested::by(&JsonRpcRequest::new(method, Some(params), json!(1)))
    };
    let hash = B256::repeat_byte(7);
    let text = json!(hash.to_string());
    for (block, expected) in [("latest", Tag), ("0x10", Number(16)), ("finalized", Tag)] {
        let found = requested("eth_getBlockByNumber", json!([block, true]));
        assert_eq!(found, Some(Requested::Block(expected)));
        for block in [json!(block), json!({"blockNumber": block})] {
            let found = requested("eth_getBlockReceipts", json!([block]));
            assert_eq!(found, Some(Requested::Receipts(expected)));
        }
    }
    let found = requested("eth_getBlockByHash", json!([text, false]));
    assert_eq!(found, Some(Requested::Block(Hash(hash))));
    for block in [text.clone(), json!({"blockHash": text})] {
        let found = requested("eth_getBlockReceipts", json!([block]));
        assert_eq!(found, Some(Requested::Receipts(Hash(hash))));
    }
    let found = requested("eth_getTransactionByHash", json!([text]));
    assert_eq!(found, Some(Requested::Transaction(hash)));
    let long_number = format!("0x{:064x}", 16);
    let found = requested("eth_getBlockByNumber", json!([long_number, false]));
    assert_eq!(found, Some(Requested::Block(Number(16))));

    for (method, params) in [
        ("eth_getBlockByNumber", json!(["pending", false])),
        ("eth_getBlockReceipts", json!(["pending"])),
        ("eth_getBlockByHash", json!(["0x1"])),
        ("eth_getBlockByHash", json!([])),
        ("eth_getTransactionReceipt", json!([text])),
        ("eth_getLogs", json!([{"blockHash": text}])),
        ("eth_call", json!([{}, "latest"])),
    ] {
        assert_eq!(requested(method, params), None, "{method}");
    }
}

/// The types that the blocks above do not have.
#[test]
fn test_lists_in_transactions_are_part_of_the_hash() {
    let [_, with_list, with_authorizations] = transactions();
    for (transaction, field) in [
        (with_list, "/accessList/0/address"),
        (with_authorizations, "/authorizationList/0/address"),
    ] {
        let verifier = Verifier::default();
        assert!(content(&Provider::new(&verifier, "a").transaction(&transaction)).is_some());
        let mut changed = transaction.clone();
        let Some(value) = changed.pointer_mut(field) else {
            panic!("{field} is missing in {transaction}");
        };
        change(value);
        let outcome = Provider::new(&verifier, "b").transaction(&changed);
        assert_eq!(mismatch(&outcome), Some((Check::Transaction, "hash of a transaction")));
    }
}
