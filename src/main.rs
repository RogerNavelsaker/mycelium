use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::ExitCode as ProcessExitCode,
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use rhizome::{
    output::{ExitCode, OutputMode},
    ui,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use turso::Builder;

#[derive(Parser)]
#[command(name = "mycelium", about = "Deterministic concept co-occurrence graph")]
struct Cli {
    #[arg(long, global = true, conflicts_with_all = ["json", "format"])]
    robot: bool,
    #[arg(long, global = true, conflicts_with = "format")]
    json: bool,
    #[arg(long, global = true, value_name = "FORMAT")]
    format: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create .mycelium and ignore its local index database.
    Init,
    /// Build the graph from Markdown or JSONL notes.
    Build { paths: Vec<PathBuf> },
    /// List notes connected to a note ID.
    Neighbors {
        id: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// List the most common concepts.
    Concepts {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show graph statistics.
    Status,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct GraphNote {
    id: String,
    concepts: Vec<String>,
    neighbors: Vec<Neighbor>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Neighbor {
    id: String,
    shared_concepts: usize,
}

#[derive(Serialize)]
struct BuildSummary {
    notes: usize,
    concepts: usize,
    edges: usize,
}

#[derive(Serialize)]
struct ConceptCount {
    concept: String,
    notes: usize,
}

fn main() -> ProcessExitCode {
    match run() {
        Ok(()) => ProcessExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mycelium: {error:#}");
            ProcessExitCode::from(ExitCode::General as u8)
        }
    }
}

#[tokio::main]
async fn run() -> Result<()> {
    let cli = Cli::parse();
    let output_args = output_args(&cli);
    let mode = OutputMode::resolve(
        output_args,
        std::io::IsTerminal::is_terminal(&std::io::stdout()),
    )
    .map_err(anyhow::Error::msg)?;
    match cli.command {
        Command::Init => {
            init()?;
            emit(
                mode,
                "Initialized .mycelium",
                &serde_json::json!({"directory":".mycelium","index":".mycelium/index.db"}),
            )?;
        }
        Command::Build { paths } => {
            require_initialized()?;
            if paths.is_empty() {
                bail!("build requires at least one path");
            }
            let notes = read_notes(&paths)?;
            let graph = build_graph(notes);
            write_graph(&graph)?;
            write_index(&graph).await?;
            let concepts = graph
                .iter()
                .flat_map(|note| note.concepts.iter())
                .collect::<BTreeSet<_>>()
                .len();
            let edges = graph.iter().map(|note| note.neighbors.len()).sum::<usize>() / 2;
            let summary = BuildSummary {
                notes: graph.len(),
                concepts,
                edges,
            };
            emit(
                mode,
                &format!(
                    "Built graph: {} notes, {concepts} concepts, {edges} edges",
                    graph.len()
                ),
                &summary,
            )?;
        }
        Command::Neighbors { id, limit } => {
            let rows = query_neighbors(&id, limit).await?;
            let human = if rows.is_empty() {
                "No neighbors".to_owned()
            } else {
                ui::table(
                    &["NOTE", "SHARED CONCEPTS"],
                    &rows
                        .iter()
                        .map(|n| vec![n.id.clone(), n.shared_concepts.to_string()])
                        .collect::<Vec<_>>(),
                )
            };
            emit(mode, &human, &rows)?;
        }
        Command::Concepts { limit } => {
            let counts = query_concepts(limit).await?;
            let human = ui::table(
                &["CONCEPT", "NOTES"],
                &counts
                    .iter()
                    .map(|item| vec![item.concept.clone(), item.notes.to_string()])
                    .collect::<Vec<_>>(),
            );
            emit(mode, &human, &counts)?;
        }
        Command::Status => {
            let stats = query_status().await?;
            emit(
                mode,
                &format!(
                    "Notes: {}\nConcepts: {}\nEdges: {}",
                    stats["notes"], stats["concepts"], stats["edges"]
                ),
                &stats,
            )?;
        }
    }
    Ok(())
}

fn output_args(cli: &Cli) -> Vec<String> {
    if cli.robot {
        vec!["--robot".into()]
    } else if cli.json {
        vec!["--json".into()]
    } else if let Some(format) = &cli.format {
        vec!["--format".into(), format.clone()]
    } else {
        vec![]
    }
}

fn emit<T: Serialize>(mode: OutputMode, human: &str, data: &T) -> Result<()> {
    match mode {
        OutputMode::Human => println!("{human}"),
        OutputMode::Json | OutputMode::Robot => println!("{}", ui::json_success(data)?),
        OutputMode::Toon => println!("{}", rhizome::output::Envelope::success(data).serialize(mode)?),
    }
    Ok(())
}

fn init() -> Result<()> {
    fs::create_dir_all(".mycelium").context("creating .mycelium")?;
    let path = Path::new(".gitignore");
    let current = fs::read_to_string(path).unwrap_or_default();
    let entries = [".mycelium/index.db*"];
    let additions = entries
        .iter()
        .filter(|entry| !current.lines().any(|line| line.trim() == **entry))
        .copied()
        .collect::<Vec<_>>();
    if !additions.is_empty() {
        let mut updated = current;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        for entry in additions {
            updated.push_str(entry);
            updated.push('\n');
        }
        fs::write(path, updated).context("updating .gitignore")?;
    }
    Ok(())
}

fn require_initialized() -> Result<()> {
    if !Path::new(".mycelium").is_dir() {
        bail!("run `mycelium init` first");
    }
    Ok(())
}

fn read_notes(paths: &[PathBuf]) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut files = Vec::new();
    for path in paths {
        collect_files(path, &mut files)?;
    }
    files.sort();
    files.dedup();
    let mut notes = BTreeMap::new();
    for path in files {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let records = if ext == "jsonl" {
            parse_jsonl(&path)?
        } else if ext == "md" || ext == "markdown" {
            parse_markdown(&path)?
        } else {
            continue;
        };
        for (id, concepts) in records {
            if !is_map_or_index(&id) {
                notes.insert(id, concepts);
            }
        }
    }
    Ok(notes)
}

fn collect_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if !path.is_dir() {
        bail!("input path not found: {}", path.display());
    }
    let mut entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let child = entry.path();
        if child.is_dir() {
            collect_files(&child, out)?;
        } else if child.is_file() {
            out.push(child);
        }
    }
    Ok(())
}

fn parse_markdown(path: &Path) -> Result<Vec<(String, BTreeSet<String>)>> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let id = path.with_extension("").to_string_lossy().replace('\\', "/");
    let mut concepts = BTreeSet::new();
    let mut in_frontmatter = false;
    for (line_number, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if line_number == 0 && trimmed == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter && trimmed == "---" {
            in_frontmatter = false;
            continue;
        }
        if in_frontmatter && (trimmed.starts_with("tags:") || trimmed.starts_with("concepts:")) {
            let (_, values) = trimmed.split_once(':').unwrap();
            add_values(values, &mut concepts);
        }
        extract_wikilinks(trimmed, &mut concepts);
        for token in trimmed.split_whitespace() {
            if let Some(tag) = token.strip_prefix('#') {
                let tag = tag.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
                add_concept(tag, &mut concepts);
            }
        }
    }
    Ok(vec![(id, concepts)])
}

fn parse_jsonl(path: &Path) -> Result<Vec<(String, BTreeSet<String>)>> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut notes = Vec::new();
    for (line_no, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .with_context(|| format!("{} line {}", path.display(), line_no + 1))?;
        let Some(object) = value.as_object() else {
            continue;
        };
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}:{}", path.display(), line_no + 1));
        let mut concepts = BTreeSet::new();
        for key in ["concepts", "tags"] {
            if let Some(values) = object.get(key) {
                value_strings(values, &mut concepts);
            }
        }
        if concepts.is_empty() {
            for key in ["content", "text", "body"] {
                if let Some(text) = object.get(key).and_then(Value::as_str) {
                    extract_hashtags(text, &mut concepts);
                }
            }
        }
        notes.push((id, concepts));
    }
    Ok(notes)
}

fn value_strings(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(value) => add_values(value, out),
        Value::Array(values) => {
            for value in values {
                if let Some(value) = value.as_str() {
                    add_values(value, out);
                }
            }
        }
        _ => {}
    }
}
fn extract_hashtags(text: &str, out: &mut BTreeSet<String>) {
    for token in text.split_whitespace() {
        if let Some(tag) = token.strip_prefix('#') {
            add_concept(
                tag.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-'),
                out,
            );
        }
    }
}
fn extract_wikilinks(text: &str, out: &mut BTreeSet<String>) {
    let mut remaining = text;
    while let Some((_, rest)) = remaining.split_once("[[") {
        let Some((target, after)) = rest.split_once("]] ").or_else(|| rest.split_once("]]")) else {
            break;
        };
        let target = target.split('|').next().unwrap_or_default().trim();
        if let Some(concept) = target.rsplit('/').next() {
            add_concept(concept, out);
        }
        remaining = after;
    }
}
fn add_values(value: &str, out: &mut BTreeSet<String>) {
    for value in value.trim().trim_matches(['[', ']']).split([',', ' ']) {
        add_concept(value.trim_matches(['"', '\'', '#']), out);
    }
}
fn add_concept(value: &str, out: &mut BTreeSet<String>) {
    let normalized = value.trim().trim_matches('#').to_ascii_lowercase();
    if !normalized.is_empty() {
        out.insert(normalized);
    }
}
fn is_map_or_index(id: &str) -> bool {
    let stem = Path::new(id)
        .file_stem()
        .and_then(|v| v.to_str())
        .unwrap_or(id)
        .to_ascii_lowercase();
    matches!(stem.as_str(), "index" | "map")
}

fn build_graph(notes: BTreeMap<String, BTreeSet<String>>) -> Vec<GraphNote> {
    let note_count = notes.len();
    let mut counts = BTreeMap::<String, usize>::new();
    for concepts in notes.values() {
        for concept in concepts {
            *counts.entry(concept.clone()).or_default() += 1;
        }
    }
    let kept: BTreeMap<_, _> = notes
        .into_iter()
        .map(|(id, concepts)| {
            let filtered: BTreeSet<String> = concepts
                .into_iter()
                .filter(|concept| {
                    counts.get(concept).copied().unwrap_or_default() * 2 <= note_count
                })
                .collect();
            (id, filtered)
        })
        .collect();
    let ids = kept.keys().cloned().collect::<Vec<_>>();
    ids.iter()
        .map(|id| {
            let own = &kept[id];
            let neighbors = ids
                .iter()
                .filter(|other| *other != id)
                .filter_map(|other| {
                    let shared = own.intersection(&kept[other]).count();
                    (shared > 0).then(|| Neighbor {
                        id: other.clone(),
                        shared_concepts: shared,
                    })
                })
                .collect::<Vec<_>>();
            GraphNote {
                id: id.clone(),
                concepts: own.iter().cloned().collect(),
                neighbors,
            }
        })
        .collect()
}

fn concept_counts(graph: &[GraphNote]) -> Vec<(String, usize)> {
    let mut counts = BTreeMap::<String, usize>::new();
    for note in graph {
        for concept in &note.concepts {
            *counts.entry(concept.clone()).or_default() += 1;
        }
    }
    let mut counts = counts.into_iter().collect::<Vec<_>>();
    counts.sort_by(|(a_name, a_count), (b_name, b_count)| {
        b_count.cmp(a_count).then_with(|| a_name.cmp(b_name))
    });
    counts
}

fn graph_path() -> PathBuf {
    Path::new(".mycelium/graph.jsonl").to_path_buf()
}
fn write_graph(graph: &[GraphNote]) -> Result<()> {
    let mut contents = String::new();
    for note in graph {
        contents.push_str(&serde_json::to_string(note)?);
        contents.push('\n');
    }
    rhizome::jsonl::atomic_write(graph_path(), contents.as_bytes()).context("writing graph")
}

async fn write_index(graph: &[GraphNote]) -> Result<()> {
    let db_path = ".mycelium/index.db";
    let db = Builder::new_local(db_path).build().await?;
    let conn = db.connect()?;
    conn.execute("DROP TABLE IF EXISTS concepts", ()).await?;
    conn.execute("DROP TABLE IF EXISTS neighbors", ()).await?;
    conn.execute("DROP TABLE IF EXISTS notes", ()).await?;
    conn.execute(
        "CREATE TABLE notes (id TEXT PRIMARY KEY, concepts TEXT NOT NULL)",
        (),
    )
    .await?;
    conn.execute(
        "CREATE TABLE concepts (concept TEXT PRIMARY KEY, note_count INTEGER NOT NULL)",
        (),
    )
    .await?;
    conn.execute("CREATE TABLE neighbors (note_id TEXT NOT NULL, neighbor_id TEXT NOT NULL, shared_concepts INTEGER NOT NULL, PRIMARY KEY(note_id, neighbor_id))", ()).await?;
    for note in graph {
        conn.execute(
            &format!(
                "INSERT INTO notes VALUES ({}, {})",
                sql_quote(&note.id),
                sql_quote(&serde_json::to_string(&note.concepts)?)
            ),
            (),
        )
        .await?;
        for neighbor in &note.neighbors {
            conn.execute(
                &format!(
                    "INSERT INTO neighbors VALUES ({}, {}, {})",
                    sql_quote(&note.id),
                    sql_quote(&neighbor.id),
                    neighbor.shared_concepts
                ),
                (),
            )
            .await?;
        }
    }
    for (concept, count) in concept_counts(graph) {
        conn.execute(
            &format!(
                "INSERT INTO concepts VALUES ({}, {})",
                sql_quote(&concept),
                count
            ),
            (),
        )
        .await?;
    }
    Ok(())
}
fn sql_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

async fn open_index() -> Result<turso::Database> {
    let path = Path::new(".mycelium/index.db");
    if !path.exists() {
        bail!("index not found; run `mycelium build` first");
    }
    Ok(Builder::new_local(path.to_string_lossy().as_ref())
        .build()
        .await?)
}

async fn query_neighbors(id: &str, limit: usize) -> Result<Vec<Neighbor>> {
    let db = open_index().await?;
    let conn = db.connect()?;
    let sql = format!(
        "SELECT neighbor_id, shared_concepts FROM neighbors WHERE note_id = {} ORDER BY shared_concepts DESC, neighbor_id LIMIT {}",
        sql_quote(id),
        limit
    );
    let mut rows = conn.query(&sql, ()).await?;
    let mut neighbors = Vec::new();
    while let Some(row) = rows.next().await? {
        neighbors.push(Neighbor {
            id: row.get(0)?,
            shared_concepts: row.get::<i64>(1)? as usize,
        });
    }
    if neighbors.is_empty() {
        let mut exists = conn
            .query(
                &format!("SELECT 1 FROM notes WHERE id = {}", sql_quote(id)),
                (),
            )
            .await?;
        if exists.next().await?.is_none() {
            bail!("note not found: {id}");
        }
    }
    Ok(neighbors)
}

async fn query_concepts(limit: usize) -> Result<Vec<ConceptCount>> {
    let db = open_index().await?;
    let conn = db.connect()?;
    let mut rows = conn.query(&format!("SELECT concept, note_count FROM concepts ORDER BY note_count DESC, concept LIMIT {limit}"), ()).await?;
    let mut concepts = Vec::new();
    while let Some(row) = rows.next().await? {
        concepts.push(ConceptCount {
            concept: row.get(0)?,
            notes: row.get::<i64>(1)? as usize,
        });
    }
    Ok(concepts)
}

async fn query_status() -> Result<Value> {
    let db = open_index().await?;
    let conn = db.connect()?;
    let mut notes = conn.query("SELECT COUNT(*) FROM notes", ()).await?;
    let mut concepts = conn.query("SELECT COUNT(*) FROM concepts", ()).await?;
    let mut edges = conn.query("SELECT COUNT(*) / 2 FROM neighbors", ()).await?;
    let note_count: i64 = notes.next().await?.context("reading note count")?.get(0)?;
    let concept_count: i64 = concepts
        .next()
        .await?
        .context("reading concept count")?
        .get(0)?;
    let edge_count: i64 = edges.next().await?.context("reading edge count")?.get(0)?;
    Ok(serde_json::json!({"notes":note_count,"concepts":concept_count,"edges":edge_count}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_removes_concepts_in_more_than_half_of_notes() {
        let notes = BTreeMap::from([
            (
                "a".into(),
                BTreeSet::from(["common".into(), "alpha".into()]),
            ),
            ("b".into(), BTreeSet::from(["common".into(), "beta".into()])),
            (
                "c".into(),
                BTreeSet::from(["common".into(), "alpha".into()]),
            ),
            ("d".into(), BTreeSet::from(["rare".into()])),
        ]);
        let graph = build_graph(notes);
        assert!(
            graph
                .iter()
                .all(|note| !note.concepts.contains(&"common".to_owned()))
        );
        assert_eq!(graph[0].neighbors[0].id, "c");
    }

    #[test]
    fn excludes_index_and_map_note_ids() {
        assert!(is_map_or_index("notes/index.md"));
        assert!(is_map_or_index("map"));
        assert!(!is_map_or_index("notes/mapper.md"));
    }

    #[test]
    fn concept_counts_sort_by_frequency_then_name() {
        let graph = build_graph(BTreeMap::from([
            ("a".into(), BTreeSet::from(["pear".into(), "apple".into()])),
            ("b".into(), BTreeSet::from(["pear".into()])),
            ("c".into(), BTreeSet::from(["other".into()])),
            ("d".into(), BTreeSet::new()),
        ]));
        assert_eq!(
            concept_counts(&graph),
            vec![("pear".into(), 2), ("apple".into(), 1), ("other".into(), 1),]
        );
    }
}
