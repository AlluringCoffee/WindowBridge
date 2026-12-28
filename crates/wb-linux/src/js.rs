//! Generation of KWin scripts. All inserted data is JSON-encoded (never string-spliced).
use crate::types::WindowSelector;
use serde::Serialize;

/// JSON literal that is also safe inside any JS source (escapes U+2028/2029).
pub(crate) fn js_lit<T: Serialize + ?Sized>(v: &T) -> String {
    serde_json::to_string(v)
        .expect("serialisable")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Plugin names / file stems: `[A-Za-z0-9_-]` only.
pub fn sanitize_plugin_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    if s.is_empty() { "script".into() } else { s }
}

/// Helpers prepended to every script. `WB_MATCHES`/`WB_ONE` are the identity guard.
const PRELUDE: &str = r#"
function WB_REPORT(o) { o.token = WB_TOKEN; callDBus("io.windowbridge.Agent", "/io/windowbridge/Agent", "io.windowbridge.Agent", "Report", "script", JSON.stringify(o)); }
function WB_RECT(r) { return { x: Math.round(r.x), y: Math.round(r.y), width: Math.round(r.width), height: Math.round(r.height) }; }
function WB_CLASS(w) { return String(w.resourceClass || ""); }
function WB_REF(w) { return { uuid: w.internalId.toString(), pid: w.pid, caption: String(w.caption), resource_class: WB_CLASS(w) }; }
// Identity guard: pid AND (resourceClass OR desktopFileName) AND caption prefix, all required.
function WB_MATCHES(sel) {
  var want = String(sel.resource_class_or_app_id).toLowerCase(), out = [];
  var l = workspace.windowList();
  for (var i = 0; i < l.length; i++) {
    var w = l[i];
    if (w.pid !== sel.pid) continue;
    if (WB_CLASS(w).toLowerCase() !== want && String(w.desktopFileName || "").toLowerCase() !== want) continue;
    if (String(w.caption).indexOf(sel.caption_prefix) !== 0) continue;
    out.push(w);
  }
  return out;
}
// Exactly one match or throw.
function WB_ONE(sel) {
  if (!sel.pid || !sel.resource_class_or_app_id || !sel.caption_prefix) throw new Error("incomplete selector");
  var m = WB_MATCHES(sel);
  if (m.length === 0) throw new Error("no window matches selector");
  if (m.length > 1) throw new Error("selector matches " + m.length + " windows");
  return m[0];
}
function WB_BY_UUID(uuid) {
  var l = workspace.windowList();
  for (var i = 0; i < l.length; i++) { if (l[i].internalId.toString() === uuid) return l[i]; }
  throw new Error("no window with that uuid");
}
"#;

/// Wrap `body` (function-body JS that may `return` a JSON-able value) so it reports
/// `{token, ok, result|error}` through `callDBus`. `params` is exposed as the JS variable `P`.
pub fn wrap_script(token: &str, params: &serde_json::Value, body: &str) -> String {
    format!(
        "var WB_TOKEN = {token};\nvar P = {params};\n{PRELUDE}\n\
         (function () {{\n\
           var res;\n\
           try {{ res = {{ ok: true, result: (function () {{\n{body}\n}})() }}; if (res.result === undefined) res.result = null; }}\n\
           catch (e) {{ res = {{ ok: false, error: String(e && e.message ? e.message : e) }}; }}\n\
           WB_REPORT(res);\n\
         }})();\n",
        token = js_lit(token),
        params = js_lit(params),
    )
}

/// Like [`wrap_script`] for scripts that answer **later** (from a KWin signal handler): `body`
/// must eventually call `WB_RESOLVE(value)` or `WB_REJECT(error)`; the first call wins and a
/// synchronous throw rejects. The caller unloads the script after the answer (or its timeout),
/// which also disconnects every signal handler the script made.
pub fn wrap_script_deferred(token: &str, params: &serde_json::Value, body: &str) -> String {
    format!(
        "var WB_TOKEN = {token};\nvar P = {params};\n{PRELUDE}\n\
         var WB_DONE = false;\n\
         function WB_RESOLVE(v) {{ if (WB_DONE) return; WB_DONE = true; WB_REPORT({{ ok: true, result: (v === undefined ? null : v) }}); }}\n\
         function WB_REJECT(e) {{ if (WB_DONE) return; WB_DONE = true; WB_REPORT({{ ok: false, error: String(e && e.message ? e.message : e) }}); }}\n\
         (function () {{\n\
           try {{ (function () {{\n{body}\n}})(); }}\n\
           catch (e) {{ WB_REJECT(e); }}\n\
         }})();\n",
        token = js_lit(token),
        params = js_lit(params),
    )
}

/// Parameters for the selector-based helpers: `P.sel` plus the keys of `extra`.
pub(crate) fn selector_params(sel: &WindowSelector, extra: serde_json::Value) -> serde_json::Value {
    let mut v = serde_json::json!({ "sel": sel });
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in e {
            o.insert(k.clone(), val.clone());
        }
    }
    v
}

pub(crate) const BODY_FIND: &str = r#"
return WB_MATCHES(P.sel).map(WB_REF);
"#;

pub(crate) const BODY_GEOMETRY: &str = r#"
var w = WB_ONE(P.sel);
return { uuid: w.internalId.toString(), geometry: WB_RECT(w.frameGeometry), keep_above: !!w.keepAbove };
"#;

pub(crate) const BODY_GEOMETRIES: &str = r#"
var out = [];
for (var i = 0; i < P.sels.length; i++) {
  var m = WB_MATCHES(P.sels[i]);
  out.push(m.length === 1 ? WB_RECT(m[0].frameGeometry) : null);
}
return out;
"#;

pub(crate) const BODY_PLACE: &str = r#"
var w = WB_ONE(P.sel);
w.frameGeometry = { x: P.rect.x, y: P.rect.y, width: P.rect.width, height: P.rect.height };
w.keepAbove = !!P.keep_above;
return { uuid: w.internalId.toString(), geometry: WB_RECT(w.frameGeometry), keep_above: !!w.keepAbove };
"#;

pub(crate) const BODY_UNPLACE: &str = r#"
var w = WB_ONE(P.sel);
w.keepAbove = false;
if (P.rect) w.frameGeometry = { x: P.rect.x, y: P.rect.y, width: P.rect.width, height: P.rect.height };
return { uuid: w.internalId.toString(), geometry: WB_RECT(w.frameGeometry), keep_above: !!w.keepAbove };
"#;

pub(crate) const BODY_OUTPUTS: &str = r#"
var out = [], desk = workspace.currentDesktop;
for (var i = 0; i < workspace.screens.length; i++) {
  var o = workspace.screens[i];
  out.push({ name: String(o.name), geometry: WB_RECT(o.geometry),
             work_area: WB_RECT(workspace.clientArea(KWin.MaximizeArea, o, desk)),
             scale: Number(o.devicePixelRatio || 1) });
}
return out;
"#;

pub(crate) const BODY_ACTIVE: &str = r#"
var w = workspace.activeWindow;
return w ? WB_REF(w) : null;
"#;

/// Deferred: place the matching window as soon as it exists (now, or on `windowAdded`), set
/// keepAbove and, if KWin activated it, hand focus back to `P.prev_uuid` (the window that was
/// active before the caller created its window; never any other window).
pub(crate) const BODY_PLACE_WHEN_MAPPED: &str = r#"
function ours(w) {
  if (!w || w.pid !== P.sel.pid) return false;
  var want = String(P.sel.resource_class_or_app_id).toLowerCase();
  if (WB_CLASS(w).toLowerCase() !== want && String(w.desktopFileName || "").toLowerCase() !== want) return false;
  return String(w.caption).indexOf(P.sel.caption_prefix) === 0;
}
function prevWindow() {
  if (!P.prev_uuid) return null;
  var l = workspace.windowList();
  for (var i = 0; i < l.length; i++) { if (l[i].internalId.toString() === P.prev_uuid) return l[i]; }
  return null;
}
function place(w) {
  w.frameGeometry = { x: P.rect.x, y: P.rect.y, width: P.rect.width, height: P.rect.height };
  w.keepAbove = !!P.keep_above;
  var stole = workspace.activeWindow === w, handed = false, prev = prevWindow();
  if (stole && prev && prev !== w) { workspace.activeWindow = prev; handed = true; }
  var a = workspace.activeWindow;
  WB_RESOLVE({ uuid: w.internalId.toString(), geometry: WB_RECT(w.frameGeometry), keep_above: !!w.keepAbove,
               stole_focus: stole, handed_back: handed, prev: prev ? WB_REF(prev) : null,
               active_after: a ? WB_REF(a) : null });
}
var m = WB_MATCHES(P.sel);
if (m.length > 1) throw new Error("selector matches " + m.length + " windows");
if (m.length === 1) {
  place(m[0]);
} else {
  workspace.windowAdded.connect(function (w) {
    try { if (ours(w)) place(w); } catch (e) { WB_REJECT(e); }
  });
}
"#;

pub(crate) const BODY_ACTIVATE: &str = r#"
var w = WB_BY_UUID(P.uuid);
workspace.activeWindow = w;
return WB_REF(w);
"#;

/// One global shortcut registered by the persistent script (`registerShortcut` in KWin).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    /// KWin/kglobalaccel action name, e.g. `WindowBridgeReturnRight`.
    pub name: String,
    /// Human text shown in System Settings.
    pub text: String,
    /// Qt key sequence, e.g. `Meta+Shift+Alt+Right`.
    pub keys: String,
    /// Reported as `key` in the `hotkey` event (`Left` / `Right`).
    pub arrow: String,
    /// Reported as `action` in the `hotkey` event: `return` (give a PiP back) or `teleport`
    /// (pull the origin peer's foreground window here).
    pub action: String,
}

/// Qt key sequence for `<MODS>+<arrow>`: tokens `win`/`super`/`meta` (= Meta), `ctrl`/`control`,
/// `alt`, `shift`; any order and case. At least one modifier is required.
pub fn key_sequence(mods: &str, arrow: &str) -> Result<String, String> {
    let (mut meta, mut ctrl, mut alt, mut shift) = (false, false, false, false);
    for tok in mods.split('+').map(|t| t.trim().to_ascii_lowercase()) {
        match tok.as_str() {
            "win" | "super" | "meta" => meta = true,
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            other => {
                return Err(format!(
                    "unknown modifier {other:?} (win/super/meta, ctrl, alt, shift)"
                ));
            }
        }
    }
    if !(meta || ctrl || alt || shift) {
        return Err("at least one modifier is required".into());
    }
    let mut parts = Vec::new();
    for (on, n) in [
        (meta, "Meta"),
        (ctrl, "Ctrl"),
        (alt, "Alt"),
        (shift, "Shift"),
    ] {
        if on {
            parts.push(n);
        }
    }
    parts.push(arrow);
    Ok(parts.join("+"))
}

/// The persistent shortcuts script: registers every shortcut once; the callback reports
/// `hotkey` with the pressed arrow and the active window (string arguments only). Also watches
/// interactive drags of WindowBridge's own PiP windows (`io.windowbridge.pip.lease_*` only;
/// unrelated windows are never inspected or reported) and reports `pip_drag` on drag finish so
/// dragging a PiP back across the edge facing its home PC returns the window.
pub fn shortcuts_script(shortcuts: &[Shortcut]) -> String {
    let mut s = String::from(
        "function WB_HK(key, action) {
           var w = workspace.activeWindow, a = null;
           if (w) { a = { pid: w.pid, resourceClass: String(w.resourceClass || \"\"), desktopFileName: String(w.desktopFileName || \"\"), caption: String(w.caption), internalId: w.internalId.toString() }; }
           callDBus(\"io.windowbridge.Agent\", \"/io/windowbridge/Agent\", \"io.windowbridge.Agent\", \"Report\", \"hotkey\", JSON.stringify({ key: key, action: action, active: a }));
         }
",
    );
    for sc in shortcuts {
        s.push_str(&format!(
            "registerShortcut({}, {}, {}, function () {{ WB_HK({}, {}); }});
",
            js_lit(&sc.name),
            js_lit(&sc.text),
            js_lit(&sc.keys),
            js_lit(&sc.arrow),
            js_lit(&sc.action),
        ));
    }
    s.push_str(
        "function WB_PIP_APP(w) {
           if (!w) return \"\";
           var d = String(w.desktopFileName || \"\");
           if (d.toLowerCase().indexOf(\"io.windowbridge.pip.lease_\") === 0) return d;
           var c = String(w.resourceClass || \"\");
           if (c.toLowerCase().indexOf(\"io.windowbridge.pip.lease_\") === 0) return c;
           return \"\";
         }
         function WB_DESKTOP_BOUNDS() {
           var sc = workspace.screens;
           if (!sc || sc.length === 0) return [0, 0, 1920, 1080];
           var minX = sc[0].geometry.x, minY = sc[0].geometry.y;
           var maxX = minX + sc[0].geometry.width, maxY = minY + sc[0].geometry.height;
           for (var i = 1; i < sc.length; i++) {
             var g = sc[i].geometry;
             if (g.x < minX) minX = g.x;
             if (g.y < minY) minY = g.y;
             if (g.x + g.width > maxX) maxX = g.x + g.width;
             if (g.y + g.height > maxY) maxY = g.y + g.height;
           }
           return [Math.round(minX), Math.round(minY), Math.round(maxX - minX), Math.round(maxY - minY)];
         }
         var WB_PIP_HOOKED = {}, WB_PIP_DRAG = {};
         function WB_UNHOOK_PIP(w) {
           if (!w || !w.internalId) return;
           var id = w.internalId.toString();
           delete WB_PIP_HOOKED[id];
           delete WB_PIP_DRAG[id];
         }
         function WB_HOOK_PIP(w) {
           var app = WB_PIP_APP(w);
           if (!app || !w.internalId) return;
           var id = w.internalId.toString();
           if (WB_PIP_HOOKED[id]) return;
           WB_PIP_HOOKED[id] = true;
           if (w.interactiveMoveResizeStarted) w.interactiveMoveResizeStarted.connect(function () {
             var g = w.frameGeometry;
             WB_PIP_DRAG[id] = [Math.round(g.x), Math.round(g.y), Math.round(g.width), Math.round(g.height)];
           });
           if (w.interactiveMoveResizeFinished) w.interactiveMoveResizeFinished.connect(function () {
             var old = WB_PIP_DRAG[id];
             delete WB_PIP_DRAG[id];
             if (!old) return;
             var g = w.frameGeometry, cur = [Math.round(g.x), Math.round(g.y), Math.round(g.width), Math.round(g.height)];
             var c = workspace.cursorPos;
             var cursor = c ? [Math.round(c.x), Math.round(c.y)] : null;
             callDBus(\"io.windowbridge.Agent\", \"/io/windowbridge/Agent\", \"io.windowbridge.Agent\", \"Report\", \"pip_drag\", JSON.stringify({ appId: app, old: old, cur: cur, cursor: cursor, desktop: WB_DESKTOP_BOUNDS() }));
           });
         }
         var wbList = workspace.windowList();
         for (var wi = 0; wi < wbList.length; wi++) WB_HOOK_PIP(wbList[wi]);
         workspace.windowAdded.connect(WB_HOOK_PIP);
         if (workspace.windowRemoved) workspace.windowRemoved.connect(WB_UNHOOK_PIP);
",
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NASTY: &str = "a\"b\\c\n</script>\u{2028}'`${x}";

    #[test]
    fn literals_roundtrip_and_escape_line_separators() {
        let lit = js_lit(NASTY);
        assert!(!lit.contains('\u{2028}'));
        assert!(!lit.contains('\n'));
        let back: String = serde_json::from_str(&lit.replace("\\u2028", "\u{2028}")).unwrap();
        assert_eq!(back, NASTY);
    }

    #[test]
    fn wrap_embeds_token_and_params_as_json() {
        let params = json!({ "sel": { "caption_prefix": NASTY } });
        let js = wrap_script("tok\"en", &params, "return 1;");
        assert!(js.starts_with("var WB_TOKEN = \"tok\\\"en\";\nvar P = "));
        let line = js.lines().nth(1).unwrap();
        let lit = line
            .strip_prefix("var P = ")
            .unwrap()
            .strip_suffix(';')
            .unwrap();
        let back: serde_json::Value =
            serde_json::from_str(&lit.replace("\\u2028", "\u{2028}")).unwrap();
        assert_eq!(back, params);
        assert!(js.contains("return 1;"));
        assert!(js.contains("WB_REPORT(res)"));
        // Nothing user-controlled is spliced raw: the nasty text never appears unescaped.
        assert!(!js.contains("a\"b"));
    }

    #[test]
    fn identity_guard_present_in_selector_scripts() {
        for b in [BODY_FIND, BODY_GEOMETRY, BODY_PLACE, BODY_UNPLACE] {
            assert!(b.contains("P.sel"));
        }
        // The batched geometry read is read-only and applies the same guard to every selector.
        assert!(BODY_GEOMETRIES.contains("WB_MATCHES(P.sels[i])"));
        assert!(BODY_GEOMETRIES.contains("m.length === 1"));
        assert!(!BODY_GEOMETRIES.contains("frameGeometry ="));
        assert!(!BODY_GEOMETRIES.contains("activeWindow"));
        for b in [BODY_GEOMETRY, BODY_PLACE, BODY_UNPLACE] {
            assert!(
                b.contains("WB_ONE"),
                "mutating scripts must require exactly one match"
            );
        }
        // The deferred placement checks pid, class/app id and caption on both paths, refuses
        // several matches and only ever activates the recorded previous window.
        let b = BODY_PLACE_WHEN_MAPPED;
        assert!(b.contains("WB_MATCHES(P.sel)") && b.contains("m.length > 1"));
        assert!(b.contains("w.pid !== P.sel.pid") && b.contains("caption_prefix"));
        assert!(b.contains("P.prev_uuid"));
        assert_eq!(b.matches("activeWindow = ").count(), 1);
        assert!(b.contains("workspace.activeWindow = prev;"));
        assert!(PRELUDE.contains("w.pid !== sel.pid"));
        assert!(PRELUDE.contains("desktopFileName"));
        assert!(PRELUDE.contains("caption_prefix"));
    }

    #[test]
    fn deferred_wrapper_resolves_once() {
        let js = wrap_script_deferred("t", &json!({}), "WB_RESOLVE(1);");
        assert!(js.contains("function WB_RESOLVE(v) { if (WB_DONE) return;"));
        assert!(js.contains("catch (e) { WB_REJECT(e); }"));
        assert!(js.contains("WB_RESOLVE(1);"));
    }

    #[test]
    fn selector_params_serialise() {
        let sel = WindowSelector::new(42, "wb-testpattern", "wb-m4a");
        let p = selector_params(&sel, json!({ "keep_above": true }));
        assert_eq!(
            p,
            json!({ "sel": { "pid": 42, "resource_class_or_app_id": "wb-testpattern", "caption_prefix": "wb-m4a" },
                    "keep_above": true })
        );
    }

    #[test]
    fn selector_validation_rejects_partial() {
        assert!(WindowSelector::new(1, "c", "p").validate().is_ok());
        assert!(WindowSelector::new(0, "c", "p").validate().is_err());
        assert!(WindowSelector::new(1, "", "p").validate().is_err());
        assert!(WindowSelector::new(1, "c", "").validate().is_err());
    }

    #[test]
    fn plugin_names_are_sanitised() {
        assert_eq!(sanitize_plugin_name("a/b c\"d"), "a_b_c_d");
        assert_eq!(sanitize_plugin_name(""), "script");
    }

    #[test]
    fn key_sequences() {
        assert_eq!(
            key_sequence("win+shift+alt", "Right").unwrap(),
            "Meta+Alt+Shift+Right"
        );
        assert_eq!(
            key_sequence("Super+CTRL", "Left").unwrap(),
            "Meta+Ctrl+Left"
        );
        assert!(key_sequence("", "Right").is_err());
        assert!(key_sequence("hyper", "Right").is_err());
    }

    #[test]
    fn shortcuts_script_registers_each() {
        let ret = Shortcut {
            name: "WindowBridgeReturnRight".into(),
            text: "WindowBridge: return".into(),
            keys: "Meta+Alt+Shift+Right".into(),
            arrow: "Right".into(),
            action: "return".into(),
        };
        let pull = Shortcut {
            name: "WindowBridgeTeleportLeft".into(),
            text: "WindowBridge: teleport".into(),
            keys: "Meta+Alt+Shift+Left".into(),
            arrow: "Left".into(),
            action: "teleport".into(),
        };
        let js = shortcuts_script(&[ret, pull]);
        assert!(js.contains(
            "registerShortcut(\"WindowBridgeReturnRight\", \"WindowBridge: return\", \"Meta+Alt+Shift+Right\", function () { WB_HK(\"Right\", \"return\"); });"
        ));
        assert!(js.contains(
            "registerShortcut(\"WindowBridgeTeleportLeft\", \"WindowBridge: teleport\", \"Meta+Alt+Shift+Left\", function () { WB_HK(\"Left\", \"teleport\"); });"
        ));
        assert!(js.contains("\"Report\", \"hotkey\""));
        assert!(js.contains("action: action"));
        // M7: the per-lease PiP app id is reported, so the focused PiP is found without titles.
        assert!(js.contains("desktopFileName: String(w.desktopFileName"));
        // PiP drag-to-return watcher only hooks WindowBridge PiP windows and cleans up on removal.
        assert!(js.contains("io.windowbridge.pip.lease_"));
        assert!(js.contains("toLowerCase().indexOf(\"io.windowbridge.pip.lease_\")"));
        assert!(js.contains("interactiveMoveResizeStarted"));
        assert!(js.contains("interactiveMoveResizeFinished"));
        assert!(js.contains("windowRemoved"));
        assert!(js.contains("delete WB_PIP_HOOKED[id]"));
        assert!(js.contains("\"Report\", \"pip_drag\""));
    }
}
