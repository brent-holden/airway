//! HomeKit-style pairing (HAP) as used by AirPlay 2 receivers (Apple TV):
//! one-time Pair-Setup with an on-screen PIN (SRP-6a, 3072-bit group,
//! SHA-512), then per-connection Pair-Verify (X25519) which switches the
//! connection to ChaCha20-Poly1305 framed encryption.
//!
//! Byte-for-byte compatible with pyatv (which uses srptools), the proven
//! open-source client.

use anyhow::{Context, Result, bail};
use openssl::bn::{BigNum, BigNumContext};
use openssl::derive::Deriver;
use openssl::hash::{MessageDigest, hash};
use openssl::pkey::{Id, PKey};
use openssl::sign::{Signer, Verifier};
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------- TLV8

pub mod tag {
    pub const METHOD: u8 = 0x00;
    pub const IDENTIFIER: u8 = 0x01;
    pub const SALT: u8 = 0x02;
    pub const PUBLIC_KEY: u8 = 0x03;
    pub const PROOF: u8 = 0x04;
    pub const ENCRYPTED_DATA: u8 = 0x05;
    pub const SEQ_NO: u8 = 0x06;
    pub const ERROR: u8 = 0x07;
    pub const BACKOFF: u8 = 0x08;
    pub const SIGNATURE: u8 = 0x0a;
    pub const FLAGS: u8 = 0x13;
}

/// Encodes TLV8, splitting values longer than 255 bytes into fragments.
pub fn tlv_write(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = vec![];
    for (t, v) in items {
        if v.is_empty() {
            out.extend([*t, 0]);
        }
        for chunk in v.chunks(255) {
            out.push(*t);
            out.push(chunk.len() as u8);
            out.extend_from_slice(chunk);
        }
    }
    out
}

/// Decodes TLV8, joining fragments of the same tag.
pub fn tlv_read(data: &[u8]) -> std::collections::BTreeMap<u8, Vec<u8>> {
    let mut out: std::collections::BTreeMap<u8, Vec<u8>> = Default::default();
    let mut i = 0;
    let mut last: Option<u8> = None;
    while i + 2 <= data.len() {
        let (t, n) = (data[i], data[i + 1] as usize);
        let v = &data[i + 2..(i + 2 + n).min(data.len())];
        match (last, out.get_mut(&t)) {
            (Some(l), Some(existing)) if l == t => existing.extend_from_slice(v),
            _ => {
                out.insert(t, v.to_vec());
            }
        }
        last = Some(t);
        i += 2 + n;
    }
    out
}

fn tlv_error(t: &std::collections::BTreeMap<u8, Vec<u8>>) -> Result<()> {
    if let Some(e) = t.get(&tag::ERROR) {
        let code = e.first().copied().unwrap_or(0);
        let why = match code {
            2 => "wrong PIN",
            3 => "too many attempts; wait and try again",
            4 => "the Apple TV has too many paired devices",
            5 => "too many attempts",
            6 => "pairing isn't available right now",
            7 => "the Apple TV is busy pairing with something else",
            _ => "pairing failed",
        };
        bail!("{why} (HAP error {code})");
    }
    Ok(())
}

// ---------------------------------------------------------------- crypto helpers

fn sha512(parts: &[&[u8]]) -> Vec<u8> {
    let mut buf = vec![];
    for p in parts {
        buf.extend_from_slice(p);
    }
    hash(MessageDigest::sha512(), &buf).expect("sha512").to_vec()
}

fn hmac_sha512(key: &[u8], data: &[u8]) -> Vec<u8> {
    let k = PKey::hmac(key).expect("hmac key");
    let mut s = Signer::new(MessageDigest::sha512(), &k).expect("hmac");
    s.update(data).expect("hmac");
    s.sign_to_vec().expect("hmac")
}

/// HKDF-SHA512, 32-byte output.
pub fn hkdf(salt: &str, info: &str, ikm: &[u8]) -> [u8; 32] {
    let prk = hmac_sha512(salt.as_bytes(), ikm);
    let mut t = info.as_bytes().to_vec();
    t.push(1);
    let okm = hmac_sha512(&prk, &t);
    okm[..32].try_into().unwrap()
}

fn nonce12(n: &[u8]) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[12 - n.len()..].copy_from_slice(n);
    out
}

pub fn seal(key: &[u8; 32], nonce: &[u8], aad: &[u8], data: &[u8]) -> Vec<u8> {
    let mut tag = [0u8; 16];
    let mut out = encrypt_aead(Cipher::chacha20_poly1305(), key, Some(&nonce12(nonce)), aad, data, &mut tag)
        .expect("chacha20-poly1305");
    out.extend_from_slice(&tag);
    out
}

pub fn open(key: &[u8; 32], nonce: &[u8], aad: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < 16 {
        bail!("ciphertext too short");
    }
    let (ct, tag) = data.split_at(data.len() - 16);
    decrypt_aead(Cipher::chacha20_poly1305(), key, Some(&nonce12(nonce)), aad, ct, tag).context("decryption failed")
}

fn ed25519_sign(secret: &[u8], msg: &[u8]) -> Result<Vec<u8>> {
    let k = PKey::private_key_from_raw_bytes(secret, Id::ED25519)?;
    Ok(Signer::new_without_digest(&k)?.sign_oneshot_to_vec(msg)?)
}

fn ed25519_verify(public: &[u8], msg: &[u8], sig: &[u8]) -> Result<bool> {
    let k = PKey::public_key_from_raw_bytes(public, Id::ED25519)?;
    Ok(Verifier::new_without_digest(&k)?.verify_oneshot(sig, msg)?)
}

// ---------------------------------------------------------------- SRP (srptools-compatible)

const N_HEX: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DD\
EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F\
24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED52907\
7096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF69558\
17183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7D\
B3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200CBBE1\
17577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF";

fn bn(b: &[u8]) -> BigNum {
    BigNum::from_slice(b).expect("bn")
}

/// Minimal big-endian bytes (srptools' int_to_bytes).
fn min_bytes(n: &BigNum) -> Vec<u8> {
    n.to_vec()
}

pub struct SrpClient {
    n: BigNum,
    g: BigNum,
    a: BigNum,
    pub public: Vec<u8>,
}

pub struct SrpProof {
    pub public: Vec<u8>,
    pub proof: Vec<u8>,
    /// Session key K = H(S) (64 bytes).
    pub key: Vec<u8>,
    expected_server_proof: Vec<u8>,
}

impl SrpProof {
    pub fn server_proof_ok(&self, m2: &[u8]) -> bool {
        m2 == self.expected_server_proof.as_slice()
    }
}

impl SrpClient {
    /// `private` is the client's secret exponent (pyatv uses the Ed25519
    /// signing key's 32 bytes).
    pub fn new(private: &[u8]) -> Self {
        let n = BigNum::from_hex_str(N_HEX).unwrap();
        let g = BigNum::from_u32(5).unwrap();
        let a = bn(private);
        let mut ctx = BigNumContext::new().unwrap();
        let mut big_a = BigNum::new().unwrap();
        big_a.mod_exp(&g, &a, &n, &mut ctx).unwrap();
        Self { public: min_bytes(&big_a), n, g, a }
    }

    fn pad(&self, v: &[u8]) -> Vec<u8> {
        let len = self.n.num_bytes() as usize;
        let mut out = vec![0u8; len.saturating_sub(v.len())];
        out.extend_from_slice(v);
        out
    }

    /// Computes A, M1 and K for the server's salt and public key B.
    pub fn prove(&self, username: &str, password: &str, salt: &[u8], server_public: &[u8]) -> Result<SrpProof> {
        let mut ctx = BigNumContext::new()?;
        let b = bn(server_public);
        let mut check = BigNum::new()?;
        check.nnmod(&b, &self.n, &mut ctx)?;
        if check.num_bits() == 0 {
            bail!("invalid SRP public key from device");
        }
        let n_b = min_bytes(&self.n);
        let g_b = min_bytes(&self.g);
        let a_b = self.public.clone();
        let b_b = min_bytes(&b);
        // k = H(N | PAD(g)), u = H(PAD(A) | PAD(B))
        let k = bn(&sha512(&[&n_b, &self.pad(&g_b)]));
        let u = bn(&sha512(&[&self.pad(&a_b), &self.pad(&b_b)]));
        // x = H(s | H(I ":" P))
        let inner = sha512(&[format!("{username}:{password}").as_bytes()]);
        let x = bn(&sha512(&[salt, &inner]));
        // S = (B - k*g^x) ^ (a + u*x) mod N
        let mut v = BigNum::new()?;
        v.mod_exp(&self.g, &x, &self.n, &mut ctx)?;
        let mut kv = BigNum::new()?;
        kv.mod_mul(&k, &v, &self.n, &mut ctx)?;
        let mut base = BigNum::new()?;
        base.mod_sub(&b, &kv, &self.n, &mut ctx)?;
        let mut ux = BigNum::new()?;
        ux.checked_mul(&u, &x, &mut ctx)?;
        let mut exp = BigNum::new()?;
        exp.checked_add(&self.a, &ux)?;
        let mut s = BigNum::new()?;
        s.mod_exp(&base, &exp, &self.n, &mut ctx)?;
        let key = sha512(&[&min_bytes(&s)]);
        // M1 = H( H(N) xor H(g) | H(I) | s | A | B | K ), with H(..) as integers
        let hn = bn(&sha512(&[&n_b]));
        let hg = bn(&sha512(&[&g_b]));
        let mut x_or = hn.to_vec_padded(64)?;
        for (o, b) in x_or.iter_mut().zip(hg.to_vec_padded(64)?) {
            *o ^= b;
        }
        let x_or = min_bytes(&bn(&x_or));
        let hi = min_bytes(&bn(&sha512(&[username.as_bytes()])));
        let m1 = sha512(&[&x_or, &hi, salt, &a_b, &b_b, &key]);
        let m2 = sha512(&[&a_b, &m1, &key]);
        Ok(SrpProof { public: a_b, proof: m1, key, expected_server_proof: m2 })
    }
}

// ---------------------------------------------------------------- credentials

/// Long-term pairing with one Apple TV.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    /// Apple TV's long-term Ed25519 public key (hex).
    pub ltpk: String,
    /// Our long-term Ed25519 secret key (hex).
    pub ltsk: String,
    /// Apple TV's pairing identifier.
    pub atv_id: String,
    /// Our pairing identifier.
    pub client_id: String,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).filter_map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()).collect()
}

/// State for an in-progress Pair-Setup (between showing the PIN and the
/// user typing it).
pub struct PairSetup {
    signing_secret: Vec<u8>,
    signing_public: Vec<u8>,
    client_id: Vec<u8>,
    salt: Vec<u8>,
    server_public: Vec<u8>,
}

impl PairSetup {
    /// From the device's M2 (salt + SRP public key).
    pub fn new(m2: &[u8]) -> Result<Self> {
        let t = tlv_read(m2);
        tlv_error(&t)?;
        let key = PKey::generate_ed25519()?;
        let mut id = [0u8; 16];
        openssl::rand::rand_bytes(&mut id)?;
        // pyatv uses a UUID string as the pairing identifier
        let uuid = format!(
            "{}-{}-{}-{}-{}",
            hex(&id[0..4]),
            hex(&id[4..6]),
            hex(&id[6..8]),
            hex(&id[8..10]),
            hex(&id[10..16])
        )
        .to_uppercase();
        Ok(Self {
            signing_secret: key.raw_private_key()?,
            signing_public: key.raw_public_key()?,
            client_id: uuid.into_bytes(),
            salt: t.get(&tag::SALT).cloned().context("pairing: no salt from device")?,
            server_public: t.get(&tag::PUBLIC_KEY).cloned().context("pairing: no public key from device")?,
        })
    }

    pub fn m1() -> Vec<u8> {
        tlv_write(&[(tag::METHOD, &[0]), (tag::SEQ_NO, &[1])])
    }

    /// M1 for transient pairing (flag 0x10): no PIN on screen and nothing
    /// saved; HomePods, Macs and AirPlay 2 speakers accept it with the
    /// fixed code 3939 when their access setting allows this network.
    pub fn m1_transient() -> Vec<u8> {
        tlv_write(&[(tag::METHOD, &[0]), (tag::SEQ_NO, &[1]), (tag::FLAGS, &[0x10])])
    }

    /// Checks M4 of a transient pairing; the SRP session key is then the
    /// shared secret for the encrypted channels.
    pub fn transient_secret(&self, m4: &[u8], srp: &SrpProof) -> Result<Vec<u8>> {
        let t = tlv_read(m4);
        tlv_error(&t)?;
        let m2 = t.get(&tag::PROOF).context("pairing: no proof from device")?;
        if !srp.server_proof_ok(m2) {
            bail!("the device's pairing proof didn't match");
        }
        Ok(srp.key.clone())
    }

    /// M3 for the PIN; returns (M3 body, SRP state for M5).
    pub fn m3(&self, pin: &str) -> Result<(Vec<u8>, SrpProof)> {
        let srp = SrpClient::new(&self.signing_secret);
        let p = srp.prove("Pair-Setup", pin.trim(), &self.salt, &self.server_public)?;
        let body = tlv_write(&[(tag::SEQ_NO, &[3]), (tag::PUBLIC_KEY, &p.public), (tag::PROOF, &p.proof)]);
        Ok((body, p))
    }

    /// Checks M4, then builds M5 (our identity, encrypted).
    pub fn m5(&self, m4: &[u8], srp: &SrpProof) -> Result<(Vec<u8>, [u8; 32])> {
        let t = tlv_read(m4);
        tlv_error(&t)?;
        if let Some(m2) = t.get(&tag::PROOF) {
            if !srp.server_proof_ok(m2) {
                bail!("the Apple TV's proof didn't match (wrong PIN?)");
            }
        }
        let x = hkdf("Pair-Setup-Controller-Sign-Salt", "Pair-Setup-Controller-Sign-Info", &srp.key);
        let session = hkdf("Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info", &srp.key);
        let mut info = x.to_vec();
        info.extend_from_slice(&self.client_id);
        info.extend_from_slice(&self.signing_public);
        let sig = ed25519_sign(&self.signing_secret, &info)?;
        let inner = tlv_write(&[
            (tag::IDENTIFIER, &self.client_id),
            (tag::PUBLIC_KEY, &self.signing_public),
            (tag::SIGNATURE, &sig),
        ]);
        let enc = seal(&session, b"PS-Msg05", &[], &inner);
        Ok((tlv_write(&[(tag::SEQ_NO, &[5]), (tag::ENCRYPTED_DATA, &enc)]), session))
    }

    /// Reads M6 (the Apple TV's identity) into long-term credentials.
    pub fn finish(&self, m6: &[u8], session: &[u8; 32]) -> Result<Credentials> {
        let t = tlv_read(m6);
        tlv_error(&t)?;
        let enc = t.get(&tag::ENCRYPTED_DATA).context("pairing: no encrypted data in M6")?;
        let inner = tlv_read(&open(session, b"PS-Msg06", &[], enc)?);
        let atv_id = inner.get(&tag::IDENTIFIER).context("pairing: no device id")?;
        let ltpk = inner.get(&tag::PUBLIC_KEY).context("pairing: no device key")?;
        Ok(Credentials {
            ltpk: hex(ltpk),
            ltsk: hex(&self.signing_secret),
            atv_id: hex(atv_id),
            client_id: hex(&self.client_id),
        })
    }
}

/// Per-connection Pair-Verify.
pub struct PairVerify {
    secret: PKey<openssl::pkey::Private>,
    pub public: Vec<u8>,
    shared: Option<Vec<u8>>,
}

impl PairVerify {
    pub fn new() -> Result<Self> {
        let secret = PKey::generate_x25519()?;
        let public = secret.raw_public_key()?;
        Ok(Self { secret, public, shared: None })
    }

    pub fn m1(&self) -> Vec<u8> {
        tlv_write(&[(tag::SEQ_NO, &[1]), (tag::PUBLIC_KEY, &self.public)])
    }

    /// Checks the device's M2 and builds M3.
    pub fn m3(&mut self, m2: &[u8], cred: &Credentials) -> Result<Vec<u8>> {
        let t = tlv_read(m2);
        tlv_error(&t)?;
        let atv_pub = t.get(&tag::PUBLIC_KEY).context("verify: no public key")?.clone();
        let enc = t.get(&tag::ENCRYPTED_DATA).context("verify: no encrypted data")?;
        let theirs = PKey::public_key_from_raw_bytes(&atv_pub, Id::X25519)?;
        let mut d = Deriver::new(&self.secret)?;
        d.set_peer(&theirs)?;
        let shared = d.derive_to_vec()?;
        let key = hkdf("Pair-Verify-Encrypt-Salt", "Pair-Verify-Encrypt-Info", &shared);
        let inner = tlv_read(&open(&key, b"PV-Msg02", &[], enc)?);
        let id = inner.get(&tag::IDENTIFIER).context("verify: no identifier")?;
        let sig = inner.get(&tag::SIGNATURE).context("verify: no signature")?;
        if hex(id) != cred.atv_id {
            bail!("this Apple TV doesn't match the saved pairing; pair again");
        }
        let mut info = atv_pub.clone();
        info.extend_from_slice(id);
        info.extend_from_slice(&self.public);
        if !ed25519_verify(&unhex(&cred.ltpk), &info, sig)? {
            bail!("the Apple TV's identity check failed; pair again");
        }
        let client_id = unhex(&cred.client_id);
        let mut mine = self.public.clone();
        mine.extend_from_slice(&client_id);
        mine.extend_from_slice(&atv_pub);
        let my_sig = ed25519_sign(&unhex(&cred.ltsk), &mine)?;
        let out = seal(&key, b"PV-Msg03", &[], &tlv_write(&[(tag::IDENTIFIER, &client_id), (tag::SIGNATURE, &my_sig)]));
        self.shared = Some(shared);
        Ok(tlv_write(&[(tag::SEQ_NO, &[3]), (tag::ENCRYPTED_DATA, &out)]))
    }

    /// Keys from a transient pairing's shared secret (no Pair-Verify).
    pub fn transient(shared: Vec<u8>) -> Result<Self> {
        let mut pv = Self::new()?;
        pv.shared = Some(shared);
        Ok(pv)
    }

    /// (write key, read key) for a channel salt/info pair.
    pub fn keys(&self, salt: &str, write_info: &str, read_info: &str) -> Option<([u8; 32], [u8; 32])> {
        let s = self.shared.as_ref()?;
        Some((hkdf(salt, write_info, s), hkdf(salt, read_info, s)))
    }
}

/// HAP framing: [len u16 LE][ChaCha20-Poly1305(frame, aad=len)], frames of at
/// most 1024 bytes, 64-bit little-endian counters as nonces.
pub struct Framer {
    out_key: [u8; 32],
    in_key: [u8; 32],
    out_n: u64,
    in_n: u64,
    buf: Vec<u8>,
}

impl Framer {
    pub fn new(out_key: [u8; 32], in_key: [u8; 32]) -> Self {
        Self { out_key, in_key, out_n: 0, in_n: 0, buf: vec![] }
    }

    pub fn encrypt(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = vec![];
        for frame in data.chunks(1024) {
            let len = (frame.len() as u16).to_le_bytes();
            out.extend_from_slice(&len);
            out.extend(seal(&self.out_key, &self.out_n.to_le_bytes(), &len, frame));
            self.out_n += 1;
        }
        out
    }

    /// Feeds received bytes; returns whatever plaintext is complete.
    pub fn decrypt(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut out = vec![];
        loop {
            if self.buf.len() < 2 {
                break;
            }
            let n = u16::from_le_bytes([self.buf[0], self.buf[1]]) as usize;
            if self.buf.len() < 2 + n + 16 {
                break;
            }
            let len = [self.buf[0], self.buf[1]];
            let block: Vec<u8> = self.buf[2..2 + n + 16].to_vec();
            out.extend(open(&self.in_key, &self.in_n.to_le_bytes(), &len, &block)?);
            self.in_n += 1;
            self.buf.drain(..2 + n + 16);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_m1_and_keys() {
        // Method 0 (pair-setup), state 1, flags 0x10 (transient).
        assert_eq!(PairSetup::m1_transient(), vec![0x00, 1, 0, 0x06, 1, 1, 0x13, 1, 0x10]);
        // The control channel keys come from the shared secret like Pair-Verify's.
        let pv = PairVerify::transient(vec![7u8; 64]).unwrap();
        let (w, r) = pv.keys("Control-Salt", "Control-Write-Encryption-Key", "Control-Read-Encryption-Key").unwrap();
        assert_eq!(w, hkdf("Control-Salt", "Control-Write-Encryption-Key", &[7u8; 64]));
        assert_ne!(w, r);
    }

    #[test]
    fn tlv_fragments_roundtrip() {
        let big = vec![7u8; 600];
        let enc = tlv_write(&[(tag::SEQ_NO, &[2]), (tag::PUBLIC_KEY, &big), (tag::SALT, &[1, 2, 3])]);
        let dec = tlv_read(&enc);
        assert_eq!(dec[&tag::PUBLIC_KEY], big);
        assert_eq!(dec[&tag::SALT], vec![1, 2, 3]);
        assert_eq!(dec[&tag::SEQ_NO], vec![2]);
    }

    #[test]
    fn framer_roundtrip() {
        let (k1, k2) = ([1u8; 32], [2u8; 32]);
        let mut a = Framer::new(k1, k2);
        let mut b = Framer::new(k2, k1);
        let msg: Vec<u8> = (0..3000).map(|i| i as u8).collect();
        let wire = a.encrypt(&msg);
        // Feed in awkward pieces.
        let mut got = vec![];
        for piece in wire.chunks(333) {
            got.extend(b.decrypt(piece).unwrap());
        }
        assert_eq!(got, msg);
    }
}
