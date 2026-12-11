//! Receiver-side "AirPlay code" pairing (`/pair-pin-start`,
//! `/pair-setup-pin`), used by iOS when a receiver advertises `pw=true`.
//! The code is the PIN from Airway's settings. Apple's legacy variant:
//! SRP-6a with the RFC 5054 2048-bit group and SHA-1, a 40-byte session key
//! (two SHA-1s of S with a counter suffix), then an AES-128-GCM exchange of
//! Ed25519 public keys. Clients that pair are remembered until the PIN
//! changes.

use anyhow::{Context, Result, bail};
use openssl::bn::{BigNum, BigNumContext};
use openssl::hash::{MessageDigest, hash};
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};
use std::collections::HashSet;
use std::path::PathBuf;

const N_HEX: &str = "AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4A099ED8193E0757767A13DD52312AB4B03310D\
CD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF747359D0\
41D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748544523B524B0D57D5EA77A2775D2\
ECFA032CFBDBF52FB3786160279004E57AE6AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB694B5C803D89F7AE435\
DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73";

fn sha1(parts: &[&[u8]]) -> Vec<u8> {
    let mut b = vec![];
    for p in parts {
        b.extend_from_slice(p);
    }
    hash(MessageDigest::sha1(), &b).unwrap().to_vec()
}

fn sha512(parts: &[&[u8]]) -> Vec<u8> {
    let mut b = vec![];
    for p in parts {
        b.extend_from_slice(p);
    }
    hash(MessageDigest::sha512(), &b).unwrap().to_vec()
}

fn pad(v: &[u8], len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len.saturating_sub(v.len())];
    out.extend_from_slice(v);
    out
}

pub fn group() -> (BigNum, BigNum) {
    (BigNum::from_hex_str(N_HEX).unwrap(), BigNum::from_u32(2).unwrap())
}

/// Apple's session key: SHA1(S|00000000) || SHA1(S|00000001).
pub fn session_key(s: &BigNum) -> Vec<u8> {
    let sb = s.to_vec();
    let mut k = sha1(&[&sb, &[0, 0, 0, 0]]);
    k.extend(sha1(&[&sb, &[0, 0, 0, 1]]));
    k
}

/// k = H(PAD(N) | PAD(g)), u = H(PAD(A) | PAD(B))
pub fn k_u(n: &BigNum, g: &BigNum, a: &[u8], b: &[u8]) -> (BigNum, BigNum) {
    let len = n.num_bytes() as usize;
    let k = BigNum::from_slice(&sha1(&[&pad(&n.to_vec(), len), &pad(&g.to_vec(), len)])).unwrap();
    let u = BigNum::from_slice(&sha1(&[&pad(a, len), &pad(b, len)])).unwrap();
    (k, u)
}

/// x = H(s | H(I ":" P)), salt as a minimal integer.
pub fn x(salt: &[u8], user: &str, pin: &str) -> BigNum {
    let inner = sha1(&[format!("{user}:{pin}").as_bytes()]);
    let s = BigNum::from_slice(salt).unwrap().to_vec();
    BigNum::from_slice(&sha1(&[&s, &inner])).unwrap()
}

/// M = H(H(N) xor H(g) | H(I) | s | A | B | K), numbers as minimal bytes.
pub fn proof(n: &BigNum, g: &BigNum, user: &str, salt: &[u8], a: &[u8], b: &[u8], key: &[u8]) -> Vec<u8> {
    let hn = sha1(&[&n.to_vec()]);
    let hg = sha1(&[&g.to_vec()]);
    let xor: Vec<u8> = hn.iter().zip(&hg).map(|(x, y)| x ^ y).collect();
    let hi = sha1(&[user.as_bytes()]);
    let min = |v: &[u8]| BigNum::from_slice(v).unwrap().to_vec();
    sha1(&[&xor, &hi, &min(salt), &min(a), &min(b), key])
}

/// AES key/IV for the epk exchange, derived from the SRP session key.
pub fn gcm_key_iv(key: &[u8]) -> ([u8; 16], [u8; 16]) {
    let k = sha512(&[b"Pair-Setup-AES-Key", key]);
    let iv = sha512(&[b"Pair-Setup-AES-IV", key]);
    (k[..16].try_into().unwrap(), iv[..16].try_into().unwrap())
}

pub fn gcm_seal(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> (Vec<u8>, [u8; 16]) {
    let mut tag = [0u8; 16];
    let ct = encrypt_aead(Cipher::aes_128_gcm(), key, Some(iv), &[], data, &mut tag).expect("gcm");
    (ct, tag)
}

pub fn gcm_open(key: &[u8; 16], iv: &[u8; 16], data: &[u8], tag: &[u8]) -> Result<Vec<u8>> {
    decrypt_aead(Cipher::aes_128_gcm(), key, Some(iv), &[], data, tag).context("wrong code")
}

/// Server side of one pairing attempt.
pub struct PinPairing {
    user: String,
    salt: Vec<u8>,
    v: BigNum,
    b: BigNum,
    big_b: Vec<u8>,
    key: Option<Vec<u8>>,
}

impl PinPairing {
    /// Step 1: the client's user id; returns (salt, B).
    pub fn start(user: &str, pin: &str) -> Result<(Self, Vec<u8>, Vec<u8>)> {
        let (n, g) = group();
        let mut ctx = BigNumContext::new()?;
        let mut salt = [0u8; 16];
        openssl::rand::rand_bytes(&mut salt)?;
        salt[0] |= 0x80; // no leading zero: minimal == padded
        let xv = x(&salt, user, pin);
        let mut v = BigNum::new()?;
        v.mod_exp(&g, &xv, &n, &mut ctx)?;
        let mut bb = [0u8; 32];
        openssl::rand::rand_bytes(&mut bb)?;
        let b = BigNum::from_slice(&bb)?;
        let (k, _) = k_u(&n, &g, &[], &[]);
        let mut kv = BigNum::new()?;
        kv.mod_mul(&k, &v, &n, &mut ctx)?;
        let mut gb = BigNum::new()?;
        gb.mod_exp(&g, &b, &n, &mut ctx)?;
        let mut big_b = BigNum::new()?;
        big_b.mod_add(&kv, &gb, &n, &mut ctx)?;
        let bv = big_b.to_vec();
        Ok((Self { user: user.to_string(), salt: salt.to_vec(), v, b, big_b: bv.clone(), key: None }, salt.to_vec(), bv))
    }

    /// Step 2: client's A and proof M; returns our proof H(A|M|K).
    pub fn verify(&mut self, a: &[u8], m: &[u8]) -> Result<Vec<u8>> {
        let (n, g) = group();
        let mut ctx = BigNumContext::new()?;
        let big_a = BigNum::from_slice(a)?;
        let mut chk = BigNum::new()?;
        chk.nnmod(&big_a, &n, &mut ctx)?;
        if chk.num_bits() == 0 {
            bail!("invalid client key");
        }
        let (_, u) = k_u(&n, &g, a, &self.big_b);
        let mut vu = BigNum::new()?;
        vu.mod_exp(&self.v, &u, &n, &mut ctx)?;
        let mut avu = BigNum::new()?;
        avu.mod_mul(&big_a, &vu, &n, &mut ctx)?;
        let mut s = BigNum::new()?;
        s.mod_exp(&avu, &self.b, &n, &mut ctx)?;
        let key = session_key(&s);
        let expect = proof(&n, &g, &self.user, &self.salt, a, &self.big_b, &key);
        if expect != m {
            bail!("wrong code");
        }
        let m2 = sha1(&[&big_a.to_vec(), m, &key]);
        self.key = Some(key);
        Ok(m2)
    }

    /// Step 3: decrypt the client's Ed25519 key; return ours encrypted.
    pub fn confirm(&self, epk: &[u8], tag: &[u8], our_pk: &[u8; 32]) -> Result<([u8; 32], Vec<u8>, [u8; 16])> {
        let key = self.key.as_ref().context("pairing out of order")?;
        let (k, mut iv) = gcm_key_iv(key);
        iv[15] = iv[15].wrapping_add(1);
        let client: [u8; 32] = gcm_open(&k, &iv, epk, tag)?.try_into().ok().context("bad client key")?;
        iv[15] = iv[15].wrapping_add(1);
        let (ct, t) = gcm_seal(&k, &iv, our_pk);
        Ok((client, ct, t))
    }
}

/// Devices that have entered the current PIN (Ed25519 public keys).
pub struct Registry {
    path: PathBuf,
    pin_hash: String,
    keys: HashSet<String>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct RegistryFile {
    pin_hash: String,
    keys: Vec<String>,
}

fn hexs(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Registry {
    /// Loads the registry; it's emptied if the PIN has changed.
    pub fn load(pin: &str) -> Self {
        let path = crate::config::data_dir().join("receiver-clients.json");
        let pin_hash = hexs(&sha512(&[b"airway-pin:", pin.as_bytes()]));
        let f: RegistryFile = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let keys = if f.pin_hash == pin_hash { f.keys.into_iter().collect() } else { HashSet::new() };
        Self { path, pin_hash, keys }
    }

    pub fn contains(&self, pk: &[u8]) -> bool {
        self.keys.contains(&hexs(pk))
    }

    pub fn add(&mut self, pk: &[u8]) {
        self.keys.insert(hexs(pk));
        let f = RegistryFile { pin_hash: self.pin_hash.clone(), keys: self.keys.iter().cloned().collect() };
        let _ = std::fs::create_dir_all(crate::config::data_dir());
        let _ = std::fs::write(&self.path, serde_json::to_string(&f).unwrap_or_default());
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
    }
}

/// Client side, used by tests (and the fake iPad).
pub mod client {
    use super::*;

    pub struct Client {
        a: BigNum,
        pub big_a: Vec<u8>,
        pub key: Vec<u8>,
        m: Vec<u8>,
    }

    impl Client {
        pub fn new() -> Self {
            let (n, g) = group();
            let mut r = [0u8; 32];
            openssl::rand::rand_bytes(&mut r).unwrap();
            let a = BigNum::from_slice(&r).unwrap();
            let mut ctx = BigNumContext::new().unwrap();
            let mut big_a = BigNum::new().unwrap();
            big_a.mod_exp(&g, &a, &n, &mut ctx).unwrap();
            Self { a, big_a: big_a.to_vec(), key: vec![], m: vec![] }
        }

        /// Returns the proof M for the server's salt and B.
        pub fn prove(&mut self, user: &str, pin: &str, salt: &[u8], b: &[u8]) -> Vec<u8> {
            let (n, g) = group();
            let mut ctx = BigNumContext::new().unwrap();
            let big_b = BigNum::from_slice(b).unwrap();
            let (k, u) = k_u(&n, &g, &self.big_a, b);
            let xv = x(salt, user, pin);
            let mut gx = BigNum::new().unwrap();
            gx.mod_exp(&g, &xv, &n, &mut ctx).unwrap();
            let mut kgx = BigNum::new().unwrap();
            kgx.mod_mul(&k, &gx, &n, &mut ctx).unwrap();
            let mut base = BigNum::new().unwrap();
            base.mod_sub(&big_b, &kgx, &n, &mut ctx).unwrap();
            let mut ux = BigNum::new().unwrap();
            ux.checked_mul(&u, &xv, &mut ctx).unwrap();
            let mut e = BigNum::new().unwrap();
            e.checked_add(&self.a, &ux).unwrap();
            let mut s = BigNum::new().unwrap();
            s.mod_exp(&base, &e, &n, &mut ctx).unwrap();
            self.key = session_key(&s);
            self.m = proof(&n, &g, user, salt, &self.big_a, b, &self.key);
            self.m.clone()
        }

        pub fn server_proof_ok(&self, m2: &[u8]) -> bool {
            sha1(&[&BigNum::from_slice(&self.big_a).unwrap().to_vec(), &self.m, &self.key]) == m2
        }

        /// (epk, tag) for our Ed25519 key, and the IV state for the reply.
        pub fn seal_pk(&self, pk: &[u8; 32]) -> (Vec<u8>, [u8; 16]) {
            let (k, mut iv) = gcm_key_iv(&self.key);
            iv[15] = iv[15].wrapping_add(1);
            gcm_seal(&k, &iv, pk)
        }

        pub fn open_server_pk(&self, epk: &[u8], tag: &[u8]) -> Result<Vec<u8>> {
            let (k, mut iv) = gcm_key_iv(&self.key);
            iv[15] = iv[15].wrapping_add(2);
            gcm_open(&k, &iv, epk, tag)
        }
    }

    impl Default for Client {
        fn default() -> Self {
            Self::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::client::Client;
    use super::*;

    #[test]
    fn pairing_roundtrip_and_wrong_pin() {
        let (mut srv, salt, b) = PinPairing::start("AA:BB:CC:DD:EE:FF", "4321").unwrap();
        let mut c = Client::new();
        let m = c.prove("AA:BB:CC:DD:EE:FF", "4321", &salt, &b);
        let m2 = srv.verify(&c.big_a, &m).unwrap();
        assert!(c.server_proof_ok(&m2));
        let my_pk = [9u8; 32];
        let (epk, tag) = c.seal_pk(&my_pk);
        let srv_pk = [5u8; 32];
        let (client_pk, sepk, stag) = srv.confirm(&epk, &tag, &srv_pk).unwrap();
        assert_eq!(client_pk, my_pk);
        assert_eq!(c.open_server_pk(&sepk, &stag).unwrap(), srv_pk);

        let (mut srv2, salt2, b2) = PinPairing::start("AA:BB:CC:DD:EE:FF", "4321").unwrap();
        let mut c2 = Client::new();
        let bad = c2.prove("AA:BB:CC:DD:EE:FF", "0000", &salt2, &b2);
        assert!(srv2.verify(&c2.big_a, &bad).is_err());
    }
}
