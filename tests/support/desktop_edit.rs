use serde_json::Value;
use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

// POST /edits returns 202. The desktop publishes the revision before it
// persists the turn's final status. Wait for both writes before taking a
// byte snapshot to check that a subsequent MCP conflict changed nothing.
pub fn wait_for_completion(path: &Path, accepted: &Value) -> Value {
    let id = accepted["turns"].as_array().unwrap().last().unwrap()["id"]
        .as_str()
        .expect("desktop edit turn id");
    let started = Instant::now();
    loop {
        let bytes = fs::read(path).expect("read project.json");
        let manifest: Value = serde_json::from_slice(&bytes).expect("parse project.json");
        let turn = manifest["turns"].as_array().unwrap().last().unwrap();
        assert_eq!(turn["id"], id, "unexpected turn during desktop edit");
        if turn["status"] != "running" {
            assert_eq!(turn["status"], "done", "desktop edit failed: {turn}");
            assert!(turn["revision"].is_string());
            assert_eq!(turn["revision"], manifest["current"]);
            return manifest;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "desktop edit timed out: {turn}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}
