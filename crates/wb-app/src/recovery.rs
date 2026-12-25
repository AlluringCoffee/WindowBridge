//! Journal recovery (`03 §1-§4`), shared by the agent (startup sweep, every trigger), the
//! guardian and `windowbridge recover`.
//!
//! Every entry is restored on its own worker thread: `SetWindowPos` on a window whose thread is
//! hung blocks, and one hung app must never block the others, the agent's control loop or the
//! guardian. A worker that misses the deadline keeps running detached and still removes the
//! entry if its restore eventually verifies; until then the entry stays for the next sweep.

use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};
use wb_core::journal::{Journal, LeaseEntry, Problem};
use wb_win32::park::{self, RestoreError, RestoreMode, RestoreReport};

/// Overall wait for one batch of restores.
pub const RESTORE_TIMEOUT: Duration = Duration::from_secs(2);
const ATTEMPTS: u32 = 3;
const RETRY_GAP: Duration = Duration::from_millis(100);

/// `false` when `WB_NO_ACTIVATE=1` (tests/harness: never steal the user's focus).
pub fn activate() -> bool {
    std::env::var_os("WB_NO_ACTIVATE").is_none_or(|v| v != "1")
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Restored(Box<RestoreReport>),
    /// Identity mismatch: the window is gone; entry deleted, nothing touched.
    Discarded(String),
    /// The entry was already gone when the worker got to it (restored by someone else).
    AlreadyDone,
    /// Restore ran but did not verify; the entry is kept for the next sweep.
    Unverified(String),
    Failed(String),
    /// The worker did not finish in time (hung target app); entry kept.
    TimedOut,
    /// Not a Windows entry (left in place).
    Foreign,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub lease_id: String,
    pub peer_name: String,
    pub outcome: Outcome,
}

impl Item {
    pub fn json(&self) -> Value {
        let (kind, detail) = match &self.outcome {
            Outcome::Restored(r) => (
                "restored",
                json!({
                    "mode": format!("{:?}", r.mode_used),
                    "ms": r.elapsed.as_secs_f64() * 1000.0,
                    "rect": [r.final_rect.x, r.final_rect.y, r.final_rect.w, r.final_rect.h],
                    "taskbar_tab_added": r.taskbar_tab_added,
                    "activated": r.activated,
                    "flashed": r.flashed,
                    "warnings": r.warnings,
                }),
            ),
            Outcome::Discarded(why) => ("discarded", json!(why)),
            Outcome::AlreadyDone => ("already_done", Value::Null),
            Outcome::Unverified(why) => ("unverified", json!(why)),
            Outcome::Failed(why) => ("failed", json!(why)),
            Outcome::TimedOut => ("timed_out", Value::Null),
            Outcome::Foreign => ("foreign", Value::Null),
        };
        json!({ "lease_id": self.lease_id, "outcome": kind, "detail": detail })
    }

    /// Entry is gone from the journal (restored, discarded or already done).
    pub fn settled(&self) -> bool {
        matches!(
            self.outcome,
            Outcome::Restored(_) | Outcome::Discarded(_) | Outcome::AlreadyDone
        )
    }
}

#[derive(Debug, Default)]
pub struct Summary {
    pub items: Vec<Item>,
    pub problems: usize,
}

impl Summary {
    fn count(&self, f: impl Fn(&Outcome) -> bool) -> usize {
        self.items.iter().filter(|i| f(&i.outcome)).count()
    }
    pub fn restored(&self) -> usize {
        self.count(|o| matches!(o, Outcome::Restored(_)))
    }
    pub fn discarded(&self) -> usize {
        self.count(|o| matches!(o, Outcome::Discarded(_)))
    }
    pub fn failed(&self) -> usize {
        self.items.iter().filter(|i| !i.settled()).count()
    }
    pub fn json(&self) -> Value {
        json!({
            "restored": self.restored(),
            "discarded": self.discarded(),
            "failed": self.failed(),
            "problems": self.problems,
            "items": self.items.iter().map(Item::json).collect::<Vec<_>>(),
        })
    }
}

/// Lease ids with a restore worker running (one worker per entry at a time).
fn in_flight() -> &'static Mutex<HashSet<String>> {
    static S: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashSet::new()))
}

fn claim(id: &str) -> bool {
    in_flight()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.to_owned())
}

fn release(id: &str) {
    in_flight()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
}

/// Restores one entry on the calling thread (retrying an unverified restore), then deletes the
/// journal entry if the restore verified or the window is gone.
fn restore_one(journal: &Journal, e: &LeaseEntry, mode: RestoreMode, activate: bool) -> Outcome {
    let Some(w) = e.win() else {
        warn!(lease_id = %e.lease_id, "journal entry is not a Windows entry; left in place");
        return Outcome::Foreign;
    };
    for attempt in 1..=ATTEMPTS {
        match park::restore(w, mode, activate) {
            Ok(r) => {
                if let Err(err) = journal.remove(&e.lease_id) {
                    error!(lease_id = %e.lease_id, "journal remove failed after restore: {err}");
                }
                info!(
                    lease_id = %e.lease_id,
                    hwnd = w.hwnd,
                    mode = ?r.mode_used,
                    ms = format_args!("{:.1}", r.elapsed.as_secs_f64() * 1000.0),
                    rect = ?[r.final_rect.x, r.final_rect.y, r.final_rect.w, r.final_rect.h],
                    taskbar_tab_added = r.taskbar_tab_added,
                    activated = r.activated,
                    flashed = r.flashed,
                    attempt,
                    warnings = ?r.warnings,
                    "restored lease"
                );
                return Outcome::Restored(Box::new(r));
            }
            Err(RestoreError::Gone(why)) => {
                if let Err(err) = journal.remove(&e.lease_id) {
                    error!(lease_id = %e.lease_id, "journal remove failed: {err}");
                }
                info!(
                    lease_id = %e.lease_id,
                    hwnd = w.hwnd,
                    pid = w.pid,
                    reason = %why,
                    "discarded journal entry (original window gone; nothing touched)"
                );
                return Outcome::Discarded(why.to_string());
            }
            Err(RestoreError::Unverified(r)) => {
                if attempt < ATTEMPTS {
                    std::thread::sleep(RETRY_GAP);
                    continue;
                }
                warn!(lease_id = %e.lease_id, report = ?r, "restore not verified; entry kept for the next sweep");
                return Outcome::Unverified(format!("{r:?}"));
            }
            Err(RestoreError::Os(err)) => {
                if attempt < ATTEMPTS {
                    std::thread::sleep(RETRY_GAP);
                    continue;
                }
                warn!(lease_id = %e.lease_id, "restore failed: {err}; entry kept for the next sweep");
                return Outcome::Failed(err.to_string());
            }
        }
    }
    Outcome::Failed("no attempt".into())
}

/// Restores `entries` in parallel (one worker thread each) and waits at most `timeout`,
/// calling `tick` about every 50 ms while waiting (the agent's watchdog keeps ticking).
pub fn restore_entries(
    journal: &Journal,
    entries: Vec<(LeaseEntry, RestoreMode)>,
    timeout: Duration,
    tick: &mut dyn FnMut(),
) -> Vec<Item> {
    let activate = activate();
    let deadline = Instant::now() + timeout;
    let (tx, rx) = mpsc::channel::<Item>();
    let mut pending: Vec<(String, String)> = Vec::new();
    for (e, mode) in entries {
        let tx = tx.clone();
        let journal = journal.clone();
        pending.push((e.lease_id.clone(), e.peer_name.clone()));
        let spawned = std::thread::Builder::new()
            .name(format!("wb-restore-{}", e.lease_id))
            .spawn(move || {
                // One worker per entry: wait for a running one (it may be stuck on a hung app).
                while !claim(&e.lease_id) {
                    if Instant::now() >= deadline {
                        return; // reported as TimedOut by the coordinator
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                // Re-read: somebody may have restored it meanwhile.
                let outcome = match journal.read(&e.lease_id) {
                    Some(fresh) => restore_one(&journal, &fresh, mode, activate),
                    None => Outcome::AlreadyDone,
                };
                release(&e.lease_id);
                let _ = tx.send(Item {
                    lease_id: e.lease_id.clone(),
                    peer_name: e.peer_name.clone(),
                    outcome,
                });
            });
        if let Err(err) = spawned {
            error!("cannot spawn restore worker: {err}");
        }
    }
    drop(tx);
    let mut done: Vec<Item> = Vec::new();
    while done.len() < pending.len() {
        tick();
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout((deadline - now).min(Duration::from_millis(50))) {
            Ok(item) => done.push(item),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    tick();
    for (id, peer) in pending {
        if !done.iter().any(|i| i.lease_id == id) {
            warn!(lease_id = %id, "restore did not finish within {timeout:?} (target app hung?); entry kept");
            done.push(Item {
                lease_id: id,
                peer_name: peer,
                outcome: Outcome::TimedOut,
            });
        }
    }
    done
}

/// Centre-restores every journal entry (startup sweep, crash/hang/session/power recovery) and
/// logs the user-facing summary line (the toast of `03 §3` until the tray exists).
pub fn recover_all(journal: &Journal, why: &str, tick: &mut dyn FnMut()) -> Summary {
    let listing = match journal.list() {
        Ok(l) => l,
        Err(e) => {
            error!(dir = %journal.dir().display(), "journal list failed: {e}");
            return Summary::default();
        }
    };
    for p in &listing.problems {
        match p {
            Problem::Corrupt {
                path,
                moved_to,
                error,
            } => {
                warn!(path = %path.display(), moved_to = ?moved_to, %error, "corrupt journal file moved aside")
            }
            Problem::UnknownSchema { path, schema } => {
                warn!(path = %path.display(), schema, "journal file with unknown schema left in place")
            }
        }
    }
    let entries: Vec<(LeaseEntry, RestoreMode)> = listing
        .entries
        .into_iter()
        .map(|e| (e, RestoreMode::Centre))
        .collect();
    let n = entries.len();
    let items = if n == 0 {
        Vec::new()
    } else {
        restore_entries(journal, entries, RESTORE_TIMEOUT, tick)
    };
    let summary = Summary {
        items,
        problems: listing.problems.len(),
    };
    if summary.restored() > 0 {
        let mut peers: Vec<&str> = summary
            .items
            .iter()
            .filter(|i| matches!(i.outcome, Outcome::Restored(_)))
            .map(|i| i.peer_name.as_str())
            .collect();
        peers.sort_unstable();
        peers.dedup();
        info!(
            "Recovered {} window{} from {} ({why})",
            summary.restored(),
            if summary.restored() == 1 { "" } else { "s" },
            peers.join(", ")
        );
    }
    if n > 0 || summary.problems > 0 {
        info!(
            entries = n,
            restored = summary.restored(),
            discarded = summary.discarded(),
            failed = summary.failed(),
            problems = summary.problems,
            "recovery ({why}) done"
        );
    }
    summary
}
