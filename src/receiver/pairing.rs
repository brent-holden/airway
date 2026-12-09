//! AirPlay "legacy" pairing: /pair-setup hands out our long-term Ed25519 key,
//! /pair-verify does an X25519 exchange with signatures wrapped in AES-CTR.
//! The resulting shared secret is later mixed into the media AES key.

use super::crypto::{AesCtr, key16};
use anyhow::{Context, Result, bail};
use openssl::derive::Deriver;
use openssl::pkey::{Id, PKey, Private};
use openssl::sign::{Signer, Verifier};
use std::path::Path;

pub struct Identity {
    key: PKey<Private>,
}

impl Identity {
    /// Loads the persistent Ed25519 identity, creating it on first run. Keeping
    /// it stable means iOS remembers us between restarts.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if let Ok(pem) = std::fs::read(path) {
            if let Ok(key) = PKey::private_key_from_pem(&pem) {
                if key.id() == Id::ED25519 {
                    return Ok(Self { key });
                }
            }
            log::warn!("identity at {} unreadable, regenerating", path.display());
        }
        let key = PKey::generate_ed25519()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, key.private_key_to_pem_pkcs8()?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Self { key })
    }

    pub fn public(&self) -> [u8; 32] {
        let v = self.key.raw_public_key().expect("ed25519 pub");
        v.try_into().expect("32 bytes")
    }

    pub fn public_hex(&self) -> String {
        self.public().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>> {
        let mut s = Signer::new_without_digest(&self.key)?;
        Ok(s.sign_oneshot_to_vec(msg)?)
    }
}

#[derive(Default)]
pub struct PairVerify {
    ours_pub: [u8; 32],
    theirs_pub: [u8; 32],
    their_ed: [u8; 32],
    secret: Option<[u8; 32]>,
    verified: bool,
}

impl PairVerify {
    fn keys(secret: &[u8; 32]) -> ([u8; 16], [u8; 16]) {
        (
            key16(&[b"Pair-Verify-AES-Key", secret]),
            key16(&[b"Pair-Verify-AES-IV", secret]),
        )
    }

    /// Step 1: client sends `[1,0,0,0] | X25519 pub | Ed25519 pub`; we reply with
    /// `our X25519 pub | AES-CTR(sign(ours|theirs))`.
    pub fn step1(&mut self, id: &Identity, body: &[u8]) -> Result<Vec<u8>> {
        if body.len() != 4 + 32 + 32 {
            bail!("pair-verify step 1: bad length {}", body.len());
        }
        self.theirs_pub.copy_from_slice(&body[4..36]);
        self.their_ed.copy_from_slice(&body[36..68]);

        let ours = PKey::generate_x25519()?;
        let theirs = PKey::public_key_from_raw_bytes(&self.theirs_pub, Id::X25519)?;
        let mut d = Deriver::new(&ours)?;
        d.set_peer(&theirs)?;
        let secret: [u8; 32] = d.derive_to_vec()?.try_into().ok().context("x25519 secret")?;
        self.ours_pub = ours.raw_public_key()?.try_into().ok().context("x25519 pub")?;
        self.secret = Some(secret);

        let mut msg = Vec::with_capacity(64);
        msg.extend_from_slice(&self.ours_pub);
        msg.extend_from_slice(&self.theirs_pub);
        let mut sig = id.sign(&msg)?;
        let (k, iv) = Self::keys(&secret);
        AesCtr::new(&k, &iv)?.apply(&mut sig);

        let mut out = self.ours_pub.to_vec();
        out.extend_from_slice(&sig);
        Ok(out)
    }

    /// Step 2: client sends `[0,0,0,0] | AES-CTR(sign(theirs|ours))`, encrypted
    /// with the keystream continuing after the 64 bytes we used in step 1.
    pub fn step2(&mut self, body: &[u8]) -> Result<()> {
        let secret = self.secret.context("pair-verify step 2 before step 1")?;
        if body.len() != 4 + 64 {
            bail!("pair-verify step 2: bad length {}", body.len());
        }
        let (k, iv) = Self::keys(&secret);
        let mut ctr = AesCtr::new(&k, &iv)?;
        ctr.apply(&mut [0u8; 64]);
        let mut sig = body[4..].to_vec();
        ctr.apply(&mut sig);

        let mut msg = Vec::with_capacity(64);
        msg.extend_from_slice(&self.theirs_pub);
        msg.extend_from_slice(&self.ours_pub);
        let pk = PKey::public_key_from_raw_bytes(&self.their_ed, Id::ED25519)?;
        let mut v = Verifier::new_without_digest(&pk)?;
        if !v.verify_oneshot(&sig, &msg)? {
            bail!("pair-verify signature mismatch");
        }
        self.verified = true;
        Ok(())
    }

    /// Shared secret, if the exchange happened (iOS always pairs when feature
    /// bit 27 is advertised).
    pub fn secret(&self) -> Option<[u8; 32]> {
        self.secret
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays the iOS side of pair-verify against our implementation.
    #[test]
    fn pair_verify_roundtrip() {
        let dir = std::env::temp_dir().join(format!("airway-test-{}", std::process::id()));
        let server_id = Identity::load_or_create(&dir.join("id.pem")).unwrap();
        let again = Identity::load_or_create(&dir.join("id.pem")).unwrap();
        assert_eq!(server_id.public(), again.public(), "identity persists");

        let client_ed = PKey::generate_ed25519().unwrap();
        let client_x = PKey::generate_x25519().unwrap();
        let mut req = vec![1, 0, 0, 0];
        req.extend(client_x.raw_public_key().unwrap());
        req.extend(client_ed.raw_public_key().unwrap());

        let mut pv = PairVerify::default();
        let resp = pv.step1(&server_id, &req).unwrap();
        assert_eq!(resp.len(), 96);

        // Client: derive secret, check server signature.
        let server_x = PKey::public_key_from_raw_bytes(&resp[..32], Id::X25519).unwrap();
        let mut d = Deriver::new(&client_x).unwrap();
        d.set_peer(&server_x).unwrap();
        let secret: [u8; 32] = d.derive_to_vec().unwrap().try_into().unwrap();
        assert_eq!(Some(secret), pv.secret());
        let (k, iv) = PairVerify::keys(&secret);
        let mut ctr = AesCtr::new(&k, &iv).unwrap();
        let mut sig = resp[32..].to_vec();
        ctr.apply(&mut sig);
        let mut msg = resp[..32].to_vec();
        msg.extend(client_x.raw_public_key().unwrap());
        let spk = PKey::public_key_from_raw_bytes(&server_id.public(), Id::ED25519).unwrap();
        assert!(Verifier::new_without_digest(&spk).unwrap().verify_oneshot(&sig, &msg).unwrap());

        // Client: sign theirs|ours, encrypt with continuing keystream.
        let mut cmsg = client_x.raw_public_key().unwrap();
        cmsg.extend_from_slice(&resp[..32]);
        let mut csig = Signer::new_without_digest(&client_ed).unwrap().sign_oneshot_to_vec(&cmsg).unwrap();
        ctr.apply(&mut csig);
        let mut req2 = vec![0, 0, 0, 0];
        req2.extend(csig);
        pv.step2(&req2).unwrap();
        assert!(pv.verified);

        // Tampered signature must fail.
        let mut pv2 = PairVerify::default();
        pv2.step1(&server_id, &req).unwrap();
        let mut bad = req2.clone();
        bad[10] ^= 1;
        assert!(pv2.step2(&bad).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
