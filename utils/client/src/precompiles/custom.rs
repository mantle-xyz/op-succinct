//! zkVM crypto provider for evm2's precompiles.
//!
//! [MANTLE] evm2 computes its precompiles through a process-wide [`Crypto`] provider
//! ([`evm2::install_crypto`]). Its defaults are not all accelerated in SP1:
//!
//! | operation | evm2 default | here |
//! |---|---|---|
//! | ecrecover (precompile and EIP-7702 authorities) | k256 0.14, no SP1 patch | k256 0.13 (SP1-patched) |
//! | P-256 verify | p256 0.14, no SP1 patch | p256 0.13 (SP1-patched) |
//! | KZG point evaluation | evm2's own | kzg-rs, as on the revm guest |
//! | sha256 / bn254 | sha2 0.11 / substrate-bn | default; accelerated by the workspace `[patch.crates-io]` |
//!
//! Each override must return exactly what evm2's default returns for every input: the
//! precompile set, gas and outputs are consensus (see `OpPrecompilesFactory` in kona-executor).
//! The bodies mirror evm2 1.0.0's `precompiles/secp256k1/k256.rs` and `precompiles/secp256r1.rs`,
//! which use the same RustCrypto APIs one major version later. The tests below compare both with
//! evm2's default provider on valid, malleable and malformed inputs. Which backend that default
//! is depends on the evm2 features enabled in the test build (feature unification can switch
//! ecrecover to libsecp256k1 and KZG to c-kzg); either way it is evm2's reference behaviour. The
//! tests run the SP1 patches' host fallback, not the zkVM syscalls.

use evm2::{Crypto, PrecompileHalt};
use kzg_rs::{Bytes32, Bytes48, KzgProof, KzgSettings};

/// zkVM crypto provider: SP1-accelerated ecrecover / P-256, and kzg-rs for KZG.
#[derive(Debug)]
pub struct CustomCrypto {
    kzg_settings: KzgSettings,
}

impl Default for CustomCrypto {
    fn default() -> Self {
        Self { kzg_settings: KzgSettings::load_trusted_setup_file().unwrap() }
    }
}

impl Crypto for CustomCrypto {
    fn verify_kzg_proof(
        &self,
        z: &[u8; 32],
        y: &[u8; 32],
        commitment: &[u8; 48],
        proof: &[u8; 48],
    ) -> Result<(), PrecompileHalt> {
        let z = Bytes32::from_slice(z).map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;
        let y = Bytes32::from_slice(y).map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;
        let commitment = Bytes48::from_slice(commitment)
            .map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;
        let proof =
            Bytes48::from_slice(proof).map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;

        // kzg-rs returns `Ok(false)` for a well-formed but INVALID proof; that must be
        // rejected, not discarded (GHSA-pq4w-5vv8-gxhr / #924). Only `Ok(true)` passes.
        match KzgProof::verify_kzg_proof(&commitment, &z, &y, &proof, &self.kzg_settings) {
            Ok(true) => Ok(()),
            Ok(false) | Err(_) => Err(PrecompileHalt::BlobVerifyKzgProofFailed),
        }
    }

    fn secp256k1_ecrecover(
        &self,
        sig: &[u8; 64],
        recid: u8,
        msg: &[u8; 32],
    ) -> Result<[u8; 32], PrecompileHalt> {
        ecrecover(sig, recid, msg).ok_or(PrecompileHalt::Secp256k1RecoverFailed)
    }

    fn secp256r1_verify_signature(&self, msg: &[u8; 32], sig: &[u8; 64], pk: &[u8; 64]) -> bool {
        p256_verify(msg, sig, pk).is_some()
    }
}

/// evm2 1.0.0 `precompiles/secp256k1/k256.rs::ecrecover` on k256 0.13: recover the signer and
/// return its address left-padded to 32 bytes.
fn ecrecover(sig: &[u8; 64], mut recid: u8, msg: &[u8; 32]) -> Option<[u8; 32]> {
    use alloy_primitives::keccak256;
    use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};

    let sig = Signature::from_slice(sig).ok()?;
    // Normalize to low-s and flip the recovery id when that changes the signature. k256 0.13's
    // `normalize_s` returns `Some` only when it changed something (0.14 returns the signature).
    let sig = match sig.normalize_s() {
        Some(normalized) => {
            recid ^= 1;
            normalized
        }
        None => sig,
    };
    let recid = RecoveryId::from_byte(recid)?;
    let key = VerifyingKey::recover_from_prehash(msg, &sig, recid).ok()?;
    let mut hash = keccak256(&key.to_encoded_point(false).as_bytes()[1..]);
    hash[..12].fill(0);
    Some(hash.0)
}

/// evm2 1.0.0 `precompiles/secp256r1.rs::verify_signature` (non-aws-lc branch) on p256 0.13.
fn p256_verify(msg: &[u8; 32], sig: &[u8; 64], pk: &[u8; 64]) -> Option<()> {
    use p256::{
        ecdsa::{signature::hazmat::PrehashVerifier, Signature, VerifyingKey},
        EncodedPoint,
    };

    let signature = Signature::from_slice(sig).ok()?;
    let point = EncodedPoint::from_untagged_bytes(pk.into());
    let public_key = VerifyingKey::from_encoded_point(&point).ok()?;
    public_key.verify_prehash(msg, &signature).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::hex_literal::hex;

    /// evm2's own implementations: a provider that overrides nothing.
    #[derive(Debug)]
    struct Evm2Default;
    impl Crypto for Evm2Default {}

    #[test]
    fn invalid_kzg_opening_is_rejected() {
        let commitment = hex!(
            "8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7"
        );
        let z = hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000");
        let mut y = hex!("1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9");
        let proof = hex!(
            "a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
        );

        // Keep the input well-formed, but make the claimed evaluation wrong.
        y[31] ^= 1;

        let crypto = CustomCrypto::default();
        let raw_result = KzgProof::verify_kzg_proof(
            &Bytes48::from_slice(&commitment).unwrap(),
            &Bytes32::from_slice(&z).unwrap(),
            &Bytes32::from_slice(&y).unwrap(),
            &Bytes48::from_slice(&proof).unwrap(),
            &crypto.kzg_settings,
        );
        assert!(matches!(raw_result, Ok(false)), "raw kzg-rs result: {raw_result:?}");

        assert!(matches!(
            crypto.verify_kzg_proof(&z, &y, &commitment, &proof),
            Err(PrecompileHalt::BlobVerifyKzgProofFailed)
        ));
        assert_eq!(
            crypto.verify_kzg_proof(&z, &y, &commitment, &proof),
            Evm2Default.verify_kzg_proof(&z, &y, &commitment, &proof)
        );
    }

    #[test]
    fn valid_kzg_opening_is_accepted() {
        let commitment = hex!(
            "8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7"
        );
        let z = hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000");
        let y = hex!("1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9");
        let proof = hex!(
            "a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
        );

        let crypto = CustomCrypto::default();
        assert_eq!(crypto.verify_kzg_proof(&z, &y, &commitment, &proof), Ok(()));
        assert_eq!(Evm2Default.verify_kzg_proof(&z, &y, &commitment, &proof), Ok(()));
    }

    /// Deterministic byte stream for the comparison loops below.
    fn fill(seed: u64, out: &mut [u8]) {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        for b in out.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
    }

    #[test]
    fn ecrecover_matches_evm2_default() {
        use k256::ecdsa::{Signature, SigningKey};

        let crypto = CustomCrypto::default();
        for i in 0..64u64 {
            let mut key = [0u8; 32];
            let mut msg = [0u8; 32];
            fill(i, &mut key);
            fill(i + 1000, &mut msg);
            key[0] &= 0x7f; // below the curve order
            key[31] |= 1; // nonzero
            let signing = SigningKey::from_bytes(&key.into()).unwrap();
            let (sig, rec) = signing.sign_prehash_recoverable(&msg).unwrap();
            let (r, s) = sig.split_bytes();
            let mut bytes = [0u8; 64];
            bytes[..32].copy_from_slice(&r);
            bytes[32..].copy_from_slice(&s);

            // Low-s as signed, both recovery ids.
            for recid in [rec.to_byte(), rec.to_byte() ^ 1] {
                assert_eq!(
                    crypto.secp256k1_ecrecover(&bytes, recid, &msg),
                    Evm2Default.secp256k1_ecrecover(&bytes, recid, &msg),
                    "case {i}, recid {recid}"
                );
            }

            // High-s (n - s): the precompile normalizes it and flips the recovery id.
            let high = Signature::from_scalars(sig.r(), -*sig.s()).unwrap();
            let (hr, hs) = high.split_bytes();
            let mut high_bytes = [0u8; 64];
            high_bytes[..32].copy_from_slice(&hr);
            high_bytes[32..].copy_from_slice(&hs);
            for recid in [0u8, 1] {
                assert_eq!(
                    crypto.secp256k1_ecrecover(&high_bytes, recid, &msg),
                    Evm2Default.secp256k1_ecrecover(&high_bytes, recid, &msg),
                    "high-s case {i}, recid {recid}"
                );
            }
        }

        // Malformed: zero r / s, r and s at or above the curve order, random bytes.
        let order = hex!("fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141");
        let mut malformed: alloc::vec::Vec<[u8; 64]> = alloc::vec![[0u8; 64], [0xff; 64]];
        let mut r_at_order = [1u8; 64];
        r_at_order[..32].copy_from_slice(&order);
        malformed.push(r_at_order);
        let mut s_at_order = [1u8; 64];
        s_at_order[32..].copy_from_slice(&order);
        malformed.push(s_at_order);
        for i in 0..32u64 {
            let mut b = [0u8; 64];
            fill(i + 5000, &mut b);
            malformed.push(b);
        }
        let msg = [7u8; 32];
        for (i, sig) in malformed.iter().enumerate() {
            for recid in [0u8, 1] {
                assert_eq!(
                    crypto.secp256k1_ecrecover(sig, recid, &msg),
                    Evm2Default.secp256k1_ecrecover(sig, recid, &msg),
                    "malformed case {i}, recid {recid}"
                );
            }
        }
    }

    #[test]
    fn p256_verify_matches_evm2_default() {
        use p256::ecdsa::{signature::hazmat::PrehashSigner, Signature, SigningKey};

        let crypto = CustomCrypto::default();
        for i in 0..64u64 {
            let mut key = [0u8; 32];
            let mut msg = [0u8; 32];
            fill(i + 2000, &mut key);
            fill(i + 3000, &mut msg);
            key[0] &= 0x7f;
            key[31] |= 1;
            let signing = SigningKey::from_bytes(&key.into()).unwrap();
            let sig: Signature = signing.sign_prehash(&msg).unwrap();
            let mut sig_bytes = [0u8; 64];
            sig_bytes.copy_from_slice(&sig.to_bytes());
            let point = signing.verifying_key().to_encoded_point(false);
            let mut pk = [0u8; 64];
            pk.copy_from_slice(&point.as_bytes()[1..]);

            // Valid, high-s (P-256 verify accepts both), wrong message, wrong key.
            let high = Signature::from_scalars(sig.r(), -*sig.s()).unwrap();
            let mut high_bytes = [0u8; 64];
            high_bytes.copy_from_slice(&high.to_bytes());
            let mut other_msg = msg;
            other_msg[0] ^= 1;
            let mut other_pk = pk;
            other_pk[63] ^= 1;

            for (label, m, s, k) in [
                ("valid", &msg, &sig_bytes, &pk),
                ("high-s", &msg, &high_bytes, &pk),
                ("wrong msg", &other_msg, &sig_bytes, &pk),
                ("off-curve key", &msg, &sig_bytes, &other_pk),
            ] {
                assert_eq!(
                    crypto.secp256r1_verify_signature(m, s, k),
                    Evm2Default.secp256r1_verify_signature(m, s, k),
                    "{label} case {i}"
                );
            }
            assert!(crypto.secp256r1_verify_signature(&msg, &sig_bytes, &pk));
        }

        // Malformed signatures and keys.
        let msg = [9u8; 32];
        for i in 0..32u64 {
            let mut sig = [0u8; 64];
            let mut pk = [0u8; 64];
            fill(i + 6000, &mut sig);
            fill(i + 7000, &mut pk);
            for (s, k) in [(&sig, &pk), (&[0u8; 64], &pk), (&sig, &[0u8; 64]), (&[0xffu8; 64], &pk)]
            {
                assert_eq!(
                    crypto.secp256r1_verify_signature(&msg, s, k),
                    Evm2Default.secp256r1_verify_signature(&msg, s, k),
                    "malformed case {i}"
                );
            }
        }
    }
}
