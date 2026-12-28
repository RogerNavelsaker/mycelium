use std::{
    fs,
    thread,
    time::Duration,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn workspace() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "mycelium-cli-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

fn run(dir: &PathBuf, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mycelium"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

#[test]
fn init_build_queries_and_machine_output_work() {
    let dir = workspace();
    fs::write(dir.join(".gitignore"), "target/\n").unwrap();
    let init = run(&dir, &["init", "--json"]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(dir.join(".mycelium").is_dir());
    let ignore = fs::read_to_string(dir.join(".gitignore")).unwrap();
    assert!(ignore.contains(".mycelium/index.db"));
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(
        dir.join("notes/a.md"),
        "---\ntags: [shared, alpha]\n---\n#topic\n",
    )
    .unwrap();
    fs::write(dir.join("notes/b.md"), "#shared #alpha\n").unwrap();
    fs::write(dir.join("notes/c.md"), "#shared #beta\n").unwrap();
    fs::write(dir.join("notes/d.md"), "#solo\n").unwrap();
    fs::write(dir.join("notes/index.md"), "#shared #maponly\n").unwrap();
    fs::write(
        dir.join("notes/records.jsonl"),
        "{\"id\":\"json-note\",\"concepts\":[\"shared\",\"jsonconcept\"]}\n",
    )
    .unwrap();
    let build = run(&dir, &["--json", "build", "notes"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let response: serde_json::Value = serde_json::from_slice(&build.stdout).unwrap();
    assert_eq!(response["data"]["notes"], 5);
    let graph = fs::read_to_string(dir.join(".mycelium/graph.jsonl")).unwrap();
    assert!(!graph.contains("maponly"));
    assert!(!graph.contains("\"shared\""));
    assert!(dir.join(".mycelium/index.db").exists());
    let neighbors = run(&dir, &["neighbors", "notes/a", "--json"]);
    assert!(
        neighbors.status.success(),
        "{}",
        String::from_utf8_lossy(&neighbors.stderr)
    );
    let neighbors: serde_json::Value = serde_json::from_slice(&neighbors.stdout).unwrap();
    assert!(
        neighbors["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == "notes/b")
    );
    let concepts = run(&dir, &["concepts", "--limit", "1", "--robot"]);
    assert!(
        concepts.status.success(),
        "{}",
        String::from_utf8_lossy(&concepts.stderr)
    );
    let concepts: serde_json::Value = serde_json::from_slice(&concepts.stdout).unwrap();
    assert_eq!(concepts["data"][0]["concept"], "alpha");
    let status = run(&dir, &["status", "--format", "json"]);
    assert!(status.status.success());
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["data"]["notes"], 5);
    let doctor = run(&dir, &["doctor", "--json"]);
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doctor: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(doctor["data"]["store_root_exists"], true);
    assert_eq!(doctor["data"]["lock_writable"], true);
    assert_eq!(doctor["data"]["index_fresh"], true);
    assert_eq!(doctor["data"]["schema_version"], 1);
    let toon = run(&dir, &["--format", "toon", "status"]);
    assert!(
        toon.status.success(),
        "{}",
        String::from_utf8_lossy(&toon.stderr)
    );
    let toon = String::from_utf8(toon.stdout).unwrap();
    assert!(toon.contains("ok: true"));
    assert!(toon.contains("data:"));
    assert!(toon.contains("notes: 5"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn completions_generate_requested_shell_script() {
    let dir = workspace();
    let output = run(&dir, &["completions", "bash"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let script = String::from_utf8(output.stdout).unwrap();
    assert!(script.contains("mycelium"));
    assert!(script.contains("doctor"));
    assert!(script.contains("completions"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn corrupt_index_database_is_rebuilt() {
    let dir = workspace();
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/a.md"), "#alpha\n").unwrap();
    let first = run(&dir, &["build", "notes"]);
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));

    fs::write(dir.join(".mycelium/index.db"), b"corrupt database").unwrap();
    let rebuilt = run(&dir, &["build", "notes"]);
    assert!(rebuilt.status.success(), "{}", String::from_utf8_lossy(&rebuilt.stderr));
    let status = run(&dir, &["status", "--format", "json"]);
    assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn build_waits_for_advisory_lock_contention() {
    let dir = workspace();
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/a.md"), "#alpha\n").unwrap();

    let lock = rhizome::lock::FileLock::acquire(
        dir.join(".mycelium/index.lock"),
        rhizome::lock::LockMode::Exclusive,
        Duration::from_secs(1),
    ).unwrap();
    let build_dir = dir.clone();
    let build = thread::spawn(move || run(&build_dir, &["build", "notes"]));
    thread::sleep(Duration::from_millis(150));
    assert!(!dir.join(".mycelium/index.db").exists(), "build bypassed held index lock");
    drop(lock);
    let output = build.join().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let _ = fs::remove_dir_all(dir);
}
