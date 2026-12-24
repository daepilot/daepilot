//! All of the daemon at a glance, for the user: what `daepilot status` prints and the dashboard shows.

use serde_json::{Value, json};

/// `call` asks the daemon as the command line. No prompt, no answer and no key is in it.
pub fn overview<E>(mut call: impl FnMut(&str) -> Result<Value, E>) -> Result<Value, E> {
    let daemon = call("daemon.status")?;
    let programs = call("process.count")?;
    let mut apps = call("app.list")?["apps"].take();
    for a in apps.as_array_mut().into_iter().flatten() {
        let running = programs["running"][a["app"].as_str().unwrap_or("")].as_u64();
        a["programs"] = json!(running.unwrap_or(0));
    }
    let remote = call("remote.status")?["remote"].take();
    Ok(json!({
        "daemon": daemon,
        "apps": apps,
        "tasks": call("task.all")?["tasks"].take(),
        "usage": call("task.usage")?["usage"].take(),
        "devices": call("device.list")?["devices"].take(),
        "remote": { "enabled": remote["enabled"], "lan": remote["lan"], "relay": remote["relay"] },
    }))
}
