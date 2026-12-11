//! FFI to the vendored FairPlay SAP code (native/). This is the one piece of
//! AirPlay that cannot be written from scratch: it is a reverse-engineered,
//! table-driven white-box cipher (playfair, GPL-3) plus the newer v2 variant.

use anyhow::{Result, bail};
use std::ffi::c_void;

#[repr(C)]
struct RawFp {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn fairplay_init(logger: *mut c_void) -> *mut RawFp;
    fn fairplay_setup(fp: *mut RawFp, req: *const u8, res: *mut u8) -> i32;
    fn fairplay_handshake(fp: *mut RawFp, req: *const u8, res: *mut u8) -> i32;
    fn fairplay_decrypt(fp: *mut RawFp, input: *const u8, output: *mut u8) -> i32;
    fn fairplay_destroy(fp: *mut RawFp);
}

pub struct FairPlay {
    raw: *mut RawFp,
}

// The C context is plain heap data with no thread affinity.
unsafe impl Send for FairPlay {}

impl FairPlay {
    pub fn new() -> Self {
        let raw = unsafe { fairplay_init(std::ptr::null_mut()) };
        assert!(!raw.is_null(), "fairplay_init failed");
        Self { raw }
    }

    /// Handles both /fp-setup phases. Phase 1 is 16 bytes in / 142 out,
    /// phase 2 is 164 bytes in / 32 out.
    pub fn fp_setup(&mut self, req: &[u8]) -> Result<Vec<u8>> {
        if req.len() < 16 || (req[4] != 0x02 && req[4] != 0x03) {
            bail!("unsupported fp-setup request");
        }
        match req.len() {
            16 => {
                let mut res = vec![0u8; 142];
                let r = unsafe { fairplay_setup(self.raw, req.as_ptr(), res.as_mut_ptr()) };
                if r != 0 {
                    bail!("fairplay_setup failed ({r})");
                }
                Ok(res)
            }
            164 => {
                let mut res = vec![0u8; 32];
                let r = unsafe { fairplay_handshake(self.raw, req.as_ptr(), res.as_mut_ptr()) };
                if r != 0 {
                    bail!("fairplay_handshake failed ({r})");
                }
                Ok(res)
            }
            n => bail!("bad fp-setup length {n}"),
        }
    }

    /// Unwraps the 72-byte `ekey` from SETUP into the 16-byte session AES key.
    pub fn decrypt_key(&mut self, ekey: &[u8]) -> Result<[u8; 16]> {
        if ekey.len() != 72 {
            bail!("ekey must be 72 bytes, got {}", ekey.len());
        }
        let mut out = [0u8; 16];
        let r = unsafe { fairplay_decrypt(self.raw, ekey.as_ptr(), out.as_mut_ptr()) };
        if r != 0 {
            bail!("fairplay_decrypt failed ({r})");
        }
        Ok(out)
    }
}

impl Default for FairPlay {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FairPlay {
    fn drop(&mut self) {
        unsafe { fairplay_destroy(self.raw) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v3_setup_phases_produce_expected_shapes() {
        let mut fp = FairPlay::new();
        let mut req = [0u8; 16];
        req[..4].copy_from_slice(b"FPLY");
        req[4] = 0x03;
        req[14] = 1; // mode
        let r1 = fp.fp_setup(&req).unwrap();
        assert_eq!(r1.len(), 142);
        assert_eq!(&r1[..4], b"FPLY");
        assert_eq!(r1[13], 1, "reply is indexed by mode");

        let mut req2 = [0u8; 164];
        req2[..4].copy_from_slice(b"FPLY");
        req2[4] = 0x03;
        for (i, b) in req2[144..].iter_mut().enumerate() {
            *b = i as u8;
        }
        let r2 = fp.fp_setup(&req2).unwrap();
        assert_eq!(r2.len(), 32);
        assert_eq!(&r2[12..], &req2[144..164]);
        // Key decryption runs (we can't validate the value without an Apple sender).
        assert!(fp.decrypt_key(&[0u8; 72]).is_ok());
    }
}
