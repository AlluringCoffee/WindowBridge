# ADR 0008: S8 QUIC transport (quinn) - head-of-line blocking and dead-peer detection

Status: Accepted (spike S8, M1). Date: 2026-11-06.
Evidence: `docs/evidence/M1/S8/` (`loopback-pctim/`, `loopback-linux/`, `lan/`; per-run `*.json`, heartbeat `*.csv`, `result.json`). Code: `spikes/quic-probe/` (`run.sh` drives all tests).

## Context
Spec 05 section 1 picks QUIC (quinn + rustls) over a single TCP socket, claiming (a) independent streams stop a multi-MB frame from delaying heartbeats and input, and (b) QUIC keep-alive 250 ms plus max idle timeout 1.5 s is a second, quick liveness signal. Spec 03 section 4 treats "3 missed heartbeats (1.5 s)" and "QUIC connection closed / idle timeout (1.5 s)" as equivalent recovery triggers. Both claims needed numbers on the real LAN before M2 builds on them.

## Options
1. One QUIC connection: 1 bidi control stream + 1 uni frame stream per window (the spec as written).
2. Two QUIC connections (control separate from frames), to isolate control from frame congestion control.
3. Fall back to TCP + a separate control socket.

## Method
- `quic-probe` (tokio, quinn 0.11, rustls 0.23 with the ring provider, rcgen self-signed cert, TLS 1.3, ALPN `wb-probe`). Transport config: keep-alive 250 ms, max idle 1.5 s; everything else quinn default (Cubic, default flow-control windows).
- **Certificate handling:** the client pins the server certificate SHA-256 fingerprint (printed by the server, passed via `--fingerprint`) in every recorded run. An `--insecure` skip-verify flag exists but was not used for recorded data. No client certificate (no mutual TLS) in the spike.
- Control stream message = 13 bytes (type, seq, timestamp). Heartbeat RTT = client send timestamp to ack arrival, same client clock.
- `rtt`: 10 Hz ping/pong, 10 s, idle. `saturate`: 2 uni streams writing 4 MiB messages back-to-back for 20 s (streams finished and drained before computing throughput) while the control stream carries a heartbeat every 500 ms, plus a 50 ms variant, plus a variant with the control stream at quinn send priority 10 (`--ctrl-prio`). `deadpeer`: connected, then the client asks the server to kill itself with the OS command (`taskkill /F /PID` on Windows, `kill -9` on Linux); measured from the moment the kill request is written until `Connection::closed()` resolves; 5x idle and 5x with 2 saturating streams plus 500 ms heartbeats.
- Hosts: loopback on each machine (server bound to 127.0.0.1), then cross-LAN: server on linux-ai (0.0.0.0:49200), client on PC-Tim. Both 1 Gbps. The user approved ufw rule `49200/udp ALLOW IN 192.168.50.238` on linux-ai (added by the coordinating session); the probe work changed no firewall.
- CPU = process CPU time over the test divided by wall time (100 % = one core), rough. The server figure covers the whole connection (includes handshake and drain), so it is approximate.
- Limits: one run per cell (deadpeer 5x), no packet loss or Wi-Fi, only 2 frame streams, no competing workload on the hosts. The two loopback runs executed at the same time on different machines (independent).

## Measured data

### Test 1: idle RTT, 10 Hz, 10 s (control stream), microseconds
| Setup | sent/lost | p50 | p95 | max |
|---|---|---|---|---|
| Loopback PC-Tim | 93/0 | 340 | 451 | 499 |
| Loopback linux-ai | 100/0 | 476 | 653 | 838 |
| LAN (client PC-Tim, server linux-ai), final run | 93/0 | 509 | 1600 | 3333 |
| LAN, earlier identical run (overwritten; values seen on console) | 93/0 | 540 | 11599 | 15749 |

PC-Tim sends 93 rather than 100 pings per 10 s: the Windows timer tick (about 15.6 ms) stretches a 100 ms interval to about 107 ms. The LAN idle tail varies run to run (p95 1.6 ms vs 11.6 ms); not investigated (candidates: NIC interrupt moderation or power saving).

### Test 2: saturate (2 uni streams x 4 MiB messages, 20 s)
Throughput (goodput; client bytes written equal server bytes received in every run):
| Setup | Stream A / B Mbps | Total Mbps | Client CPU (1 core = 100) | Server CPU |
|---|---|---|---|---|
| Loopback PC-Tim, hb 500 | 661 / 662 | 1298 | 136 | 129 |
| Loopback linux-ai, hb 500 | 1681 / 1586 | 3205 | 117 | 158 |
| **LAN, hb 500** | 455 / 455 | **894** | 51 (Windows) | 58 (Linux) |
| LAN, hb 50 | 440 / 440 | 867 | 52 | 54 |
| LAN, hb 500, control priority 10 | 462 / 462 | 907 | 38 | 59 |

Heartbeat under load (client-measured):
| Setup | HB interval | sent/lost | RTT p50 | p95 | max | **Max gap between acks** | Idle-timeout events |
|---|---|---|---|---|---|---|---|
| Loopback PC-Tim | 500 ms | 40/0 | 1.7 ms | 5.9 ms | 7.9 ms | 506 ms | 0 |
| Loopback PC-Tim | 50 ms | 400/0 | 1.4 ms | 4.9 ms | 12.4 ms | 61.5 ms | 0 |
| Loopback linux-ai | 500 ms | 40/0 | 1.0 ms | 3.5 ms | 5.8 ms | 504 ms | 0 |
| Loopback linux-ai | 50 ms | 400/0 | 1.0 ms | 3.7 ms | 13.7 ms | 62.9 ms | 0 |
| **LAN** | 500 ms | 40/0 | **15.2 ms** | 20.6 ms | 23.7 ms | **515 ms** | 0 |
| **LAN** | 50 ms | 397/0 | **15.5 ms** | 20.7 ms | 41.9 ms | **92 ms** | 0 |
| LAN, ctrl priority 10 | 500 ms | 40/0 | 19.0 ms | 21.1 ms | 24.1 ms | 516 ms | 0 |

Read: no heartbeat was lost, and none arrived more than a few tens of ms later than its interval (a 500 ms interval gives a 500-515 ms gap). The link ran at about 0.9 Gbps. RTT rose from about 0.5 ms idle to about 15 ms median under load. That is queueing delay (quinn send buffers plus switch/NIC queues filled by the congestion window), not stream head-of-line blocking: acks keep arriving on schedule, just 15-40 ms later. Raising the control stream's quinn priority made no measurable difference.

### Test 3: dead peer (server SIGKILL / taskkill /F), ms from kill request sent to `closed()`; reason was `timed out` every time
| Setup | Idle, 5 runs | Under saturation, 5 runs |
|---|---|---|
| Loopback linux-ai | 1502-1504 | 1502-1507 |
| **LAN (server on linux-ai, SIGKILL)** | **1514-1529** (1514, 1529, 1517, 1528, 1525) | **1536-1545** (1543, 1545, 1538, 1538, 1536) |
| Loopback PC-Tim (taskkill) | 1808-1818 | 1743-1844 |

Windows loopback adds about 0.2-0.3 s because the kill is done by spawning `taskkill.exe` (process start plus exit alone measured about 160-180 ms in a separate timing). Intrinsic detection is therefore about 1.5 s on Windows too; Windows-as-dead-peer over the LAN was not run (needs a Windows Firewall inbound rule, not attempted). QUIC's idle timer restarts on each received packet and the peer sends a keep-alive every 250 ms, so detection is 1.5 s after the last packet from the peer, i.e. up to about 1.75 s after the actual death; the measured values sit at the low end because the kill request follows a packet closely.

### GSO / GRO (quinn's `max_transmit_segments` / `max_receive_segments` on a bound socket, `quic-probe caps`)
| OS | GSO | GRO |
|---|---|---|
| Windows 11 (PC-Tim) | 512 segments | 64 segments |
| Linux (linux-ai) | 64 | 64 |

quinn on Windows reports both capabilities. It does not log this by default; it was read through the API. Whether GSO is active on the Realtek 2.5GbE path was not verified separately, but 894 Mbps at about 50 % of one core on Windows is consistent with it.

## Decision
1. **Keep QUIC (one connection, one bidi control stream, one uni frame stream per lease).** With two saturating streams on the real LAN no heartbeat was lost, the largest ack gap was 515 ms for a 500 ms heartbeat and 92 ms for a 50 ms heartbeat, and the idle timeout never fired. Claim (a) holds.
2. **Keep keep-alive 250 ms / max idle timeout 1.5 s.** A dead peer was detected in 1.51-1.55 s over the LAN, idle or saturated. Claim (b) holds for detection, with the nuance in point 4.
3. **No separate control connection needed.** The only effect seen is queueing delay (about 15 ms median, 42 ms worst over about 800 heartbeats) when frames saturate the link. A second connection shares the same link and queues, so it would not remove it, and it would double handshakes, pairing and timeout bookkeeping. Revisit only if M2+ input latency under load matters more than the 15-40 ms seen here; the lever is then pacing the frame senders, not another connection.
4. Caveat on "independent liveness signal": the QUIC idle timer and the 3 x 500 ms heartbeat rule both fire at about 1.5 s. They are independent mechanisms but not independent in timing; whichever sees the death first wins, within tens of ms. They are not a staged early warning plus confirmation. 1.5 s is also tight for lossy or Wi-Fi links (no packet-loss runs here); a field complaint should be answered with a config change, not a redesign.

## Consequences
- M2 `wb-net` can be built on quinn 0.11 + rustls. The ring provider builds on both OSes without cmake/NASM (cold build 43 s Windows, 11 s Linux).
- Frame senders should be rate-limited below link capacity: a saturating transfer raises control and input latency from about 0.5 ms to 15-40 ms on this LAN.
- Heartbeat timers on Windows must tolerate the 15.6 ms timer granularity (compare elapsed `Instant` time, not tick counts).
- Dead-peer recovery must budget about 1.5 s plus up to one keep-alive interval, not exactly 1.5 s.
- UDP 49200 inbound is needed on whichever side runs the QUIC server: the narrow ufw rule on linux-ai is in place for PC-Tim only; PC-Tim as server still needs a Windows Firewall inbound rule (spec 06 section 3), to be approved by the user when needed.

## Spec changes proposed — applied to `docs/specs` on 2026-11-06 (see the spec diffs; quoted "current text" below is historical)
1. **05 section 1, bullet "QUIC keep-alive 250 ms, max idle timeout 1.5 s — a second liveness signal independent of the app heartbeat."** Replace with:
   "QUIC keep-alive 250 ms, max idle timeout 1.5 s (measured, ADR 0008: a killed peer is detected in 1.51-1.55 s on the LAN, idle or under saturation, and no heartbeat was lost under about 0.9 Gbps of frame traffic). This is a second liveness mechanism but fires at the same ~1.5 s as the 3 x 500 ms heartbeat rule, so either is sufficient to trigger recovery; neither pre-warns the other."
2. **05 section 1, Streams list, after the Frames bullet,** add:
   "Frame senders MUST pace output to at most ~70 % of measured link capacity (or bound bytes in flight per lease); a saturated link raises control-stream RTT from ~0.5 ms to 15-40 ms (ADR 0008). Control and input share the QUIC connection with the frame streams; the control stream uses default stream priority."
3. **03 section 4, row "QUIC connection closed / idle timeout (1.5 s)",** change the Detected-by cell to:
   "`wb-net` (QUIC idle timeout, 1.5 s after the last received packet; measured detection 1.50-1.55 s with 250 ms keep-alives)". Add below the table: "Windows timers tick at ~15.6 ms; a 500 ms heartbeat may arrive every 500-510 ms. Count missed heartbeats against elapsed `Instant` time, not ticks."
4. **06 section 3, bullet "The agent needs an inbound UDP 49200 firewall rule ...",** append:
   "linux-ai side: `sudo ufw allow from 192.168.50.238 to any port 49200 proto udp` (applied for M1/S8)."

## Reproduce
`cargo build --release` in `spikes/quic-probe` on both machines, then `./run.sh local <out>` on each, and `./run.sh remote <out>` from PC-Tim (starts the server on linux-ai over ssh and stops it afterwards). No probe processes were left running on either machine.
