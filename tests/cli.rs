use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::Duration,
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
    let init = run(&dir, &["init", "--format", "json"]);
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
    let build = run(&dir, &["--format", "json", "build", "notes"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let response: serde_json::Value = serde_json::from_slice(&build.stdout).unwrap();
    assert_eq!(response["data"]["notes"], 5);
    let graph = fs::read_to_string(dir.join(".mycelium/graph.jsonl")).unwrap();
    assert!(!graph.contains("maponly"));

    assert!(dir.join(".mycelium/index.db").exists());
    let neighbors = run(&dir, &["neighbors", "notes/a", "--format", "json"]);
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
    let doctor = run(&dir, &["doctor", "--format", "json"]);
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
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/a.md"), "#alpha\n").unwrap();
    let first = run(&dir, &["build", "notes"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    fs::write(dir.join(".mycelium/index.db"), b"corrupt database").unwrap();
    let rebuilt = run(&dir, &["build", "notes"]);
    assert!(
        rebuilt.status.success(),
        "{}",
        String::from_utf8_lossy(&rebuilt.stderr)
    );
    let status = run(&dir, &["status", "--format", "json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn build_waits_for_advisory_lock_contention() {
    let dir = workspace();
    let init = run(&dir, &["init"]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/a.md"), "#alpha\n").unwrap();

    let lock = rhizome::lock::FileLock::acquire(
        dir.join(".mycelium/index.lock"),
        rhizome::lock::LockMode::Exclusive,
        Duration::from_secs(1),
    )
    .unwrap();
    let build_dir = dir.clone();
    let build = thread::spawn(move || run(&build_dir, &["build", "notes"]));
    thread::sleep(Duration::from_millis(150));
    assert!(
        !dir.join(".mycelium/index.db").exists(),
        "build bypassed held index lock"
    );
    drop(lock);
    let output = build.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn markdown_graph_and_parity_commands() {
    let dir = workspace();
    assert!(run(&dir, &["init"]).status.success());
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/a.mdx"), "---\ntags:\n  - machine learning\nconcepts:\n  - alpha\n---\n[[b]] `#hidden [[c]]`\n```\n#ignored [[c]]\n```\n").unwrap();
    fs::write(dir.join("notes/b.md"), "#alpha\n").unwrap();
    fs::write(dir.join("notes/c.md"), "#other\n").unwrap();
    fs::write(dir.join("notes/d.md"), "#isolated\n").unwrap();
    let build = run(&dir, &["build", "./notes", "--format", "json"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let graph = fs::read_to_string(dir.join(".mycelium/graph.jsonl")).unwrap();
    assert!(graph.contains("machine learning"));
    assert!(!graph.contains("ignored"));
    assert!(!graph.contains("hidden"));
    assert!(!graph.contains("./notes"));
    let neighbors = run(&dir, &["neighbors", "a", "--all", "--format", "json"]);
    assert!(
        neighbors.status.success(),
        "{}",
        String::from_utf8_lossy(&neighbors.stderr)
    );
    let data: serde_json::Value = serde_json::from_slice(&neighbors.stdout).unwrap();
    assert_eq!(data["data"][0]["id"], "notes/b");
    assert_eq!(data["data"][0]["edge_type"], "concept+wikilink");
    assert!(data["data"][0]["weight"].as_f64().unwrap() > 1.0);
    for args in [
        vec!["path", "a", "b"],
        vec!["health"],
        vec!["cold"],
        vec!["orient"],
        vec!["map"],
    ] {
        let output = run(&dir, &args);
        assert!(
            output.status.success(),
            "{:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        let data: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(data["ok"], true);
    }
    let failure = run(&dir, &["neighbors", "missing", "--format", "json"]);
    assert!(!failure.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&failure.stdout).unwrap()["ok"],
        false
    );
    assert!(run(&dir, &["-V"]).status.success());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn tiny_corpus_keeps_concepts_and_dictionary() {
    let dir = workspace();
    assert!(run(&dir, &["init"]).status.success());
    fs::write(dir.join(".mycelium/concepts.txt"), "machine learning\n").unwrap();
    fs::write(dir.join("one.md"), "Machine learning and #solo\n").unwrap();
    assert!(run(&dir, &["build", "one.md"]).status.success());
    let concepts = run(&dir, &["concepts", "--format", "json"]);
    let data: serde_json::Value = serde_json::from_slice(&concepts.stdout).unwrap();
    let names = data["data"].as_array().unwrap();
    assert!(names.iter().any(|v| v["concept"] == "solo"));
    assert!(names.iter().any(|v| v["concept"] == "machine learning"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn diagnostics_and_jsonl_enrichment() {
    let dir = workspace();
    assert!(run(&dir, &["init"]).status.success());
    fs::write(dir.join(".mycelium/concepts.txt"), "machine learning\n").unwrap();
    fs::write(dir.join("records.jsonl"), concat!(
        "{\"id\":\"a\",\"title\":\"First\",\"tags\":[\"common\"],\"body\":\"Machine learning [[b]] [[missing|label]]\"}\n",
        "{\"id\":\"b\",\"tags\":[\"common\"],\"text\":\"Machine learning\"}\n",
        "{\"id\":\"c\",\"tags\":[\"common\"],\"content\":\"cold\"}\n",
        "{\"id\":\"d\",\"content\":\"cold\"}\n"
    )).unwrap();
    let build = run(&dir, &["build", "records.jsonl", "--format", "json"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stdout)
    );
    let map = run(&dir, &["--format", "json", "map"]);
    let data: serde_json::Value = serde_json::from_slice(&map.stdout).unwrap();
    let notes = data["data"].as_array().unwrap();
    let a = notes.iter().find(|n| n["id"] == "a").unwrap();
    assert_eq!(a["title"], "First");
    assert_eq!(a["path"], "records.jsonl");
    assert!(
        a["concepts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "machine learning")
    );
    assert!(
        a["neighbors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == "b" && n["edge_type"] == "concept+wikilink")
    );
    let orient = run(&dir, &["orient", "--format", "json"]);
    let orient: serde_json::Value = serde_json::from_slice(&orient.stdout).unwrap();
    assert_eq!(orient["data"]["top_hubs"][0]["id"], "a");
    assert_eq!(
        orient["data"]["active_concept_clusters"][0]["concept"],
        "machine learning"
    );
    assert_eq!(orient["data"]["cold_notes"].as_array().unwrap().len(), 2);
    let health = run(&dir, &["--format", "json", "health"]);
    let health: serde_json::Value = serde_json::from_slice(&health.stdout).unwrap();
    assert_eq!(health["data"]["orphan_rate"], 0.5);
    assert_eq!(health["data"]["stopword_pollution"][0]["concept"], "common");
    assert_eq!(health["data"]["broken_wikilinks"][0]["target"], "missing");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn capabilities_are_machine_readable_outside_store() {
    let dir = workspace();
    let output = run(&dir, &["capabilities"]);
    assert!(output.status.success());
    let data: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        data["data"]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "orient")
    );
    assert!(
        data["data"]["global_flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "--format")
    );
    assert_eq!(data["data"]["output"], "rhizome envelope");
    assert!(data["data"]["extras"]["data_schemas"]["orient"].is_object());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn build_from_subdirectory_resolves_relative_path() {
    let dir = workspace();
    let init = run(&dir, &["init"]);
    assert!(init.status.success());

    let sub = dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("note.md"), "#alpha\n#beta\n").unwrap();

    let build = run(&sub, &["build", "note.md", "--format", "json"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let build: serde_json::Value = serde_json::from_slice(&build.stdout).unwrap();
    assert_eq!(build["data"]["notes"], 1);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn missing_note_returns_not_found_exit_code() {
    let dir = workspace();
    assert!(run(&dir, &["init"]).status.success());
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/a.md"), "#alpha\n").unwrap();
    assert!(run(&dir, &["build", "notes"]).status.success());

    let neighbors = run(&dir, &["neighbors", "missing-note", "--format", "json"]);
    assert_eq!(
        neighbors.status.code(),
        Some(rhizome::output::ExitCode::NotFound as i32)
    );
    let body: serde_json::Value = serde_json::from_slice(&neighbors.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"]["code"], "not_found");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn doctor_uses_mycelium_lock_and_reports_contention() {
    let dir = workspace();
    assert!(run(&dir, &["init"]).status.success());

    let doctor = run(&dir, &["doctor", "--format", "json"]);
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(body["data"]["lock_writable"], true);
    assert!(!dir.join(".rhizome.lock").exists());

    let _lock = rhizome::lock::FileLock::acquire(
        &dir.join(".mycelium/index.lock"),
        rhizome::lock::LockMode::Exclusive,
        Duration::from_secs(1),
    )
    .unwrap();
    let contended = run(&dir, &["doctor", "--format", "json"]);
    assert!(
        contended.status.success(),
        "{}",
        String::from_utf8_lossy(&contended.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&contended.stdout).unwrap();
    assert_eq!(body["data"]["lock_writable"], false);
    assert!(!dir.join(".rhizome.lock").exists());

    drop(_lock);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn adjacent_comma_separated_wikilinks_in_markdown() {
    let dir = workspace();
    assert!(run(&dir, &["init"]).status.success());
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/a.md"), "#alpha\n").unwrap();
    fs::write(dir.join("notes/b.md"), "#beta\n").unwrap();
    fs::write(dir.join("notes/c.md"), "See [[a]], [[b]] \n").unwrap();

    let build = run(&dir, &["build", "notes", "--format", "json"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let neighbors = run(&dir, &["neighbors", "notes/c", "--format", "json"]);
    assert!(neighbors.status.success());
    let body: serde_json::Value = serde_json::from_slice(&neighbors.stdout).unwrap();
    let ids: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"notes/a"), "missing notes/a in {ids:?}");
    assert!(ids.contains(&"notes/b"), "missing notes/b in {ids:?}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn frontmatter_and_mismatched_fence_in_wikilink_edges() {
    let dir = workspace();
    assert!(run(&dir, &["init"]).status.success());
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/a.md"), "#alpha\n").unwrap();
    fs::write(dir.join("notes/b.md"), "#beta\n").unwrap();
    fs::write(
        dir.join("notes/c.md"),
        "---\ntitle: \"[[a]]\"\n---\n```markdown\n[[a]]\n~~~\n```\n[[b]]\n",
    )
    .unwrap();

    let build = run(&dir, &["build", "notes", "--format", "json"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let neighbors = run(&dir, &["neighbors", "notes/c", "--format", "json"]);
    assert!(neighbors.status.success());
    let body: serde_json::Value = serde_json::from_slice(&neighbors.stdout).unwrap();
    let ids: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    assert!(!ids.contains(&"notes/a"), "unexpected notes/a in {ids:?}");
    assert!(ids.contains(&"notes/b"), "missing notes/b in {ids:?}");
    let _ = fs::remove_dir_all(dir);
}
