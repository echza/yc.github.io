//! Long-lived helper the GUI starts once through pkexec, so that the user
//! authenticates a single time. Speaks JSON lines on stdin/stdout.
//!
//! In:  {"id":1,"args":["versions","/vault"],"password":"..."} or {"id":1,"control":"cancel"}
//! Out: {"id":1,"event":{...}} and finally {"id":1,"exit":0}
use anyhow::Result;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Deserialize)]
struct Request {
    id: u64,
    #[serde(default)]
    args: Vec<String>,
    password: Option<String>,
    control: Option<String>,
}

pub fn run() -> Result<()> {
    let exe = std::env::current_exe()?;
    let inputs: Arc<Mutex<HashMap<u64, ChildStdin>>> = Default::default();
    let say = |s: String| {
        let mut o = std::io::stdout().lock();
        let _ = writeln!(o, "{s}").and_then(|_| o.flush());
    };
    say(serde_json::json!({ "ready": true, "root": sectora_core::util::is_root() }).to_string());
    let mut threads = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(r) = serde_json::from_str::<Request>(&line?) else { continue };
        if let Some(c) = r.control {
            if let Some(i) = inputs.lock().unwrap().get_mut(&r.id) {
                let _ = writeln!(i, "{c}");
            }
            continue;
        }
        let mut cmd = Command::new(&exe);
        cmd.arg("--json");
        if r.password.is_some() {
            cmd.arg("--password-stdin");
        }
        let id = r.id;
        let child = cmd.args(&r.args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                say(serde_json::json!({ "id": id, "event": { "type": "error", "text": e.to_string() } }).to_string());
                say(serde_json::json!({ "id": id, "exit": 1 }).to_string());
                continue;
            }
        };
        let mut i = child.stdin.take().unwrap();
        if let Some(p) = r.password {
            let _ = writeln!(i, "{p}");
        }
        inputs.lock().unwrap().insert(id, i);
        let inputs = inputs.clone();
        threads.push(std::thread::spawn(move || {
            for l in BufReader::new(child.stdout.take().unwrap()).lines().map_while(|l| l.ok()) {
                if l.starts_with('{') {
                    say(format!("{{\"id\":{id},\"event\":{l}}}"));
                }
            }
            let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
            inputs.lock().unwrap().remove(&id);
            say(serde_json::json!({ "id": id, "exit": code }).to_string());
        }));
    }
    // The GUI is gone: unmount views and let backups stop at a resumable point.
    for i in inputs.lock().unwrap().values_mut() {
        let _ = writeln!(i, "cancel");
    }
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}
