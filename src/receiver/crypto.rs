//! Small crypto helpers on top of OpenSSL (already linked for FairPlay v2).

use anyhow::{Context, Result};
use openssl::hash::{MessageDigest, hash};
use openssl::symm::{Cipher, Crypter, Mode};

pub fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let mut buf = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
    for p in parts {
        buf.extend_from_slice(p);
    }
    let d = hash(MessageDigest::sha512(), &buf).expect("sha512");
    let mut out = [0u8; 64];
    out.copy_from_slice(&d);
    out
}

pub fn key16(parts: &[&[u8]]) -> [u8; 16] {
    let h = sha512(parts);
    let mut k = [0u8; 16];
    k.copy_from_slice(&h[..16]);
    k
}

/// Streaming AES-128-CTR. The keystream continues across calls, including
/// across partial blocks, which is exactly what the mirror stream needs.
pub struct AesCtr {
    c: Crypter,
}

impl AesCtr {
    pub fn new(key: &[u8; 16], iv: &[u8; 16]) -> Result<Self> {
        let c = Crypter::new(Cipher::aes_128_ctr(), Mode::Encrypt, key, Some(iv))
            .context("aes-ctr init")?;
        Ok(Self { c })
    }

    /// En/decrypt `data` in place (CTR is symmetric).
    pub fn apply(&mut self, data: &mut [u8]) {
        if data.is_empty() {
            return;
        }
        let mut out = vec![0u8; data.len() + 16];
        let n = self.c.update(data, &mut out).expect("aes-ctr update");
        debug_assert_eq!(n, data.len());
        data.copy_from_slice(&out[..data.len()]);
    }
}

/// AirPlay audio: AES-128-CBC, IV reset for every packet, trailing partial
/// block left in the clear.
pub fn audio_cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &mut [u8]) {
    let enc_len = data.len() / 16 * 16;
    if enc_len == 0 {
        return;
    }
    let mut c = Crypter::new(Cipher::aes_128_cbc(), Mode::Decrypt, key, Some(iv)).expect("cbc");
    c.pad(false);
    let mut out = vec![0u8; enc_len + 16];
    let n = c.update(&data[..enc_len], &mut out).expect("cbc update");
    let m = c.finalize(&mut out[n..]).unwrap_or(0);
    let total = n + m;
    data[..total.min(enc_len)].copy_from_slice(&out[..total.min(enc_len)]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctr_streams_across_partial_blocks() {
        let key = [7u8; 16];
        let iv = [9u8; 16];
        let plain: Vec<u8> = (0..100u8).collect();
        let mut whole = plain.clone();
        AesCtr::new(&key, &iv).unwrap().apply(&mut whole);
        let mut pieces = plain.clone();
        let mut c = AesCtr::new(&key, &iv).unwrap();
        c.apply(&mut pieces[..5]);
        c.apply(&mut pieces[5..37]);
        c.apply(&mut pieces[37..]);
        assert_eq!(whole, pieces);
    }

    #[test]
    fn cbc_roundtrip_with_clear_tail() {
        let key = [1u8; 16];
        let iv = [2u8; 16];
        let plain: Vec<u8> = (0..40u8).collect();
        let mut enc = Crypter::new(Cipher::aes_128_cbc(), Mode::Encrypt, &key, Some(&iv)).unwrap();
        enc.pad(false);
        let mut out = vec![0u8; 64];
        let n = enc.update(&plain[..32], &mut out).unwrap();
        let mut data = out[..n].to_vec();
        data.extend_from_slice(&plain[32..]);
        audio_cbc_decrypt(&key, &iv, &mut data);
        assert_eq!(data, plain);
    }
}
