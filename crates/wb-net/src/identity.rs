//! Persistent self-signed device identity.

use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("identity io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("certificate generation failed: {0}")]
    Gen(#[from] rcgen::Error),
    #[error("no config directory available on this platform")]
    NoConfigDir,
    #[error("stored identity is invalid: {0}")]
    Invalid(String),
}

/// Lowercase hex SHA-256 of a DER certificate.
pub fn fingerprint_of(cert_der: &[u8]) -> String {
    let d = Sha256::digest(cert_der);
    let mut s = String::with_capacity(64);
    for b in d {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[derive(Debug)]
pub struct Identity {
    cert: Vec<u8>,
    key: Vec<u8>,
}

impl Identity {
    /// `$WB_IDENTITY_DIR` if set, else `dirs::config_dir()/WindowBridge/identity`.
    pub fn default_dir() -> Result<PathBuf, IdentityError> {
        if let Some(p) = std::env::var_os("WB_IDENTITY_DIR")
            && !p.is_empty()
        {
            return Ok(PathBuf::from(p));
        }
        Ok(dirs::config_dir()
            .ok_or(IdentityError::NoConfigDir)?
            .join("WindowBridge")
            .join("identity"))
    }

    /// Load `cert.der` + `key.der` (PKCS#8) from `dir`, or create them (ECDSA P-256, self-signed).
    pub fn load_or_create(dir: &Path) -> Result<Identity, IdentityError> {
        let (cp, kp) = (dir.join("cert.der"), dir.join("key.der"));
        if cp.exists() && kp.exists() {
            let id = Identity {
                cert: std::fs::read(&cp)?,
                key: std::fs::read(&kp)?,
            };
            // Fail early if the key is corrupt.
            rcgen::KeyPair::try_from(id.key.as_slice())
                .map_err(|e| IdentityError::Invalid(e.to_string()))?;
            if id.cert.is_empty() {
                return Err(IdentityError::Invalid("empty certificate".into()));
            }
            return Ok(id);
        }
        std::fs::create_dir_all(dir)?;
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let params = rcgen::CertificateParams::new(vec!["windowbridge".to_string()])?;
        let cert = params.self_signed(&key)?;
        let id = Identity {
            cert: cert.der().to_vec(),
            key: key.serialize_der(),
        };
        write_private(&kp, &id.key)?;
        std::fs::write(&cp, &id.cert)?;
        Ok(id)
    }

    /// Lowercase hex SHA-256 of the certificate DER.
    pub fn fingerprint(&self) -> String {
        fingerprint_of(&self.cert)
    }

    pub(crate) fn cert_der(&self) -> CertificateDer<'static> {
        CertificateDer::from(self.cert.clone())
    }

    pub(crate) fn key_der(&self) -> PrivatePkcs8KeyDer<'static> {
        PrivatePkcs8KeyDer::from(self.key.clone())
    }
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

// Windows: the per-user profile directory ACL already restricts access to the user.
// M9 hardens this with an explicit DACL on the identity directory.
#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)
}
