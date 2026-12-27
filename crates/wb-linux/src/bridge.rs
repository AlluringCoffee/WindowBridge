use crate::js::{
    self, Shortcut, sanitize_plugin_name, selector_params, shortcuts_script, wrap_script,
    wrap_script_deferred,
};
use crate::types::{
    AgentEvent, MappedPlacement, OutputInfo, PlacedWindow, Rect, WindowRef, WindowSelector,
};
use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

pub const AGENT_NAME: &str = "io.windowbridge.Agent";
pub const AGENT_PATH: &str = "/io/windowbridge/Agent";
/// Plugin name of the persistent global-shortcut script (stays loaded while the agent runs).
pub const SHORTCUTS_PLUGIN: &str = "windowbridge-shortcuts";
/// How long `run_script` waits for the script's report.
pub const SCRIPT_TIMEOUT: Duration = Duration::from_secs(2);

const KWIN: &str = "org.kde.KWin";
const SCRIPTING_IFACE: &str = "org.kde.kwin.Scripting";

struct Shared {
    waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    events: mpsc::UnboundedSender<AgentEvent>,
}

/// D-Bus object that KWin scripts call back into.
struct Agent {
    shared: Arc<Shared>,
}

#[zbus::interface(name = "io.windowbridge.Agent")]
impl Agent {
    /// All script -> agent traffic: string arguments only (S7: callDBus numeric typing is ambiguous).
    fn report(&self, kind: String, json: String) {
        let payload: Value = serde_json::from_str(&json).unwrap_or_else(|_| json!({ "raw": json }));
        if kind == "script"
            && let Some(token) = payload.get("token").and_then(Value::as_str)
        {
            let waiter = self.shared.waiters.lock().unwrap().remove(token);
            if let Some(tx) = waiter {
                let _ = tx.send(payload);
            }
            return; // a late report for a timed-out call is dropped
        }
        let _ = self.shared.events.send(AgentEvent { kind, payload });
    }
}

pub struct KwinBridge {
    conn: zbus::Connection,
    shared: Arc<Shared>,
    dir: PathBuf,
    counter: AtomicU64,
    events: Mutex<Option<mpsc::UnboundedReceiver<AgentEvent>>>,
}

impl KwinBridge {
    /// Connect to the session bus and own `io.windowbridge.Agent` (clear error if already taken).
    pub async fn connect() -> Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            waiters: Mutex::new(HashMap::new()),
            events: tx,
        });
        // zbus 6 defers builder errors (no session bus, bad path) to `build()`.
        let conn = zbus::connection::Builder::session()
            .serve_at(
                AGENT_PATH,
                Agent {
                    shared: shared.clone(),
                },
            )
            .build()
            .await
            .map_err(|e| anyhow!("D-Bus session connection: {e}"))?;
        let inst_clean: String = std::env::var("WB_INSTANCE")
            .ok()
            .map(|s| {
                s.chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .take(40)
                    .collect()
            })
            .unwrap_or_default();
        let bus_name = if inst_clean.is_empty() {
            AGENT_NAME.to_string()
        } else {
            format!("{AGENT_NAME}.inst_{inst_clean}")
        };
        // Request the name ourselves with DoNotQueue: the builder's `.name()` queues behind an
        // existing owner and still reports success.
        let reply = conn
            .request_name_with_flags(bus_name.as_str(), zbus::fdo::RequestNameFlags::DO_NOT_QUEUE)
            .await
            .map_err(name_error)?;
        if !matches!(
            reply,
            zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner
        ) {
            return Err(name_error(zbus::Error::NameTaken));
        }
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .context("XDG_RUNTIME_DIR is not set")?;
        let dir = if inst_clean.is_empty() {
            runtime.join("windowbridge")
        } else {
            runtime.join(format!("windowbridge-{inst_clean}"))
        };
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
        }
        Ok(Self {
            conn,
            shared,
            dir,
            counter: AtomicU64::new(0),
            events: Mutex::new(Some(rx)),
        })
    }

    /// Reports that were not answers to `run_script` (taken once; e.g. for a persistent watcher).
    pub fn take_events(&self) -> Option<mpsc::UnboundedReceiver<AgentEvent>> {
        self.events.lock().unwrap().take()
    }

    pub fn connection(&self) -> &zbus::Connection {
        &self.conn
    }

    /// Is `org.kde.KWin` owned on this session bus? (`false` on GNOME, Sway, Hyprland, COSMIC, XFCE.)
    pub async fn has_kwin(&self) -> bool {
        self.conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &KWIN,
            )
            .await
            .ok()
            .and_then(|m| m.body().deserialize::<bool>().ok())
            .unwrap_or(false)
    }

    /// Whether KWin has a script plugin with this name loaded (for end-of-run hygiene checks).
    pub async fn is_script_loaded(&self, plugin: &str) -> Result<bool> {
        let r = self
            .conn
            .call_method(
                Some(KWIN),
                "/Scripting",
                Some(SCRIPTING_IFACE),
                "isScriptLoaded",
                &(plugin,),
            )
            .await?;
        Ok(r.body().deserialize()?)
    }

    /// Load the persistent shortcuts script (unloading a stale one of a crashed agent first) and
    /// keep it loaded; its callbacks arrive as `hotkey` events on [`take_events`](Self::take_events).
    pub async fn install_shortcuts(&self, shortcuts: &[Shortcut]) -> Result<()> {
        if self.is_script_loaded(SHORTCUTS_PLUGIN).await? {
            self.unload(SHORTCUTS_PLUGIN).await?;
        }
        let path = self.dir.join(format!("{SHORTCUTS_PLUGIN}.js"));
        write_private(&path, &shortcuts_script(shortcuts))
            .with_context(|| format!("writing {}", path.display()))?;
        let id: i32 = self
            .conn
            .call_method(
                Some(KWIN),
                "/Scripting",
                Some(SCRIPTING_IFACE),
                "loadScript",
                &(path.to_string_lossy().as_ref(), SHORTCUTS_PLUGIN),
            )
            .await
            .context("loadScript")?
            .body()
            .deserialize()?;
        if id < 0 {
            bail!("loadScript returned {id} for {SHORTCUTS_PLUGIN}");
        }
        self.conn
            .call_method(
                Some(KWIN),
                format!("/Scripting/Script{id}"),
                Some("org.kde.kwin.Script"),
                "run",
                &(),
            )
            .await
            .context("Script.run")?;
        Ok(())
    }

    /// Unload the shortcuts script (clean shutdown).
    pub async fn remove_shortcuts(&self) -> Result<()> {
        let r = self.unload(SHORTCUTS_PLUGIN).await;
        let _ = std::fs::remove_file(self.dir.join(format!("{SHORTCUTS_PLUGIN}.js")));
        r
    }

    /// Run `js_body` (JS function-body; may `return` a JSON-able value) inside KWin.
    pub async fn run_script(&self, name: &str, js_body: &str) -> Result<Value> {
        self.run_script_with(name, js_body, &Value::Null).await
    }

    /// Like [`run_script`](Self::run_script); `params` is visible in the script as the variable `P`.
    pub async fn run_script_with(
        &self,
        name: &str,
        js_body: &str,
        params: &Value,
    ) -> Result<Value> {
        self.run_wrapped(name, js_body, params, false, SCRIPT_TIMEOUT)
            .await
    }

    /// Run a script that answers later (`WB_RESOLVE` / `WB_REJECT`, see
    /// [`crate::testing::wrap_script_deferred`]) and wait up to `timeout` for the answer. The script
    /// is unloaded afterwards in every case (disconnecting its signal handlers).
    pub async fn run_script_deferred(
        &self,
        name: &str,
        js_body: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.run_wrapped(name, js_body, params, true, timeout).await
    }

    async fn run_wrapped(
        &self,
        name: &str,
        js_body: &str,
        params: &Value,
        deferred: bool,
        timeout: Duration,
    ) -> Result<Value> {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let plugin = format!("wb-{}-{pid}-{n}", sanitize_plugin_name(name));
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let token = format!("{pid}-{n}-{nanos:x}");
        let src = if deferred {
            wrap_script_deferred(&token, params, js_body)
        } else {
            wrap_script(&token, params, js_body)
        };
        let path = self.dir.join(format!("{plugin}.js"));
        write_private(&path, &src).with_context(|| format!("writing {}", path.display()))?;

        let (tx, rx) = oneshot::channel();
        self.shared
            .waiters
            .lock()
            .unwrap()
            .insert(token.clone(), tx);

        let res = self.load_run_wait(&plugin, &path, rx, timeout).await;

        self.shared.waiters.lock().unwrap().remove(&token);
        let unload = self.unload(&plugin).await; // always, also after timeout/error
        let _ = std::fs::remove_file(&path);

        let report = res?;
        if let Err(e) = unload {
            bail!("unloadScript({plugin}) failed: {e}");
        }
        if report["ok"].as_bool() == Some(true) {
            Ok(report.get("result").cloned().unwrap_or(Value::Null))
        } else {
            Err(anyhow!(
                "kwin script `{name}` failed: {}",
                report["error"].as_str().unwrap_or("unknown error")
            ))
        }
    }

    async fn load_run_wait(
        &self,
        plugin: &str,
        path: &Path,
        rx: oneshot::Receiver<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let id: i32 = self
            .conn
            .call_method(
                Some(KWIN),
                "/Scripting",
                Some(SCRIPTING_IFACE),
                "loadScript",
                &(path.to_string_lossy().as_ref(), plugin),
            )
            .await
            .context("loadScript")?
            .body()
            .deserialize()?;
        if id < 0 {
            bail!("loadScript returned {id} for {plugin}");
        }
        // Plasma 6: run() on this script only; never Scripting.start() (it starts everyone's scripts).
        self.conn
            .call_method(
                Some(KWIN),
                format!("/Scripting/Script{id}"),
                Some("org.kde.kwin.Script"),
                "run",
                &(),
            )
            .await
            .context("Script.run")?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(_)) => bail!("report channel closed for {plugin}"),
            Err(_) => {
                bail!("timeout ({timeout:?}) waiting for the report of script {plugin}")
            }
        }
    }

    async fn unload(&self, plugin: &str) -> Result<()> {
        // Returns false if it was not loaded (e.g. loadScript failed): not an error.
        let _: bool = self
            .conn
            .call_method(
                Some(KWIN),
                "/Scripting",
                Some(SCRIPTING_IFACE),
                "unloadScript",
                &(plugin,),
            )
            .await?
            .body()
            .deserialize()?;
        Ok(())
    }

    async fn typed<T: DeserializeOwned>(
        &self,
        name: &str,
        body: &str,
        params: &Value,
    ) -> Result<T> {
        let v = self.run_script_with(name, body, params).await?;
        serde_json::from_value(v).with_context(|| format!("unexpected result shape from `{name}`"))
    }

    /// All outputs with geometry and work area.
    pub async fn outputs(&self) -> Result<Vec<OutputInfo>> {
        self.typed("outputs", js::BODY_OUTPUTS, &Value::Null).await
    }

    /// All windows matching the full identity guard (read-only; may be 0, 1 or more).
    pub async fn find(&self, sel: &WindowSelector) -> Result<Vec<WindowRef>> {
        sel.validate()?;
        self.typed("find", js::BODY_FIND, &selector_params(sel, json!({})))
            .await
    }

    /// Frame geometry of the window matching each selector, in one script (`None` where not
    /// exactly one window matches). Read-only; used to cascade a new PiP away from the others.
    pub async fn geometries(&self, sels: &[WindowSelector]) -> Result<Vec<Option<Rect>>> {
        for s in sels {
            s.validate()?;
        }
        self.typed("geometries", js::BODY_GEOMETRIES, &json!({ "sels": sels }))
            .await
    }

    /// Frame geometry of the single matching window (error unless exactly one matches).
    pub async fn window_geometry(&self, sel: &WindowSelector) -> Result<Rect> {
        Ok(self.window_state(sel).await?.geometry)
    }

    /// uuid, frame geometry and keepAbove of the single matching window (read-only).
    pub async fn window_state(&self, sel: &WindowSelector) -> Result<PlacedWindow> {
        sel.validate()?;
        self.typed(
            "geometry",
            js::BODY_GEOMETRY,
            &selector_params(sel, json!({})),
        )
        .await
    }

    /// Move/resize the single matching window to `rect` (frame geometry) and set keepAbove.
    /// Returns what KWin reports after the move (the compositor may adjust size constraints).
    pub async fn place(
        &self,
        sel: &WindowSelector,
        rect: Rect,
        keep_above: bool,
    ) -> Result<PlacedWindow> {
        sel.validate()?;
        let params = selector_params(sel, json!({ "rect": rect, "keep_above": keep_above }));
        self.typed("place", js::BODY_PLACE, &params).await
    }

    /// Place a window that is about to appear: as soon as exactly one window matches `sel` (now,
    /// or when KWin adds it) move it to `rect`, set keepAbove, and if KWin made it the active
    /// window, re-activate `prev_uuid` (the window that was active before the caller created its
    /// window; nothing else is ever activated). Start this **before** creating the window.
    pub async fn place_when_mapped(
        &self,
        sel: &WindowSelector,
        rect: Rect,
        keep_above: bool,
        prev_uuid: Option<&str>,
        timeout: Duration,
    ) -> Result<MappedPlacement> {
        sel.validate()?;
        let params = selector_params(
            sel,
            json!({ "rect": rect, "keep_above": keep_above, "prev_uuid": prev_uuid }),
        );
        let v = self
            .run_script_deferred("place-mapped", js::BODY_PLACE_WHEN_MAPPED, &params, timeout)
            .await?;
        serde_json::from_value(v).context("unexpected result shape from `place-mapped`")
    }

    /// Clear keepAbove on the single matching window, optionally restoring a geometry.
    pub async fn unplace(
        &self,
        sel: &WindowSelector,
        restore: Option<Rect>,
    ) -> Result<PlacedWindow> {
        sel.validate()?;
        self.typed(
            "unplace",
            js::BODY_UNPLACE,
            &selector_params(sel, json!({ "rect": restore })),
        )
        .await
    }

    /// The window KWin considers active (read-only), if any.
    pub async fn active_window(&self) -> Result<Option<WindowRef>> {
        self.typed("active", js::BODY_ACTIVE, &Value::Null).await
    }

    /// Activate the window with this internal UUID. Callers must only pass UUIDs of windows they own.
    pub async fn activate(&self, uuid: &str) -> Result<WindowRef> {
        self.typed("activate", js::BODY_ACTIVATE, &json!({ "uuid": uuid }))
            .await
    }
}

fn write_private(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(content.as_bytes())
}

fn name_error(e: zbus::Error) -> anyhow::Error {
    match e {
        zbus::Error::NameTaken => anyhow!(
            "D-Bus name {AGENT_NAME} is already owned by another process in this session \
             (another WindowBridge agent running?)"
        ),
        e => anyhow!("cannot own D-Bus name {AGENT_NAME}: {e}"),
    }
}
