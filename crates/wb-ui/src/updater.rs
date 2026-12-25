//! Offline release manifest parser and artifact integrity verifier (Phase 7).
//!
//! WindowBridge never opens outbound HTTP connections or phones home (`PRIVACY.txt`). Instead,
//! users or administrators who download a `manifest.json` alongside a release installer can verify
//! semantic version ordering and exact byte-length + SHA-256 integrity offline via
//! `windowbridge-ui --verify-manifest <manifest.json> <installer>`.

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseArtifact {
    pub name: String,
    pub os: String,
    pub arch: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema: u32,
    pub version: String,
    pub released_utc: String,
    pub artifacts: Vec<ReleaseArtifact>,
}

/// Compare dotted numeric semantic version prefixes (`"1.0.0"` > `"0.1.0"`).
pub fn compare_semver(a: &str, b: &str) -> Ordering {
    let split = |s: &str| -> Vec<u64> {
        let core = s
            .trim()
            .trim_start_matches('v')
            .split('-')
            .next()
            .unwrap_or("");
        let mut parts: Vec<u64> = core
            .split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect();
        while parts.last() == Some(&0) && parts.len() > 1 {
            parts.pop();
        }
        parts
    };
    split(a).cmp(&split(b))
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    compare_semver(candidate, current) == Ordering::Greater
}

impl ReleaseManifest {
    pub fn from_json(text: &str) -> Result<Self, String> {
        let m: Self =
            serde_json::from_str(text).map_err(|e| format!("invalid manifest JSON: {e}"))?;
        if m.schema != 1 {
            return Err(format!("unsupported manifest schema {}", m.schema));
        }
        if m.version.trim().is_empty() {
            return Err("manifest version is empty".into());
        }
        for a in &m.artifacts {
            let h = a.sha256.trim();
            if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("artifact {:?} has invalid SHA-256", a.name));
            }
        }
        Ok(m)
    }

    pub fn verify_file(
        &self,
        file_path: &Path,
        actual_sha256_hex: &str,
    ) -> Result<&ReleaseArtifact, String> {
        let fname = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "invalid file name".to_string())?;
        let art = self
            .artifacts
            .iter()
            .find(|a| a.name == fname)
            .ok_or_else(|| format!("{fname:?} is not listed in manifest {}", self.version))?;
        let meta = std::fs::metadata(file_path)
            .map_err(|e| format!("cannot stat {}: {e}", file_path.display()))?;
        if meta.len() != art.size {
            return Err(format!(
                "size mismatch for {fname}: expected {} B, found {} B",
                art.size,
                meta.len()
            ));
        }
        if !art.sha256.eq_ignore_ascii_case(actual_sha256_hex.trim()) {
            return Err(format!(
                "SHA-256 mismatch for {fname}: expected {}, computed {}",
                art.sha256,
                actual_sha256_hex.trim()
            ));
        }
        Ok(art)
    }
}

/// Pure-Rust streaming FIPS 180-4 SHA-256 (zero extra dependencies).
pub struct Sha256 {
    state: [u32; 8],
    len_bits: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            len_bits: 0,
            buf: [0; 64],
            buf_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (i, &wi) in w.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (dst, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *dst = dst.wrapping_add(v);
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.len_bits = self.len_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let blk = self.buf;
                Self::compress(&mut self.state, &blk);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let blk: [u8; 64] = data[..64].try_into().expect("64 bytes");
            Self::compress(&mut self.state, &blk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finish_hex(mut self) -> String {
        let bit_len = self.len_bits;
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let pad = [0u8; 64];
            self.update(&pad[..64 - self.buf_len]);
        }
        let zeros = 56 - self.buf_len;
        if zeros > 0 {
            let pad = [0u8; 56];
            self.update(&pad[..zeros]);
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.buf;
        Self::compress(&mut self.state, &blk);
        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(out, "{word:08x}");
        }
        out
    }
}

#[cfg(test)]
pub fn sha256_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finish_hex()
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    let mut f =
        std::fs::File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finish_hex())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn hex_decode(hex: &str, expected_len: usize, label: &str) -> Result<Vec<u8>, String> {
    let h = hex.trim();
    if h.len() != expected_len * 2 {
        return Err(format!(
            "{label}: expected {} hex chars, got {}",
            expected_len * 2,
            h.len()
        ));
    }
    let mut out = Vec::with_capacity(expected_len);
    for i in (0..h.len()).step_by(2) {
        let b = u8::from_str_radix(&h[i..i + 2], 16)
            .map_err(|_| format!("{label}: invalid hex at byte {}", i / 2))?;
        out.push(b);
    }
    Ok(out)
}

/// Generate a fresh 32-byte Ed25519 seed (hex) and its 32-byte public key (hex).
pub fn generate_ed25519_keypair_hex() -> Result<(String, String), String> {
    let rng = SystemRandom::new();
    let mut seed = [0u8; 32];
    rng.fill(&mut seed)
        .map_err(|_| "SystemRandom failed".to_string())?;
    let kp =
        Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|e| format!("Ed25519KeyPair: {e}"))?;
    Ok((hex_encode(&seed), hex_encode(kp.public_key().as_ref())))
}

/// Sign the raw bytes of `manifest_path` with `seed_hex` and write `<manifest_path>.sig`.
pub fn sign_manifest_ed25519(
    seed_hex: &str,
    manifest_path: &Path,
) -> Result<(PathBuf, String), String> {
    let seed = hex_decode(seed_hex, 32, "Ed25519 seed")?;
    let kp = Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|e| format!("invalid Ed25519 seed: {e}"))?;
    let bytes = std::fs::read(manifest_path)
        .map_err(|e| format!("cannot read {}: {e}", manifest_path.display()))?;
    let sig = kp.sign(&bytes);
    let sig_path = PathBuf::from(format!("{}.sig", manifest_path.display()));
    std::fs::write(&sig_path, format!("{}\n", hex_encode(sig.as_ref())))
        .map_err(|e| format!("cannot write {}: {e}", sig_path.display()))?;
    Ok((sig_path, hex_encode(kp.public_key().as_ref())))
}

pub fn verify_cli(
    manifest_path: &Path,
    file_path: &Path,
    pubkey_hex: Option<&str>,
    current_version: &str,
) -> (serde_json::Value, bool) {
    let err = |msg: String| (serde_json::json!({"ok": false, "error": msg}), false);
    let raw_bytes = match std::fs::read(manifest_path) {
        Ok(b) => b,
        Err(e) => return err(format!("cannot read {}: {e}", manifest_path.display())),
    };
    if let Some(pk_hex) = pubkey_hex {
        let pk_bytes = match hex_decode(pk_hex, 32, "Ed25519 public key") {
            Ok(b) => b,
            Err(e) => return err(e),
        };
        let sig_path = PathBuf::from(format!("{}.sig", manifest_path.display()));
        let sig_text = match std::fs::read_to_string(&sig_path) {
            Ok(s) => s,
            Err(e) => {
                return err(format!(
                    "cannot read manifest signature {}: {e}",
                    sig_path.display()
                ));
            }
        };
        let sig_bytes = match hex_decode(&sig_text, 64, "Ed25519 signature") {
            Ok(b) => b,
            Err(e) => return err(e),
        };
        if UnparsedPublicKey::new(&ED25519, &pk_bytes)
            .verify(&raw_bytes, &sig_bytes)
            .is_err()
        {
            return err("Ed25519 manifest signature verification failed".into());
        }
    }
    let text = match std::str::from_utf8(&raw_bytes) {
        Ok(t) => t,
        Err(e) => return err(format!("manifest is not UTF-8: {e}")),
    };
    let manifest = match ReleaseManifest::from_json(text) {
        Ok(m) => m,
        Err(e) => return err(e),
    };
    let actual = match sha256_file(file_path) {
        Ok(s) => s,
        Err(e) => return err(e),
    };
    match manifest.verify_file(file_path, &actual) {
        Ok(art) => (
            serde_json::json!({
                "ok": true,
                "version": manifest.version,
                "artifact": art.name,
                "size": art.size,
                "sha256": art.sha256,
                "ed25519_verified": pubkey_hex.is_some(),
                "newer_than_installed": is_newer_version(&manifest.version, current_version),
            }),
            true,
        ),
        Err(e) => err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_handles_upgrades_and_prerelease_suffixes() {
        assert!(is_newer_version("1.0.0", "0.1.0"));
        assert!(is_newer_version("1.0.1", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("0.9.9", "1.0.0"));
        assert_eq!(compare_semver("v1.0", "1.0.0"), Ordering::Equal);
    }

    #[test]
    fn manifest_round_trip_and_file_verification() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("WindowBridge-Setup-1.0.0-x64.exe");
        std::fs::write(&pkg, b"test-installer-bytes").unwrap();
        let fake_sha = "a".repeat(64);
        let m = ReleaseManifest {
            schema: 1,
            version: "1.0.0".into(),
            released_utc: "2026-12-03T00:00:00Z".into(),
            artifacts: vec![ReleaseArtifact {
                name: "WindowBridge-Setup-1.0.0-x64.exe".into(),
                os: "windows".into(),
                arch: "x86_64".into(),
                size: 20,
                sha256: fake_sha.clone(),
            }],
        };
        let parsed = ReleaseManifest::from_json(&serde_json::to_string(&m).unwrap()).unwrap();
        assert!(parsed.verify_file(&pkg, &fake_sha).is_ok());
        assert!(parsed.verify_file(&pkg, &"b".repeat(64)).is_err());
    }

    #[test]
    fn sha256_and_verify_cli_match_nist_vector() {
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("WindowBridge-Setup-1.0.0-x64.exe");
        let payload = b"windowbridge-verify-cli-test";
        std::fs::write(&pkg, payload).unwrap();
        let sha = sha256_bytes(payload);
        let manifest_path = dir.path().join("manifest.json");
        let m = ReleaseManifest {
            schema: 1,
            version: "1.0.1".into(),
            released_utc: "2026-12-04T00:00:00Z".into(),
            artifacts: vec![ReleaseArtifact {
                name: "WindowBridge-Setup-1.0.0-x64.exe".into(),
                os: "windows".into(),
                arch: "x86_64".into(),
                size: payload.len() as u64,
                sha256: sha,
            }],
        };
        std::fs::write(&manifest_path, serde_json::to_string(&m).unwrap()).unwrap();
        let (v, ok) = verify_cli(&manifest_path, &pkg, None, "1.0.0");
        assert!(ok, "expected ok, got {v}");
        assert_eq!(v["newer_than_installed"], serde_json::json!(true));

        std::fs::write(&pkg, b"tampered").unwrap();
        let (_, ok_tamper) = verify_cli(&manifest_path, &pkg, None, "1.0.0");
        assert!(!ok_tamper);
    }

    #[test]
    fn ed25519_keygen_sign_and_tamper_detection() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("WindowBridge-Setup-1.1.0-x64.exe");
        let payload = b"signed-installer-payload";
        std::fs::write(&pkg, payload).unwrap();
        let manifest_path = dir.path().join("manifest.json");
        let m = ReleaseManifest {
            schema: 1,
            version: "1.1.0".into(),
            released_utc: "2026-12-04T00:00:00Z".into(),
            artifacts: vec![ReleaseArtifact {
                name: "WindowBridge-Setup-1.1.0-x64.exe".into(),
                os: "windows".into(),
                arch: "x86_64".into(),
                size: payload.len() as u64,
                sha256: sha256_bytes(payload),
            }],
        };
        std::fs::write(&manifest_path, serde_json::to_string_pretty(&m).unwrap()).unwrap();

        let (seed, pubkey) = generate_ed25519_keypair_hex().unwrap();
        let (sig_path, pk2) = sign_manifest_ed25519(&seed, &manifest_path).unwrap();
        assert_eq!(pubkey, pk2);
        assert!(sig_path.is_file());

        let (v, ok) = verify_cli(&manifest_path, &pkg, Some(&pubkey), "1.0.0");
        assert!(ok, "expected signed verify ok, got {v}");
        assert_eq!(v["ed25519_verified"], serde_json::json!(true));

        // Tampering with manifest invalidates Ed25519 signature.
        std::fs::write(&manifest_path, "{}").unwrap();
        let (_, ok_tamper) = verify_cli(&manifest_path, &pkg, Some(&pubkey), "1.0.0");
        assert!(!ok_tamper);
    }
}
