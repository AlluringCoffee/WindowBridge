# Security Policy

## Security Architecture

WindowBridge is designed from the ground up for **local-only, zero-trust LAN operation**:

- **End-to-End Encryption**: All window frames, hardware video streams, KVM mouse/keyboard events, clipboard transfers, and LAN audio datagrams travel over **TLS 1.3 QUIC** (`UDP 49200`).
- **Mutual Certificate Pinning**: Each machine generates its own self-signed Ed25519 certificate on first run. Connections are accepted **only** from peers whose certificate fingerprint is explicitly pinned in your local `desk.toml` trust store.
- **PAKE Pairing (`SPAKE2`)**: Pairing uses a one-time 6-digit PIN verified with `SPAKE2` (rate-limited after failed attempts) to exchange certificate fingerprints without ever transmitting the PIN in plaintext.
- **Clipboard Privacy Filtering**: Clipboard entries marked private/sensitive by password managers (Windows `ExcludeClipboardContentFromMonitorProcessing` / `CanIncludeInClipboardHistory`) are never read or transmitted.
- **Zero Telemetry / Zero Cloud**: WindowBridge contains no HTTP clients, no analytics SDKs, and no background update servers.

## Reporting a Vulnerability

If you discover a security vulnerability in WindowBridge, please report it responsibly via **GitHub Security Advisories** on this repository rather than opening a public issue.

Please include:
- A clear description of the vulnerability and potential impact.
- Steps to reproduce or a proof-of-concept.
- Affected WindowBridge version and OS/desktop environment.

We will acknowledge reports promptly and coordinate a fix and disclosure timeline.
