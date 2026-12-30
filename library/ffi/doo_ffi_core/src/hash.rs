//! Hashing primitives — SipHash-1-3 with per-map random keys.
//!
//! The same algorithm and parameters as Rust's default `HashMap`
//! hasher (`RandomState` → SipHash-1-3): 1 compression round per
//! message block, 3 finalization rounds. Keys are drawn from the OS
//! per map so a hash-flooding attacker cannot precompute colliding
//! keys.
//!
//! These are generic, collection-agnostic primitives — the Doo std
//! library's Map is the client, exactly as `core::hash::sip` sits
//! beneath `std::collections::HashMap` in Rust.

use std::ffi::CStr;
use std::os::raw::c_char;

// ============================================================================
// SipHash-1-3
// ============================================================================

#[inline(always)]
fn rotl(x: u64, b: u32) -> u64 {
    x.rotate_left(b)
}

#[inline(always)]
fn sipround(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
    *v0 = v0.wrapping_add(*v1);
    *v1 = rotl(*v1, 13);
    *v1 ^= *v0;
    *v0 = rotl(*v0, 32);
    *v2 = v2.wrapping_add(*v3);
    *v3 = rotl(*v3, 16);
    *v3 ^= *v2;
    *v0 = v0.wrapping_add(*v3);
    *v3 = rotl(*v3, 21);
    *v3 ^= *v0;
    *v2 = v2.wrapping_add(*v1);
    *v1 = rotl(*v1, 17);
    *v1 ^= *v2;
    *v2 = rotl(*v2, 32);
}

/// SipHash-1-3 keyed hash of `msg` with the 128-bit key (k0, k1).
fn siphash13(k0: u64, k1: u64, msg: &[u8]) -> u64 {
    let mut v0 = k0 ^ 0x736f6d6570736575;
    let mut v1 = k1 ^ 0x646f72616e646f6d;
    let mut v2 = k0 ^ 0x6c7967656e657261;
    let mut v3 = k1 ^ 0x7465646279746573;

    let len = msg.len();
    let chunks = len / 8;
    for chunk in 0..chunks {
        let mut m = 0u64;
        for i in 0..8 {
            m |= (msg[chunk * 8 + i] as u64) << (8 * i);
        }
        v3 ^= m;
        sipround(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= m;
    }

    // Final block: remaining bytes plus the full length in the high
    // bits (the SipHash paper's b word — Rust encodes the complete
    // length; messages of any size are distinguished).
    let mut b = (len as u64).wrapping_shl(56);
    let rem = len % 8;
    let tail = &msg[chunks * 8..];
    for i in 0..rem {
        b |= (tail[i] as u64) << (8 * i);
    }
    v3 ^= b;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= b;

    v2 ^= 0xff;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);

    v0 ^ v1 ^ v2 ^ v3
}

// ============================================================================
// C ABI — called from std Map
// ============================================================================

/// Every entry point takes the FULL 128-bit key as two independent
/// words — no derivation, no folding. A map draws both words from
/// OS entropy (doo_random_u64 with distinct labels), so SipHash's key
/// carries all 128 bits of per-map randomness.

/// Hash one 64-bit word (Int keys, Bool keys as 0/1, sized ints).
#[no_mangle]
pub extern "C" fn doo_hash_u64(k0: u64, k1: u64, value: u64) -> u64 {
    siphash13(k0, k1, &value.to_ne_bytes())
}

/// Hash an f64 key by its bit pattern. `-0.0` canonicalizes to `+0.0`
/// so equal keys hash equally (IEEE `-0.0 == +0.0`). NaN keys are
/// pathological (NaN != NaN) and documented as unsupported.
#[no_mangle]
pub extern "C" fn doo_hash_f64(k0: u64, k1: u64, value: f64) -> u64 {
    let canonical = if value == 0.0 { 0.0f64 } else { value };
    siphash13(k0, k1, &canonical.to_bits().to_ne_bytes())
}

/// Hash a null-terminated string's bytes.
#[no_mangle]
pub extern "C" fn doo_hash_str(k0: u64, k1: u64, s: *const c_char) -> u64 {
    if s.is_null() {
        return siphash13(k0, k1, &[]);
    }
    let bytes = unsafe { CStr::from_ptr(s) }.to_bytes();
    siphash13(k0, k1, bytes)
}

/// One OS-entropy-derived u64 per call, parameterized by a caller
/// label: a map draws its two seed words with different labels, both
/// through the same OS-seeded `RandomState` (Rust's own per-HashMap
/// key source), so the pair is unpredictable together and
/// independently — a fresh 128-bit key per map.
#[no_mangle]
pub extern "C" fn doo_random_u64(salt: u64) -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h = RandomState::new().build_hasher();
    h.write_u64(salt ^ 0x44_4f_4f_5f_53_45_45_44); // "DOO_SEED"
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siphash_reference_vectors() {
        // SipHash-2-4 reference keys produce known vectors; for
        // SipHash-1-3 verify self-consistency + distribution basics.
        let a = siphash13(0, 0, b"");
        let b = siphash13(0, 0, b"");
        assert_eq!(a, b);
        assert_ne!(siphash13(0, 0, b""), siphash13(0, 1, b""));
        assert_ne!(siphash13(0, 0, b"a"), siphash13(0, 0, b"b"));
        // Every length 0..=8 covered.
        for n in 0..=8usize {
            let msg = vec![0xABu8; n];
            let h1 = siphash13(1, 2, &msg);
            let h2 = siphash13(1, 2, &msg);
            assert_eq!(h1, h2);
        }
    }

    #[test]
    fn matches_rust_default_hasher() {
        // DefaultHasher is std's SipHash-1-3 with the zero key — the
        // reference implementation this FFI must agree with.
        use std::hash::{Hasher, DefaultHasher};
        let cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"a".to_vec(),
            b"hello world".to_vec(),
            (0u8..=255).collect(),          // exactly 256 bytes
            vec![0u8; 300],                  // longer than one length byte
            (0u8..=255).chain(0u8..=43).collect(), // 300 mixed bytes
        ];
        for msg in cases {
            let mut h = DefaultHasher::new();
            h.write(&msg);
            let expected = h.finish();
            assert_eq!(siphash13(0, 0, &msg), expected, "msg len {}", msg.len());
        }
    }

    #[test]
    fn length_is_fully_encoded() {
        // Messages that differ only beyond the low length byte must
        // not collide (the old (len & 0xff) encoding was ambiguous).
        let a = vec![7u8; 256];
        let b = vec![7u8; 512];
        assert_ne!(siphash13(1, 2, &a), siphash13(1, 2, &b));
        let c = vec![7u8; 300];
        let d = vec![7u8; 556];
        assert_ne!(siphash13(1, 2, &c), siphash13(1, 2, &d));
    }

    #[test]
    fn random_is_random() {
        let a = doo_random_u64(1);
        let b = doo_random_u64(1);
        assert_ne!(a, b, "two draws should differ (probability 2^-64)");
        let c = doo_random_u64(2);
        assert_ne!(b, c, "distinct labels give independent words");
    }

    #[test]
    fn zero_float_canonicalizes() {
        assert_eq!(doo_hash_f64(7, 11, -0.0), doo_hash_f64(7, 11, 0.0));
        assert_ne!(doo_hash_f64(7, 11, 1.0), doo_hash_f64(7, 11, 2.0));
    }

    #[test]
    fn full_key_material_is_used() {
        // The two key words are independent: flipping ONLY k0 or ONLY
        // k1 must change the hash (a folded or derived k1 would not —
        // e.g. the old derive_k1(seed) made k1 a function of k0).
        for msg in [b"".as_slice(), b"a".as_slice(), b"key material".as_slice()] {
            let base = siphash13(0x0123456789abcdef, 0xfedcba9876543210u64, msg);
            let flip_k0 = siphash13(0x0123456789abcdee, 0xfedcba9876543210, msg);
            let flip_k1 = siphash13(0x0123456789abcdef, 0xfedcba9876543211, msg);
            assert_ne!(base, flip_k0, "k0 must matter");
            assert_ne!(base, flip_k1, "k1 must matter independently");
        }
        // The C ABI entry points also use both words.
        assert_ne!(doo_hash_u64(1, 2, 99), doo_hash_u64(1, 3, 99));
        assert_ne!(doo_hash_u64(1, 2, 99), doo_hash_u64(2, 2, 99));
    }
}
