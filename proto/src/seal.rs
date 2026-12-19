//! Resource files as the server gives them for the cache: sealed with ChaCha20 (RFC 8439) under the server's own
//! key, so the launcher's download (`/vimp/file/<sha256>`) and the files in the players' cache cannot be read without
//! it. The key reaches only a player that joined (blob::KIND_FILE_KEY); the game opens a file in memory when its
//! resource starts. A player that joined can still find the scripts in the game's memory: this keeps them from being
//! copied off the cache folder or the HTTP port, not from a player who runs them.
//!
//! A sealed file: `MAGIC`, a 12-byte nonce (the first 12 bytes of the plain file's SHA-256), then the plain file
//! XORed with the ChaCha20 stream of (key, nonce), counter from 1. The same file under the same key seals to the same
//! bytes, so the game can seal a file the server sent it whole and find it again under the hash the server gave.
//! client/filecache.h does the same in C++.

use crate::sha256::sha256;

pub const MAGIC: [u8; 4] = *b"VMS1";

fn quarter(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

fn block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let w = |b: &[u8], i: usize| u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    let mut init = [0u32; 16];
    init[..4].copy_from_slice(&[0x61707865, 0x3320646e, 0x79622d32, 0x6b206574]);
    for i in 0..8 {
        init[4 + i] = w(key, i);
    }
    init[12] = counter;
    for i in 0..3 {
        init[13 + i] = w(nonce, i);
    }
    let mut s = init;
    for _ in 0..10 {
        quarter(&mut s, 0, 4, 8, 12);
        quarter(&mut s, 1, 5, 9, 13);
        quarter(&mut s, 2, 6, 10, 14);
        quarter(&mut s, 3, 7, 11, 15);
        quarter(&mut s, 0, 5, 10, 15);
        quarter(&mut s, 1, 6, 11, 12);
        quarter(&mut s, 2, 7, 8, 13);
        quarter(&mut s, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        out[4 * i..4 * i + 4].copy_from_slice(&s[i].wrapping_add(init[i]).to_le_bytes());
    }
    out
}

/// XORs `data` with the ChaCha20 stream of (key, nonce), the block counter from `counter`.
pub fn chacha20(key: &[u8; 32], nonce: &[u8; 12], counter: u32, data: &mut [u8]) {
    for (i, chunk) in data.chunks_mut(64).enumerate() {
        let ks = block(key, counter.wrapping_add(i as u32), nonce);
        for (b, k) in chunk.iter_mut().zip(ks) {
            *b ^= k;
        }
    }
}

/// A plain file, sealed.
pub fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let nonce: [u8; 12] = sha256(plain)[..12].try_into().unwrap();
    let mut out = Vec::with_capacity(16 + plain.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(plain);
    chacha20(key, &nonce, 1, &mut out[16..]);
    out
}

/// A sealed file, opened; None if it is not one, or not under this key (its nonce would not be its hash).
pub fn open(key: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 16 || sealed[..4] != MAGIC {
        return None;
    }
    let nonce: [u8; 12] = sealed[4..16].try_into().ok()?;
    let mut plain = sealed[16..].to_vec();
    chacha20(key, &nonce, 1, &mut plain);
    (sha256(&plain)[..12] == nonce).then_some(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_8439_section_2_4_2() {
        let key: [u8; 32] = core::array::from_fn(|i| i as u8);
        let nonce = [0, 0, 0, 0, 0, 0, 0, 0x4a, 0, 0, 0, 0];
        let mut text = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.".to_vec();
        chacha20(&key, &nonce, 1, &mut text);
        assert_eq!(
            crate::sha256::hex(&sha256(&text)),
            crate::sha256::hex(&sha256(&[
                0x6e, 0x2e, 0x35, 0x9a, 0x25, 0x68, 0xf9, 0x80, 0x41, 0xba, 0x07, 0x28, 0xdd, 0x0d, 0x69, 0x81, 0xe9, 0x7e, 0x7a,
                0xec, 0x1d, 0x43, 0x60, 0xc2, 0x0a, 0x27, 0xaf, 0xcc, 0xfd, 0x9f, 0xae, 0x0b, 0xf9, 0x1b, 0x65, 0xc5, 0x52, 0x47,
                0x33, 0xab, 0x8f, 0x59, 0x3d, 0xab, 0xcd, 0x62, 0xb3, 0x57, 0x16, 0x39, 0xd6, 0x24, 0xe6, 0x51, 0x52, 0xab, 0x8f,
                0x53, 0x0c, 0x35, 0x9f, 0x08, 0x61, 0xd8, 0x07, 0xca, 0x0d, 0xbf, 0x50, 0x0d, 0x6a, 0x61, 0x56, 0xa3, 0x8e, 0x08,
                0x8a, 0x22, 0xb6, 0x5e, 0x52, 0xbc, 0x51, 0x4d, 0x16, 0xcc, 0xf8, 0x06, 0x81, 0x8c, 0xe9, 0x1a, 0xb7, 0x79, 0x37,
                0x36, 0x5a, 0xf9, 0x0b, 0xbf, 0x74, 0xa3, 0x5b, 0xe6, 0xb4, 0x0b, 0x8e, 0xed, 0xf2, 0x78, 0x5e, 0x42, 0x87, 0x4d,
            ]))
        );
    }

    #[test]
    fn seal_and_open() {
        let k = [7u8; 32];
        let plain = b"RegisterCommand('x', function() end)".repeat(5);
        let s = seal(&k, &plain);
        assert_eq!(s, seal(&k, &plain), "the same file seals the same");
        assert!(!s.windows(8).any(|w| w == b"Register"), "nothing of it shows");
        assert_eq!(open(&k, &s).as_deref(), Some(&plain[..]));
        assert_eq!(open(&[8u8; 32], &s), None, "another key");
        assert_eq!(open(&k, &plain), None, "not sealed");
        assert_eq!(open(&k, &seal(&k, b"")).as_deref(), Some(&b""[..]));
    }

    #[test]
    fn seal_matches_the_game() {
        // client/filecache_test.cpp checks the same hash.
        assert_eq!(crate::sha256::hex(&sha256(&seal(&[7u8; 32], b"print(1)"))), "a1d7b0195eae3ae0978968309ca22da50dcf4ccf71f1b4a32ebbb6cfaaf71713");
    }
}
