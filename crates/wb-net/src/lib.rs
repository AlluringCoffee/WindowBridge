//! QUIC transport (quinn + rustls) with pinned mutual TLS 1.3.
//!
//! Trust model: both peers present self-signed ECDSA P-256 certificates and each side accepts
//! only end-entity certificates whose SHA-256 fingerprint is in its [`PinSet`]. There is no
//! unauthenticated mode for `windowbridge/1`.
//!
//! Desk mode (P1) adds the pairing ALPN [`PAIR_ALPN`] on the same port: while a pairing window is
//! open ([`PairGate`]) the listener admits unpinned client certificates, but only a `wb-pair/1`
//! connection can be used by them; the PAKE itself lives in `wb-app` (`desk::pairing`).

mod identity;
mod session;
mod verify;

pub use identity::{Identity, IdentityError, fingerprint_of};
pub use session::{
    Accepted, Listener, MuxAcceptor, MuxLease, NetError, NetStats, PairConn, Session, connect,
    connect_pair, listen, listen_with_pairing, open_mux_lease, pair_close,
};
pub use verify::{PairGate, PinSet};

/// ALPN protocol id.
pub const ALPN: &[u8] = b"windowbridge/1";
/// ALPN of PIN pairing (desk mode).
pub const PAIR_ALPN: &[u8] = b"wb-pair/1";
