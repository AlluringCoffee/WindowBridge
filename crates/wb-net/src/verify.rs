//! Fingerprint-pinning rustls verifiers. They still verify the TLS 1.3 handshake signature, so a
//! peer must hold the private key of the pinned certificate.

use crate::identity::fingerprint_of;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, Error, SignatureScheme};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

/// Set of accepted peer certificate fingerprints (lowercase hex SHA-256).
///
/// Clones share one set: a change ([`PinSet::insert`], [`PinSet::remove`]) applies to every
/// listener and dialler holding a clone, from the next handshake on (desk mode pairs and forgets
/// computers while the agent runs).
#[derive(Debug, Clone, Default)]
pub struct PinSet(Arc<RwLock<HashSet<String>>>);

fn norm(fp: &str) -> String {
    fp.trim().to_ascii_lowercase()
}

impl PinSet {
    pub fn new<I, S>(fps: I) -> PinSet
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        PinSet(Arc::new(RwLock::new(
            fps.into_iter().map(|s| norm(s.as_ref())).collect(),
        )))
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashSet<String>> {
        self.0.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashSet<String>> {
        self.0.write().unwrap_or_else(|e| e.into_inner())
    }

    pub fn contains(&self, fp: &str) -> bool {
        self.read().contains(&norm(fp))
    }

    pub fn len(&self) -> usize {
        self.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    /// Trust `fp` from the next handshake on (shared by every clone).
    pub fn insert(&self, fp: &str) {
        self.write().insert(norm(fp));
    }

    /// Stop trusting `fp` (live connections are not closed here).
    pub fn remove(&self, fp: &str) {
        self.write().remove(&norm(fp));
    }

    fn check(&self, ee: &CertificateDer<'_>) -> Result<(), Error> {
        if self.contains(&fingerprint_of(ee.as_ref())) {
            Ok(())
        } else {
            Err(Error::General(
                "peer certificate fingerprint is not pinned".into(),
            ))
        }
    }
}

/// Desk mode: while a pairing window is open (or pairing is locked, so the joiner can be told so),
/// the listener's TLS layer also admits client certificates that are NOT pinned. Such a connection
/// is only ever usable on the pairing ALPN: [`crate::Listener::accept_any`] re-checks the pin of
/// every `windowbridge/1` connection after the handshake and closes unpinned ones.
#[derive(Debug, Clone, Default)]
pub struct PairGate(Arc<AtomicBool>);

impl PairGate {
    pub fn set(&self, admit: bool) {
        self.0.store(admit, Ordering::SeqCst);
    }

    pub fn is_open(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls12_refused() -> Error {
    Error::General("TLS 1.2 is not allowed".into())
}

#[derive(Debug)]
pub(crate) struct PinServerVerifier {
    pins: PinSet,
    algs: WebPkiSupportedAlgorithms,
}

impl PinServerVerifier {
    pub(crate) fn new(pins: PinSet, p: &CryptoProvider) -> Self {
        Self {
            pins,
            algs: p.signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for PinServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.pins.check(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Pairing client (`wb-pair/1`): there is no trust yet, so any server certificate is accepted
/// (the TLS 1.3 handshake signature is still verified, so the server holds the key of the
/// certificate whose fingerprint is captured). The PAKE binds both fingerprints.
#[derive(Debug)]
pub(crate) struct AnyServerVerifier {
    algs: WebPkiSupportedAlgorithms,
}

impl AnyServerVerifier {
    pub(crate) fn new(p: &CryptoProvider) -> Self {
        Self {
            algs: p.signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for AnyServerVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[derive(Debug)]
pub(crate) struct PinClientVerifier {
    pins: PinSet,
    gate: Option<PairGate>,
    algs: WebPkiSupportedAlgorithms,
}

impl PinClientVerifier {
    pub(crate) fn new(pins: PinSet, gate: Option<PairGate>, p: &CryptoProvider) -> Self {
        Self {
            pins,
            gate,
            algs: p.signature_verification_algorithms,
        }
    }
}

impl ClientCertVerifier for PinClientVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        match self.pins.check(end_entity) {
            Ok(()) => Ok(ClientCertVerified::assertion()),
            // Unpinned: only while pairing admits strangers; ALPN is re-checked after the handshake.
            Err(_) if self.gate.as_ref().is_some_and(PairGate::is_open) => {
                Ok(ClientCertVerified::assertion())
            }
            Err(e) => Err(e),
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}
