//! Tests for RISE (OP Stack) deposit transactions in parallel vs sequential execution.

use std::{num::NonZeroUsize, sync::Arc, thread};

use alloy_primitives::{Address, B256, Bytes, TxKind, U160, U256, address};
use op_revm::{
    OpSpecId, OpTransaction,
    transaction::deposit::{DEPOSIT_TRANSACTION_TYPE, DepositTransactionParts},
};
use pevm::{
    Bytecodes, ChainState, EvmAccount, InMemoryStorage, Pevm,
    chain::{PevmChain, PevmRise},
};
use revm::{
    context::{BlockEnv, TxEnv},
    state::Bytecode,
};

pub mod common;

fn deposit_tx(caller: Address, to: Address, mint: u128, value: U256) -> OpTransaction<TxEnv> {
    OpTransaction {
        base: TxEnv {
            tx_type: DEPOSIT_TRANSACTION_TYPE,
            caller,
            gas_limit: common::RAW_TRANSFER_GAS_LIMIT,
            gas_price: 0,
            kind: TxKind::Call(to),
            value,
            nonce: 0,
            chain_id: None,
            ..TxEnv::default()
        },
        enveloped_tx: None,
        deposit: DepositTransactionParts::new(B256::ZERO, Some(mint), false),
    }
}

fn regular_tx(caller: Address, to: Address, nonce: u64, value: U256) -> OpTransaction<TxEnv> {
    OpTransaction {
        base: TxEnv {
            caller,
            nonce,
            gas_limit: common::RAW_TRANSFER_GAS_LIMIT,
            gas_price: 1,
            kind: TxKind::Call(to),
            value,
            chain_id: Some(PevmRise.id()),
            ..TxEnv::default()
        },
        // Non-empty enveloped bytes required by OpHandler for non-deposit transactions.
        enveloped_tx: Some(Bytes::from_static(&[0x00])),
        deposit: DepositTransactionParts::default(),
    }
}

fn execute_and_assert_match(
    storage: InMemoryStorage,
    block_env: BlockEnv,
    txs: Vec<OpTransaction<TxEnv>>,
) -> Vec<pevm::PevmTxExecutionResult> {
    let concurrency_level = thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    let seq = pevm::execute_revm_sequential(
        &PevmRise,
        &storage,
        OpSpecId::JOVIAN,
        block_env.clone(),
        txs.clone(),
    );
    let par = Pevm::default().execute_revm_parallel(
        &PevmRise,
        &storage,
        OpSpecId::JOVIAN,
        block_env,
        txs,
        concurrency_level,
    );
    assert!(seq.is_ok(), "sequential execution failed: {seq:?}");
    assert_eq!(seq, par);
    seq.unwrap()
}

/// Fresh accounts deposit 1,000 wei and transfer 1 wei to themselves.
#[test]
fn rise_deposits_independent() {
    let block_size = 1_000;
    let txs = (1..=block_size)
        .map(|i| {
            let addr = Address::from(U160::from(1_000 + i));
            deposit_tx(addr, addr, 1_000, U256::from(1))
        })
        .collect();

    let results = execute_and_assert_match(InMemoryStorage::default(), BlockEnv::default(), txs);
    assert!(results.iter().all(|r| r.receipt.status.coerce_status()));
}

/// One depositor sends repeated deposits to a single recipient.
#[test]
fn rise_deposits_same_sender() {
    let block_size = 1_000;
    let sender = Address::from(U160::from(1_001));
    let recipient = Address::from(U160::from(1_002));
    let txs = (0..block_size)
        .map(|_| deposit_tx(sender, recipient, 1_000, U256::from(1)))
        .collect();

    let results = execute_and_assert_match(InMemoryStorage::default(), BlockEnv::default(), txs);
    assert!(results.iter().all(|r| r.receipt.status.coerce_status()));
}

/// Deposits fund fresh accounts, which then spend those funds in regular transfers in the same block.
#[test]
fn rise_deposits_then_spend() {
    let num_accounts = 500;
    let mut txs = Vec::with_capacity(num_accounts * 2);
    let recipient = Address::from(U160::from(10_000));

    for i in 1..=num_accounts {
        let addr = Address::from(U160::from(1_000 + i));
        txs.push(deposit_tx(addr, addr, 100_000, U256::ZERO));
    }
    for i in 1..=num_accounts {
        let addr = Address::from(U160::from(1_000 + i));
        // After the deposit above, each fresh account has nonce = 1.
        txs.push(regular_tx(addr, recipient, 1, U256::from(1)));
    }

    let results = execute_and_assert_match(InMemoryStorage::default(), BlockEnv::default(), txs);
    assert!(results.iter().all(|r| r.receipt.status.coerce_status()));
}

/// Deposits interleaved with regular transfers from the same pre-funded senders.
#[test]
fn rise_deposits_interleaved_with_transfers() {
    let num_accounts = 200;
    let storage = InMemoryStorage::new(
        std::iter::once(0)
            .chain(1_001..=1_000 + num_accounts)
            .map(common::mock_account)
            .collect(),
        Default::default(),
        Default::default(),
    );
    let recipient = Address::from(U160::from(10_000));
    let mut txs = Vec::with_capacity(num_accounts * 4);

    for i in 1..=num_accounts {
        let addr = Address::from(U160::from(1_000 + i));
        // mock_account starts with nonce = 1.
        txs.push(regular_tx(addr, recipient, 1, U256::from(1)));
        txs.push(deposit_tx(addr, recipient, 50_000, U256::from(2)));
        // Deposit bumped nonce from 2 to 3.
        txs.push(regular_tx(addr, recipient, 3, U256::from(3)));
        txs.push(deposit_tx(addr, addr, 10_000, U256::ZERO));
    }

    let results = execute_and_assert_match(storage, BlockEnv::default(), txs);
    assert!(results.iter().all(|r| r.receipt.status.coerce_status()));
}

/// Deposit with mint > 0 and value == 0 to a fresh account (non-lazy path must still persist mint).
#[test]
fn rise_deposit_mint_zero_value() {
    let addr = address!("0x0000000000000000000000000000000000000123");
    let txs = vec![deposit_tx(addr, addr, 5_000, U256::ZERO)];
    let results = execute_and_assert_match(InMemoryStorage::default(), BlockEnv::default(), txs);
    assert!(results[0].receipt.status.coerce_status());
    assert_eq!(
        results[0]
            .state
            .get(&addr)
            .unwrap()
            .as_ref()
            .unwrap()
            .balance,
        U256::from(5_000)
    );
}

/// Halted deposit (e.g. INVALID opcode) must still persist mint and bump the caller's nonce,
/// matching `OpHandler`'s `catch_error` behavior.
#[test]
fn rise_deposit_halted_persists_mint_and_nonce() {
    let contract_addr = address!("0x0000000000000000000000000000000000000bad");
    let bytecode = Bytecode::new_raw(Bytes::from_static(&[0xfe])); // INVALID
    let code_hash = bytecode.hash_slow();

    let mut accounts = ChainState::default();
    accounts.insert(
        contract_addr,
        EvmAccount {
            balance: U256::ZERO,
            nonce: 1,
            code_hash: Some(code_hash),
            code: Some(bytecode.clone().into()),
            storage: Default::default(),
        },
    );
    let mut bytecodes = Bytecodes::default();
    bytecodes.insert(code_hash, bytecode.into());

    let storage = InMemoryStorage::new(accounts, Arc::new(bytecodes), Default::default());
    let sender = Address::from(U160::from(1_001));
    let recipient = Address::from(U160::from(1_002));

    let txs = vec![
        OpTransaction {
            base: TxEnv {
                tx_type: DEPOSIT_TRANSACTION_TYPE,
                caller: sender,
                gas_limit: 50_000,
                gas_price: 0,
                kind: TxKind::Call(contract_addr),
                value: U256::from(10),
                nonce: 0,
                chain_id: None,
                ..TxEnv::default()
            },
            enveloped_tx: None,
            deposit: DepositTransactionParts::new(B256::ZERO, Some(100_000), false),
        },
        // Follow-up regular transfer spends the minted funds using nonce = 1.
        regular_tx(sender, recipient, 1, U256::from(5)),
    ];

    let results = execute_and_assert_match(storage, BlockEnv::default(), txs);
    assert!(!results[0].receipt.status.coerce_status());
    assert!(results[1].receipt.status.coerce_status());
}

/// Deposit with value > balance + mint fails with `OutOfFunds` while persisting mint and nonce.
#[test]
fn rise_deposit_insufficient_value_persists_mint() {
    let sender = Address::from(U160::from(1_001));
    let recipient = Address::from(U160::from(1_002));
    let txs = vec![
        deposit_tx(sender, recipient, 100_000, U256::from(200_000)),
        regular_tx(sender, recipient, 1, U256::from(10)),
    ];

    let results = execute_and_assert_match(InMemoryStorage::default(), BlockEnv::default(), txs);
    assert!(!results[0].receipt.status.coerce_status());
    assert!(results[1].receipt.status.coerce_status());
}

/// Deposit from a contract address (EIP-3607 must be skipped for deposits, matching `OpHandler`).
#[test]
fn rise_deposit_from_contract_caller() {
    let caller_contract = address!("0x0000000000000000000000000000000000000c0d");
    let bytecode = Bytecode::new_raw(Bytes::from_static(&[0x00])); // STOP
    let code_hash = bytecode.hash_slow();

    let mut accounts = ChainState::default();
    accounts.insert(
        caller_contract,
        EvmAccount {
            balance: U256::ZERO,
            nonce: 1,
            code_hash: Some(code_hash),
            code: Some(bytecode.clone().into()),
            storage: Default::default(),
        },
    );
    let mut bytecodes = Bytecodes::default();
    bytecodes.insert(code_hash, bytecode.into());

    let storage = InMemoryStorage::new(accounts, Arc::new(bytecodes), Default::default());
    let recipient = Address::from(U160::from(1_002));
    let txs = vec![deposit_tx(
        caller_contract,
        recipient,
        5_000,
        U256::from(100),
    )];

    let results = execute_and_assert_match(storage, BlockEnv::default(), txs);
    assert!(results[0].receipt.status.coerce_status());
}

/// Deposit from the block beneficiary interleaved with regular transfers paying fees to it.
#[test]
fn rise_deposit_from_beneficiary() {
    let beneficiary = Address::ZERO;
    let sender = Address::from(U160::from(1_001));
    let recipient = Address::from(U160::from(1_002));

    let storage = InMemoryStorage::new(
        [0, 1_001].into_iter().map(common::mock_account).collect(),
        Default::default(),
        Default::default(),
    );
    let txs = vec![
        regular_tx(sender, recipient, 1, U256::from(10)),
        deposit_tx(beneficiary, recipient, 50_000, U256::from(20)),
        regular_tx(sender, recipient, 2, U256::from(10)),
        deposit_tx(beneficiary, recipient, 50_000, U256::from(20)),
    ];

    let results = execute_and_assert_match(storage, BlockEnv::default(), txs);
    assert!(results.iter().all(|r| r.receipt.status.coerce_status()));
}

/// Deposit with `TxKind::Create` followed by a regular transfer from the same sender.
#[test]
fn rise_deposit_contract_create() {
    let sender = Address::from(U160::from(1_001));
    let recipient = Address::from(U160::from(1_002));
    let txs = vec![
        OpTransaction {
            base: TxEnv {
                tx_type: DEPOSIT_TRANSACTION_TYPE,
                caller: sender,
                gas_limit: 100_000,
                gas_price: 0,
                kind: TxKind::Create,
                value: U256::ZERO,
                data: Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]), // PUSH0 PUSH0 RETURN
                nonce: 0,
                chain_id: None,
                ..TxEnv::default()
            },
            enveloped_tx: None,
            deposit: DepositTransactionParts::new(B256::ZERO, Some(100_000), false),
        },
        regular_tx(sender, recipient, 1, U256::from(10)),
    ];

    let results = execute_and_assert_match(InMemoryStorage::default(), BlockEnv::default(), txs);
    assert!(results.iter().all(|r| r.receipt.status.coerce_status()));
}

/// Deposit in a block with non-zero basefee (deposit `gas_price == 0` alongside regular EIP-1559/legacy tx).
#[test]
fn rise_deposits_with_nonzero_basefee() {
    let block_env = BlockEnv {
        basefee: 100_000,
        ..BlockEnv::default()
    };
    let sender = Address::from(U160::from(1_001));
    let recipient = Address::from(U160::from(1_002));
    let txs = vec![
        deposit_tx(sender, recipient, 10_000_000_000, U256::from(500)),
        OpTransaction {
            base: TxEnv {
                caller: sender,
                nonce: 1,
                gas_limit: common::RAW_TRANSFER_GAS_LIMIT,
                gas_price: 200_000,
                kind: TxKind::Call(recipient),
                value: U256::from(100),
                chain_id: Some(PevmRise.id()),
                ..TxEnv::default()
            },
            enveloped_tx: Some(Bytes::from_static(&[0x00])),
            deposit: DepositTransactionParts::default(),
        },
    ];

    let results = execute_and_assert_match(InMemoryStorage::default(), block_env, txs);
    assert!(results.iter().all(|r| r.receipt.status.coerce_status()));
}
