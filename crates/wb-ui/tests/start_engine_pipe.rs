//! `windowbridge-ui --do start-engine` must reach EOF on its stdout/stderr pipes while the
//! engine it started is still alive (the engine must not inherit the pipe handles).

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Fake engine: `status` answers while `running` exists; `guardian`/`agent` mark it running and
/// then stay alive for ~5 s (self-terminating, nothing to clean up).
fn fake_engine(dir: &std::path::Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let p = dir.join("fake.cmd");
        std::fs::write(
            &p,
            "@echo off\r\nset D=%~dp0\r\nif \"%1\"==\"status\" goto st\r\n\
             if \"%1\"==\"guardian\" goto run\r\nif \"%1\"==\"agent\" goto run\r\n\
             echo {\"ok\":true}\r\nexit /b 0\r\n\
             :run\r\necho x > \"%D%running\"\r\nping -n 6 127.0.0.1 >nul\r\nexit /b 0\r\n\
             :st\r\nif exist \"%D%running\" (echo {\"ok\":true,\"agent_pid\":1,\"peers\":[],\"leases\":[]}& exit /b 0)\r\n\
             echo {\"ok\":false,\"error\":\"no engine\"}\r\nexit /b 1\r\n",
        )
        .unwrap();
        p
    }
    #[cfg(not(windows))]
    {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("fake.sh");
        let tmp = dir.join("fake.sh.tmp");
        let mut f = std::fs::File::create(&tmp).unwrap();
        f.write_all(
            "#!/bin/sh\nD=$(dirname \"$0\")\ncase \"$1\" in\n\
             status) if [ -f \"$D/running\" ]; then echo '{\"ok\":true,\"agent_pid\":1,\"peers\":[],\"leases\":[]}'; exit 0; fi; echo '{\"ok\":false,\"error\":\"no engine\"}'; exit 1;;\n\
             guardian|agent) touch \"$D/running\"; sleep 5;;\n\
             *) echo '{\"ok\":true}';;\nesac\n"
                .as_bytes(),
        )
        .unwrap();
        f.sync_all().unwrap();
        drop(f);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, &p).unwrap();
        p
    }
}

#[test]
fn start_engine_output_reaches_eof_while_engine_lives() {
    let d = tempfile::tempdir().unwrap();
    let engine = fake_engine(d.path());
    let t0 = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_windowbridge-ui"))
        .args(["--do", "start-engine", "--config-dir"])
        .arg(d.path().join("cfg"))
        .env("WB_ENGINE_EXE", &engine)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = child.stderr.take().unwrap();
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
    });
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    err_t.join().unwrap();
    let took = t0.elapsed();
    let st = child.wait().unwrap();
    assert!(st.success(), "exit {st:?}, output: {out}");
    assert!(out.contains("\"started\":true"), "{out}");
    assert!(
        took < Duration::from_secs(3),
        "pipes stayed open for {took:?} (engine inherited them)"
    );
    // The fake engine ends itself after about 5 s; let it finish before the temp dir goes.
    std::thread::sleep(Duration::from_secs(6).saturating_sub(took));
}
