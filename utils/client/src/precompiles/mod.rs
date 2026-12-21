//! [`PrecompileProvider`] for the zkVM: op-evm2's precompiles with SP1 cycle tracking.
//!
//! [MANTLE] On evm2, kona's executor takes an `OpPrecompilesFactory` instead of an EVM factory.
//! [`zkvm_op_precompiles`] returns exactly `op_evm2::op_precompiles(spec)` — the same addresses,
//! gas, input limits and implementations, which kona-executor requires of every factory — wrapped
//! only to print cycle-tracker markers around the accelerated precompiles. Acceleration itself
//! comes from the SP1-patched crates in the workspace `[patch.crates-io]` (sha2, sha3,
//! substrate-bn) and from [`CustomCrypto`], installed as evm2's crypto provider
//! (ecrecover, P-256, KZG).

use alloc::vec::Vec;
use alloy_primitives::Address;
use evm2::{
    evm::{
        precompile::{PrecompileOutput, PrecompileProvider},
        Evm, PrewarmSet,
    },
    interpreter::{GasTracker, Message},
    precompiles::{MovePrecompileError, PrecompileId},
    PrecompileError, Precompiles,
};
use op_evm2::{op_precompiles, OpEvmTypes, OpSpecId};

mod custom;
pub use custom::CustomCrypto;

/// Tracker names for accelerated precompiles.
/// These names are used in cycle-tracker-report events and must match
/// the keys expected by stats.rs and validity/src/types.rs.
pub mod cycle_tracker {
    /// Prefix for all precompile cycle tracker keys.
    pub const PREFIX: &str = "precompile-";

    /// Individual tracker names (without prefix).
    pub mod names {
        pub const BN_ADD: &str = "bn-add";
        pub const BN_MUL: &str = "bn-mul";
        pub const BN_PAIR: &str = "bn-pair";
        pub const EC_RECOVER: &str = "ec-recover";
        pub const P256_VERIFY: &str = "p256-verify";
        pub const KZG_EVAL: &str = "kzg-eval";
    }

    /// Full cycle tracker keys (with "precompile-" prefix).
    /// These match the keys in ExecutionReport.cycle_tracker.
    pub mod keys {
        pub const BN_ADD: &str = "precompile-bn-add";
        pub const BN_MUL: &str = "precompile-bn-mul";
        pub const BN_PAIR: &str = "precompile-bn-pair";
        pub const EC_RECOVER: &str = "precompile-ec-recover";
        pub const P256_VERIFY: &str = "precompile-p256-verify";
        pub const KZG_EVAL: &str = "precompile-kzg-eval";
    }
}

/// Get the cycle tracker name for a precompile by its ID.
/// Returns None if the precompile is not accelerated/tracked.
#[inline]
fn get_precompile_tracker_name(id: &PrecompileId) -> Option<&'static str> {
    match id {
        PrecompileId::Bn254Add => Some(cycle_tracker::names::BN_ADD),
        PrecompileId::Bn254Mul => Some(cycle_tracker::names::BN_MUL),
        PrecompileId::Bn254Pairing => Some(cycle_tracker::names::BN_PAIR),
        PrecompileId::EcRec => Some(cycle_tracker::names::EC_RECOVER),
        PrecompileId::P256Verify => Some(cycle_tracker::names::P256_VERIFY),
        PrecompileId::KzgPointEvaluation => Some(cycle_tracker::names::KZG_EVAL),
        _ => None,
    }
}

/// The precompiles of `spec` for the zkVM: [`op_precompiles`] with cycle tracking.
///
/// This is the `OpPrecompilesFactory` passed to kona's executor.
pub fn zkvm_op_precompiles(spec: OpSpecId) -> OpZkvmPrecompiles {
    OpZkvmPrecompiles::new(op_precompiles(spec))
}

/// op-evm2's precompiles, unchanged, with cycle-tracker markers around the tracked ones.
#[derive(Debug)]
pub struct OpZkvmPrecompiles {
    inner: Precompiles<OpEvmTypes>,
    /// Address of each tracked precompile and its tracker name. Rebuilt after
    /// [`PrecompileProvider::move_precompiles`], which can relocate them.
    tracked: Vec<(Address, &'static str)>,
}

impl OpZkvmPrecompiles {
    fn new(inner: Precompiles<OpEvmTypes>) -> Self {
        let mut this = Self { inner, tracked: Vec::new() };
        this.refresh_tracked();
        this
    }

    fn refresh_tracked(&mut self) {
        self.tracked = self
            .inner
            .precompile_ids()
            .into_iter()
            .filter_map(|(address, id)| Some((address, get_precompile_tracker_name(&id)?)))
            .collect();
    }

    #[inline]
    fn tracker_name(&self, address: &Address) -> Option<&'static str> {
        self.tracked.iter().find(|(a, _)| a == address).map(|(_, name)| *name)
    }
}

impl PrecompileProvider<OpEvmTypes> for OpZkvmPrecompiles {
    #[inline]
    fn addresses(&self) -> Vec<Address> {
        self.inner.addresses()
    }

    #[inline]
    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.inner.warm_addresses(warm)
    }

    #[inline]
    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        self.inner.precompile_ids()
    }

    #[inline]
    fn contains(&self, address: &Address) -> bool {
        self.inner.contains(address)
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        self.inner.move_precompiles(moves)?;
        self.refresh_tracked();
        Ok(())
    }

    #[inline]
    fn execute(
        &mut self,
        evm: &mut Evm<'_, OpEvmTypes>,
        message: &Message<OpEvmTypes>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        let name = self.tracker_name(&message.call_target);
        if let Some(name) = name {
            cycle_tracker_start(name);
        }
        let result = self.inner.execute(evm, message, gas);
        if let Some(name) = name {
            cycle_tracker_end(name);
        }
        result
    }
}

#[inline]
fn cycle_tracker_start(_name: &str) {
    #[cfg(target_os = "zkvm")]
    println!("cycle-tracker-report-start: {}{}", cycle_tracker::PREFIX, _name);
}

#[inline]
fn cycle_tracker_end(_name: &str) {
    #[cfg(target_os = "zkvm")]
    println!("cycle-tracker-report-end: {}{}", cycle_tracker::PREFIX, _name);
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    /// The factory is part of consensus: for every spec, the zkVM precompiles must be exactly
    /// op-evm2's set (same addresses and identifiers). This guards against `zkvm_op_precompiles`
    /// building its own set; execution is compared separately below.
    #[test]
    fn test_zkvm_precompiles_match_op_evm2_for_every_spec() {
        for spec in OpSpecId::ALL {
            let mut ours = zkvm_op_precompiles(spec).precompile_ids();
            let mut canonical = op_precompiles(spec).precompile_ids();
            ours.sort_by_key(|(a, _)| *a);
            canonical.sort_by_key(|(a, _)| *a);
            assert_eq!(ours, canonical, "{spec:?}");
            assert_eq!(
                zkvm_op_precompiles(spec).addresses().len(),
                op_precompiles(spec).addresses().len(),
                "{spec:?}"
            );
        }
    }

    /// Runs one call to `target` on op-evm2 with the precompiles built by `precompiles`, and
    /// reduces the result to what a block commits to: status, output and gas used.
    fn call_precompile<P: PrecompileProvider<OpEvmTypes>>(
        spec: OpSpecId,
        precompiles: impl FnOnce(OpSpecId) -> P,
        target: Address,
        input: &[u8],
        gas_limit: u64,
    ) -> alloc::string::String {
        use alloy_consensus::{transaction::Recovered, TxLegacy};
        use alloy_primitives::{Bytes, TxKind, U256};
        use evm2::{env::BlockEnv, evm::InMemoryDB, EvmFeatures};
        use op_evm2::{op_evm, OpTx, OpTypedTx, OpVersion};

        let mut version = OpVersion::new(spec, 5000);
        let features = &mut version.version_mut().features;
        for feature in [
            EvmFeatures::BALANCE_CHECK,
            EvmFeatures::FEE_CHARGE,
            EvmFeatures::NONCE_CHECK,
            EvmFeatures::BASE_FEE_CHECK,
            EvmFeatures::BLOCK_GAS_LIMIT_CHECK,
        ] {
            features.set(feature, false);
        }
        let block = BlockEnv::<OpEvmTypes> {
            gas_limit: U256::from(30_000_000u64),
            blob_basefee: U256::from(1),
            ..Default::default()
        };
        let mut db = InMemoryDB::default();
        let mut evm = op_evm(version, block, &mut db, precompiles);
        let tx = TxLegacy {
            to: TxKind::Call(target),
            gas_limit,
            input: Bytes::copy_from_slice(input),
            ..Default::default()
        };
        let tx = Recovered::new_unchecked(
            OpTx::new(OpTypedTx::Legacy(tx), Bytes::new()),
            Address::repeat_byte(0xca),
        );
        let outcome = match evm.transact(&tx) {
            Ok(executed) => {
                let result = executed.detach().result;
                format!(
                    "status={} stop={:?} gas_used={} output={}",
                    result.status,
                    result.stop,
                    result.tx_gas_used(),
                    result.output
                )
            }
            Err(error) => format!("error={error:?}"),
        };
        outcome
    }

    /// The wrapper only adds cycle-tracker markers: running any precompile through it must give
    /// the same status, output and gas as op-evm2's own precompiles, including failures and
    /// out-of-gas.
    #[test]
    fn test_zkvm_precompile_execution_matches_op_evm2() {
        let mut long = [0u8; 256];
        for (i, b) in long.iter_mut().enumerate() {
            *b = i as u8;
        }
        let inputs: [&[u8]; 4] = [&[], &long[..32], &long[..128], &long];
        let (mut succeeded, mut failed) = (0, 0);
        for spec in [OpSpecId::BEDROCK, OpSpecId::ARSIA] {
            for (address, id) in op_precompiles(spec).precompile_ids() {
                for input in inputs {
                    // Enough gas for every precompile on these inputs; and just above the
                    // transaction's intrinsic cost (40 per byte covers both the calldata cost and
                    // the EIP-7623 floor), which leaves too little for most precompiles.
                    let tight = 21_000 + 40 * input.len() as u64 + 50;
                    for gas_limit in [1_000_000, tight] {
                        let ours =
                            call_precompile(spec, zkvm_op_precompiles, address, input, gas_limit);
                        let canonical =
                            call_precompile(spec, op_precompiles, address, input, gas_limit);
                        assert_eq!(
                            ours,
                            canonical,
                            "{spec:?} {id:?} input len {} gas {gas_limit}",
                            input.len()
                        );
                        assert!(!ours.starts_with("error="), "transaction rejected: {ours}");
                        if ours.starts_with("status=true") {
                            succeeded += 1;
                        } else {
                            failed += 1;
                        }
                    }
                }
            }
        }
        // The comparison covers both successful calls and failing ones (bad input, out of gas).
        assert!(succeeded > 0 && failed > 0, "succeeded {succeeded}, failed {failed}");
    }

    /// Each accelerated precompile maps to its own tracker name: a swapped arm would still
    /// compile and run, but would misattribute cycles in the cost estimator and the proposer's
    /// per-precompile stats.
    #[test]
    fn test_precompile_tracker_names() {
        for (id, name) in [
            (PrecompileId::Bn254Add, cycle_tracker::names::BN_ADD),
            (PrecompileId::Bn254Mul, cycle_tracker::names::BN_MUL),
            (PrecompileId::Bn254Pairing, cycle_tracker::names::BN_PAIR),
            (PrecompileId::EcRec, cycle_tracker::names::EC_RECOVER),
            (PrecompileId::P256Verify, cycle_tracker::names::P256_VERIFY),
            (PrecompileId::KzgPointEvaluation, cycle_tracker::names::KZG_EVAL),
        ] {
            assert_eq!(get_precompile_tracker_name(&id), Some(name), "{id:?}");
        }
    }

    /// On Arsia every accelerated precompile is present, and its address carries its tracker
    /// name.
    #[test]
    fn test_tracked_precompiles_have_tracker_names() {
        let precompiles = zkvm_op_precompiles(OpSpecId::ARSIA);
        for (address, id) in precompiles.precompile_ids() {
            assert_eq!(precompiles.tracker_name(&address), get_precompile_tracker_name(&id));
        }
        for id in [
            PrecompileId::Bn254Add,
            PrecompileId::Bn254Mul,
            PrecompileId::Bn254Pairing,
            PrecompileId::EcRec,
            PrecompileId::P256Verify,
            PrecompileId::KzgPointEvaluation,
        ] {
            assert!(
                precompiles.precompile_ids().iter().any(|(_, i)| *i == id),
                "{id:?} missing on Arsia"
            );
        }
    }

    #[test]
    fn test_unknown_precompile_returns_none() {
        assert_eq!(get_precompile_tracker_name(&PrecompileId::Sha256), None);
        assert_eq!(get_precompile_tracker_name(&PrecompileId::Blake2F), None);
        let precompiles = zkvm_op_precompiles(OpSpecId::ARSIA);
        assert_eq!(precompiles.tracker_name(&Address::repeat_byte(0xab)), None);
    }

    #[test]
    fn test_moved_precompile_keeps_its_tracker_name() {
        let mut precompiles = zkvm_op_precompiles(OpSpecId::ARSIA);
        let (from, _) = precompiles
            .precompile_ids()
            .into_iter()
            .find(|(_, id)| *id == PrecompileId::EcRec)
            .unwrap();
        let to = Address::repeat_byte(0x42);
        precompiles.move_precompiles(&[(from, to)]).unwrap();
        assert_eq!(precompiles.tracker_name(&to), Some(cycle_tracker::names::EC_RECOVER));
        assert_eq!(precompiles.tracker_name(&from), None);
    }

    #[test]
    fn test_tracker_keys_match_expected_format() {
        let expected_keys = [
            cycle_tracker::keys::BN_ADD,
            cycle_tracker::keys::BN_MUL,
            cycle_tracker::keys::BN_PAIR,
            cycle_tracker::keys::EC_RECOVER,
            cycle_tracker::keys::P256_VERIFY,
            cycle_tracker::keys::KZG_EVAL,
        ];

        for key in &expected_keys {
            assert!(
                key.starts_with(cycle_tracker::PREFIX),
                "Key '{}' should start with '{}'",
                key,
                cycle_tracker::PREFIX
            );
            assert!(!key.contains(' '), "Key '{}' contains spaces", key);
            assert!(
                !key[cycle_tracker::PREFIX.len()..].contains('_'),
                "Key '{}' contains underscores (should use dashes)",
                key
            );
        }
    }

    #[test]
    fn test_names_and_keys_are_consistent() {
        assert_eq!(
            cycle_tracker::keys::BN_ADD,
            format!("{}{}", cycle_tracker::PREFIX, cycle_tracker::names::BN_ADD)
        );
        assert_eq!(
            cycle_tracker::keys::BN_MUL,
            format!("{}{}", cycle_tracker::PREFIX, cycle_tracker::names::BN_MUL)
        );
        assert_eq!(
            cycle_tracker::keys::BN_PAIR,
            format!("{}{}", cycle_tracker::PREFIX, cycle_tracker::names::BN_PAIR)
        );
        assert_eq!(
            cycle_tracker::keys::EC_RECOVER,
            format!("{}{}", cycle_tracker::PREFIX, cycle_tracker::names::EC_RECOVER)
        );
        assert_eq!(
            cycle_tracker::keys::P256_VERIFY,
            format!("{}{}", cycle_tracker::PREFIX, cycle_tracker::names::P256_VERIFY)
        );
        assert_eq!(
            cycle_tracker::keys::KZG_EVAL,
            format!("{}{}", cycle_tracker::PREFIX, cycle_tracker::names::KZG_EVAL)
        );
    }
}
