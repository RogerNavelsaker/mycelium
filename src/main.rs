use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::ExitCode as ProcessExitCode,
};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use rhizome::{
    index::{Source, SourceRecord},
    lock::{FileLock, LockMode},
    output::{Envelope, ErrorCode, ExitCode, OutputArgs, OutputMode, emit_failure},
    ui,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use turso::Builder;

#[derive(Parser)]
#[command(
    name = "mycelium",
    version,
    about = "Deterministic concept co-occurrence graph"
)]
struct Cli {
    #[command(flatten)]
    output: OutputArgs,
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
        #[arg(long)]
        all: bool,
    },
    /// Find a shortest path between notes.
    Path { from: String, to: String },
    /// Summarize graph connectivity.
    Health,
    /// List isolated notes.
    Cold,
    /// Show a graph overview.
    Orient,
    /// List graph notes and their connections.
    Map,
    /// List the most common concepts.
    Concepts {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show graph statistics.
    Status,
    /// Describe commands, flags, and output schemas.
    Capabilities,
    /// Check the local store and index.
    Doctor,
    /// Generate shell completions.
    Completions { shell: rhizome::completions::CompletionShell },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct GraphNote {
    id: String,
    title: String,
    path: String,
    collection: String,
    concepts: Vec<String>,
    neighbors: Vec<Neighbor>,
    #[serde(default)]
    original_concepts: Vec<String>,
    #[serde(default)]
    broken_wikilinks: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Neighbor {
    id: String,
    title: String,
    path: String,
    collection: String,
    confidence: f64,
    shared_concepts: Vec<String>,
    edge_type: String,
    weight: f64,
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

#[derive(Debug)]
struct NotFoundError(String);

impl std::fmt::Display for NotFoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFoundError {}

fn main() -> ProcessExitCode {
    let command = ["robot", "format", "quiet"]
        .into_iter()
        .fold(Cli::command(), |cmd, name| {
            cmd.mut_arg(name, |arg| arg.global(true))
        });
    let cli = Cli::from_arg_matches(&command.get_matches()).expect("valid arguments");
    let mode = cli.output.resolve();
    let quiet = cli.output.quiet;
    match run(cli, mode) {
        Ok(()) => ProcessExitCode::SUCCESS,
        Err(error) => {
            let (code, exit_code) = if error.downcast_ref::<NotFoundError>().is_some() {
                (ErrorCode::NotFound, ExitCode::NotFound)
            } else {
                (ErrorCode::General, ExitCode::General)
            };
            let _ = emit_failure(mode, code, format!("{error:#}"), quiet);
            ProcessExitCode::from(exit_code as u8)
        }
    }
}

#[tokio::main]
async fn run(mut cli: Cli, mode: OutputMode) -> Result<()> {
    if !matches!(
        cli.command,
        Command::Init | Command::Capabilities | Command::Completions { .. }
    ) {
        let cwd = std::env::current_dir()?;
        let root = store_root()?;
        if let Command::Build { ref mut paths } = cli.command
            && cwd != root
        {
            for path in paths.iter_mut() {
                if path.is_relative() {
                    let joined = cwd.join(&path);
                    *path = joined.canonicalize().unwrap_or(joined);
                }
            }
        }
        std::env::set_current_dir(root)?;
    }
    match cli.command {
        Command::Init => {
            let current = std::env::current_dir()?;
            let root = rhizome::StoreRef::discover(&current, "mycelium", ".mycelium")
                .or_else(|| rhizome::StoreRef::discover(&current, "git", ".git"))
                .map(|store| store.root)
                .unwrap_or(current);
            std::env::set_current_dir(root)?;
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
            let (mut notes, sources) = read_notes(&paths)?;
            apply_dictionary(&mut notes, &sources)?;
            let mut graph = build_graph(notes);
            enrich_notes(&mut graph, &sources);
            add_wikilink_edges(&mut graph, &sources);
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
        Command::Neighbors { id, limit, all } => {
            let rows = query_neighbors(&id, if all { usize::MAX } else { limit }).await?;
            let human = if rows.is_empty() {
                "No neighbors".to_owned()
            } else {
                ui::table(
                    &["NOTE", "SHARED CONCEPTS"],
                    &rows
                        .iter()
                        .map(|n| vec![n.id.clone(), n.shared_concepts.join(", ")])
                        .collect::<Vec<_>>(),
                )
            };
            emit(mode, &human, &rows)?;
        }
        Command::Path { from, to } => {
            let graph = load_graph().await?;
            let start = resolve_note(&graph, &from)?;
            let end = resolve_note(&graph, &to)?;
            let mut queue = std::collections::VecDeque::from([start.id.clone()]);
            let mut previous = BTreeMap::from([(start.id.clone(), String::new())]);
            while let Some(id) = queue.pop_front() {
                if id == end.id {
                    break;
                }
                if let Some(note) = graph.iter().find(|n| n.id == id) {
                    for neighbor in &note.neighbors {
                        if !previous.contains_key(&neighbor.id) {
                            previous.insert(neighbor.id.clone(), id.clone());
                            queue.push_back(neighbor.id.clone());
                        }
                    }
                }
            }
            if !previous.contains_key(&end.id) {
                bail!("no path from {from} to {to}");
            }
            let mut path = vec![end.id.clone()];
            while path.last() != Some(&start.id) {
                path.push(previous[path.last().unwrap()].clone());
            }
            path.reverse();
            emit(mode, &path.join(" -> "), &path)?;
        }
        Command::Health => {
            let graph = load_graph().await?;
            let orphan_count = graph.iter().filter(|n| n.neighbors.is_empty()).count();
            let mut counts = BTreeMap::<&str, usize>::new();
            for note in &graph {
                for concept in &note.original_concepts {
                    *counts.entry(concept).or_default() += 1;
                }
            }
            let stopwords: Vec<_> = counts
                .iter()
                .filter(|(_, count)| graph.len() > 2 && **count * 2 > graph.len())
                .map(|(concept, count)| serde_json::json!({"concept": concept, "notes": count}))
                .collect();
            let broken: Vec<_> = graph
                .iter()
                .flat_map(|note| {
                    note.broken_wikilinks
                        .iter()
                        .map(|target| serde_json::json!({"note": note.id, "target": target}))
                })
                .collect();
            let hubs = top_hubs(&graph);
            let data = serde_json::json!({"notes": graph.len(), "orphan_count": orphan_count,
                "orphan_rate": if graph.is_empty() { 0.0 } else { orphan_count as f64 / graph.len() as f64 },
                "hubs": hubs, "stopword_pollution": stopwords, "broken_wikilinks": broken});
            emit(mode, &serde_json::to_string_pretty(&data)?, &data)?;
        }
        Command::Orient => {
            let graph = load_graph().await?;
            let clusters = query_concepts(10).await?;
            let cold: Vec<_> = graph
                .iter()
                .filter(|n| n.neighbors.is_empty())
                .map(|n| &n.id)
                .collect();
            let data = serde_json::json!({"top_hubs": top_hubs(&graph), "active_concept_clusters": clusters, "cold_notes": cold});
            emit(mode, &serde_json::to_string_pretty(&data)?, &data)?;
        }
        Command::Capabilities => {
            let mut schema = rhizome::capabilities::from_clap("mycelium", &Cli::command());
            schema.extras = Some(serde_json::json!({
                "data_schemas": {
                    "orient": {
                        "top_hubs": [{"id": "string", "connections": "integer"}],
                        "active_concept_clusters": [{"concept": "string", "notes": "integer"}],
                        "cold_notes": ["note id"]
                    },
                    "health": {
                        "notes": "integer",
                        "orphan_count": "integer",
                        "orphan_rate": "number",
                        "hubs": [{"id": "string", "connections": "integer"}],
                        "stopword_pollution": [{"concept": "string", "notes": "integer"}],
                        "broken_wikilinks": [{"note": "string", "target": "string"}]
                    }
                }
            }));
            println!(
                "{}",
                rhizome::capabilities::format_capabilities(&schema, mode)?
            );
        }
        Command::Cold | Command::Map => {
            let graph = load_graph().await?;
            let notes: Vec<_> = if matches!(cli.command, Command::Cold) {
                graph.iter().filter(|n| n.neighbors.is_empty()).collect()
            } else {
                graph.iter().collect()
            };
            let human = ui::table(
                &["NOTE", "CONNECTIONS"],
                &notes
                    .iter()
                    .map(|n| vec![n.id.clone(), n.neighbors.len().to_string()])
                    .collect::<Vec<_>>(),
            );
            emit(mode, &human, &notes)?;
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
        Command::Doctor => {
            require_initialized()?;
            let root = std::env::current_dir()?;
            let source_path = PathBuf::from(".mycelium/graph.jsonl");
            let sources = if source_path.exists() {
                vec![Source { path: source_path }]
            } else {
                Vec::new()
            };
            let store_dir = root.join(".mycelium");
            let report = rhizome::doctor::doctor(
                &store_dir,
                store_dir.join("index.lock"),
                store_dir.join("index.db"),
                &sources,
                1,
            )
            .await?;
            let data = serde_json::json!({
                "store_root_exists": report.store_root_exists,
                "lock_writable": report.lock_writable,
                "index_fresh": report.index_fresh,
                "schema_version": report.schema_version,
            });
            emit(
                mode,
                &format!(
                    "Store: {}\nLock writable: {}\nIndex fresh: {}\nSchema version: {}",
                    report.store_root_exists,
                    report.lock_writable,
                    report.index_fresh,
                    report
                        .schema_version
                        .map_or("unknown".into(), |v| v.to_string())
                ),
                &data,
            )?;
        }
        Command::Completions { shell } => {
            rhizome::completions::generate_completions(
                &mut Cli::command(),
                shell,
                &mut std::io::stdout(),
            );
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

fn emit<T: Serialize>(mode: OutputMode, human: &str, data: &T) -> Result<()> {
    match mode {
        OutputMode::Table => println!("{}", ui::Style::for_stdout().accent(human)),
        OutputMode::Json | OutputMode::Robot | OutputMode::Toon => {
            println!("{}", Envelope::success(data).serialize(mode)?)
        }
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
        rhizome::jsonl::atomic_write(path, updated.as_bytes()).context("updating .gitignore")?;
    }
    Ok(())
}

fn require_initialized() -> Result<()> {
    if !Path::new(".mycelium").is_dir() {
        bail!("run `mycelium init` first");
    }
    Ok(())
}

fn store_root() -> Result<PathBuf> {
    let current = std::env::current_dir()?;
    let root = rhizome::StoreRef::discover(&current, "mycelium", ".mycelium")
        .or_else(|| rhizome::StoreRef::discover(&current, "git", ".git"))
        .map(|store| store.root)
        .context("not inside a mycelium store; run `mycelium init` first")?;
    Ok(root.canonicalize().unwrap_or(root))
}

struct NoteSource {
    path: String,
    text: String,
    title: Option<String>,
}

type NoteConcepts = BTreeMap<String, BTreeSet<String>>;
type NoteSources = BTreeMap<String, NoteSource>;

fn read_notes(paths: &[PathBuf]) -> Result<(NoteConcepts, NoteSources)> {
    let mut files = Vec::new();
    for path in paths {
        collect_files(path, &mut files)?;
    }
    files.sort();
    files.dedup();
    let mut notes = BTreeMap::new();
    let mut sources = BTreeMap::new();
    for path in files {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let records = if ext == "jsonl" {
            parse_jsonl(&path)?
        } else if ext == "md" || ext == "markdown" || ext == "mdx" {
            parse_markdown(&path)?
        } else {
            continue;
        };
        for (id, concepts, source) in records {
            if !is_map_or_index(&id) {
                sources.insert(id.clone(), source);
                notes.insert(id, concepts);
            }
        }
    }
    Ok((notes, sources))
}

fn apply_dictionary(notes: &mut NoteConcepts, sources: &NoteSources) -> Result<()> {
    let dictionary = Path::new(".mycelium/concepts.txt");
    if !dictionary.exists() {
        return Ok(());
    }
    let terms = fs::read_to_string(dictionary)?;
    for (id, concepts) in notes.iter_mut() {
        let text = sources[id].text.to_lowercase();
        for term in terms
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
        {
            if text.contains(&term.to_lowercase()) {
                add_concept(term, concepts);
            }
        }
    }
    Ok(())
}

fn collect_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_symlink() && path.is_dir() {
        return Ok(());
    }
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
        if entry.file_type()?.is_symlink() && child.is_dir() {
            continue;
        }
        if child.is_dir() {
            collect_files(&child, out)?;
        } else if child.is_file() {
            out.push(child);
        }
    }
    Ok(())
}

fn normalize_note_path(path: &Path) -> Result<String> {
    let root = std::env::current_dir()?;
    let relative = if path.is_absolute() {
        path.strip_prefix(&root).unwrap_or(path)
    } else {
        path
    };
    Ok(relative
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect::<PathBuf>()
        .to_string_lossy()
        .replace('\\', "/"))
}

#[derive(Default)]
struct MarkdownLineState {
    in_frontmatter: bool,
    fence: Option<char>,
}

impl MarkdownLineState {
    /// Advances state for `line`. Returns `Some(true)` if inside YAML frontmatter,
    /// `Some(false)` if inside a fenced code block or on a delimiter line,
    /// or `None` if this is a visible body line.
    fn step(&mut self, line_number: usize, trimmed: &str) -> Option<bool> {
        if line_number == 0 && trimmed == "---" {
            self.in_frontmatter = true;
            return Some(false);
        }
        if self.in_frontmatter {
            if trimmed == "---" {
                self.in_frontmatter = false;
                return Some(false);
            }
            return Some(true);
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let marker = trimmed.chars().next().unwrap();
            if self.fence == Some(marker) {
                self.fence = None;
            } else if self.fence.is_none() {
                self.fence = Some(marker);
            }
            return Some(false);
        }
        if self.fence.is_some() {
            return Some(false);
        }
        None
    }
}

fn parse_markdown(path: &Path) -> Result<Vec<(String, BTreeSet<String>, NoteSource)>> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let rel_path = normalize_note_path(path)?;
    let id = Path::new(&rel_path)
        .with_extension("")
        .to_string_lossy()
        .replace('\\', "/");
    let mut concepts = BTreeSet::new();
    let mut list = false;
    let mut state = MarkdownLineState::default();
    for (line_number, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        match state.step(line_number, trimmed) {
            Some(true) => {
                if let Some((key, values)) = trimmed.split_once(':') {
                    list = matches!(key, "tags" | "concepts");
                    if list {
                        add_values(values, &mut concepts);
                    }
                } else if list && trimmed.starts_with("- ") {
                    add_concept(trimmed[2..].trim().trim_matches(['"', '\'']), &mut concepts);
                }
                continue;
            }
            Some(false) => continue,
            None => {}
        }
        let visible = trimmed
            .split('`')
            .enumerate()
            .filter_map(|(i, part)| (i % 2 == 0).then_some(part))
            .collect::<Vec<_>>()
            .join(" ");
        extract_wikilinks(&visible, &mut concepts);
        extract_hashtags(&visible, &mut concepts);
    }
    Ok(vec![(
        id,
        concepts,
        NoteSource {
            path: rel_path,
            text,
            title: None,
        },
    )])
}

fn parse_jsonl(path: &Path) -> Result<Vec<(String, BTreeSet<String>, NoteSource)>> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let rel_path = normalize_note_path(path)?;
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
        let text = ["content", "text", "body"]
            .iter()
            .filter_map(|key| object.get(*key).and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        let title = object
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned);
        notes.push((
            id,
            concepts,
            NoteSource {
                path: rel_path.clone(),
                text,
                title,
            },
        ));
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
        let Some((target, after)) = rest.split_once("]]") else {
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
    for value in value.trim().trim_matches(['[', ']']).split(',') {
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
    let original = notes.clone();
    let kept: BTreeMap<_, _> = notes
        .into_iter()
        .map(|(id, concepts)| {
            let filtered: BTreeSet<String> = concepts
                .into_iter()
                .filter(|concept| {
                    note_count <= 2
                        || counts.get(concept).copied().unwrap_or_default() * 2 <= note_count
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
                    let shared: Vec<String> = own.intersection(&kept[other]).cloned().collect();
                    let weight = shared
                        .iter()
                        .map(|c| (note_count as f64 / counts[c] as f64).ln() + 1.0)
                        .sum::<f64>();
                    (!shared.is_empty()).then(|| make_neighbor(other, shared, "concept", weight))
                })
                .collect::<Vec<_>>();
            GraphNote {
                id: id.clone(),
                title: note_title(id),
                path: id.clone(),
                collection: note_collection(id),
                concepts: own.iter().cloned().collect(),
                neighbors,
                original_concepts: original[id].iter().cloned().collect(),
                broken_wikilinks: Vec::new(),
            }
        })
        .collect()
}

#[cfg(test)]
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

async fn write_index(graph: &[GraphNote]) -> Result<()> {
    let db_path = ".mycelium/index.db";
    let lock = FileLock::acquire(
        ".mycelium/index.lock",
        LockMode::Exclusive,
        std::time::Duration::from_secs(30),
    )?;
    let source_path = Path::new(".mycelium/graph.jsonl");
    let records = graph
        .iter()
        .map(|note| {
            Ok(serde_json::to_string(&SourceRecord {
                id: note.id.clone(),
                content: serde_json::to_string(note)?,
            })?)
        })
        .collect::<Result<Vec<_>>>()?;
    let source_content = if records.is_empty() {
        String::new()
    } else {
        records.join("\n") + "\n"
    };
    rhizome::jsonl::atomic_write(source_path, source_content.as_bytes())?;
    let source = Source {
        path: source_path.to_path_buf(),
    };
    let (db, _) =
        rhizome::index::rebuild_if_changed_with_schema_version(db_path, &[source], 1).await?;
    drop(db);
    drop(lock);
    Ok(())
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
    let notes = load_graph().await?;
    let note = resolve_note(&notes, id)?;
    let mut neighbors = note.neighbors.clone();
    neighbors.sort_by(|a, b| b.weight.total_cmp(&a.weight).then_with(|| a.id.cmp(&b.id)));
    neighbors.truncate(limit);
    Ok(neighbors)
}

fn note_title(id: &str) -> String {
    Path::new(id)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn note_collection(id: &str) -> String {
    Path::new(id)
        .parent()
        .unwrap_or(Path::new(""))
        .to_string_lossy()
        .into_owned()
}
fn make_neighbor(id: &str, shared_concepts: Vec<String>, edge_type: &str, weight: f64) -> Neighbor {
    Neighbor {
        id: id.into(),
        title: note_title(id),
        path: id.into(),
        collection: note_collection(id),
        confidence: 1.0,
        shared_concepts,
        edge_type: edge_type.into(),
        weight,
    }
}
async fn load_graph() -> Result<Vec<GraphNote>> {
    let db = open_index().await?;
    let conn = db.connect()?;
    let mut rows = conn.query("SELECT content FROM records", ()).await?;
    let mut graph = Vec::new();
    while let Some(row) = rows.next().await? {
        graph.push(serde_json::from_str(&row.get::<String>(0)?)?);
    }
    Ok(graph)
}
fn resolve_note<'a>(graph: &'a [GraphNote], query: &str) -> Result<&'a GraphNote> {
    let query = query
        .trim_start_matches("./")
        .trim_end_matches(".md")
        .trim_end_matches(".mdx");
    for tier in 0..4 {
        let matches: Vec<_> = graph
            .iter()
            .filter(|n| match tier {
                0 => n.id.eq_ignore_ascii_case(query),
                1 => {
                    n.id.rsplit('/')
                        .next()
                        .is_some_and(|s| s.eq_ignore_ascii_case(query))
                }
                2 => {
                    n.id.to_lowercase()
                        .ends_with(&format!("/{}", query.to_lowercase()))
                }
                _ => n.title.eq_ignore_ascii_case(query),
            })
            .collect();
        if matches.len() == 1 {
            return Ok(matches[0]);
        }
        if matches.len() > 1 {
            bail!("ambiguous note: {query}");
        }
    }
    Err(NotFoundError(format!("note not found: {query}")).into())
}
fn top_hubs(graph: &[GraphNote]) -> Vec<Value> {
    let mut notes: Vec<_> = graph.iter().collect();
    notes.sort_by(|a, b| {
        b.neighbors
            .len()
            .cmp(&a.neighbors.len())
            .then_with(|| a.id.cmp(&b.id))
    });
    notes
        .into_iter()
        .filter(|n| !n.neighbors.is_empty())
        .take(10)
        .map(|n| serde_json::json!({"id": n.id, "connections": n.neighbors.len()}))
        .collect()
}

fn enrich_notes(graph: &mut [GraphNote], sources: &NoteSources) {
    for note in graph.iter_mut() {
        let source = &sources[&note.id];
        note.path = source.path.clone();
        let title = source.title.as_deref().or_else(|| {
            source.text.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("title:")
                    .map(str::trim)
                    .or_else(|| line.trim().strip_prefix("# ").map(str::trim))
            })
        });
        if let Some(title) = title.filter(|title| !title.is_empty()) {
            note.title = title.trim_matches(['"', '\'']).to_owned();
        }
    }
}
fn add_wikilink_edges(graph: &mut [GraphNote], sources: &NoteSources) {
    let mut pairs = BTreeSet::new();
    let mut broken = BTreeMap::<String, BTreeSet<String>>::new();
    for note in graph.iter() {
        let text = &sources[&note.id].text;
        let mut state = MarkdownLineState::default();
        for (line_number, line) in text.lines().enumerate() {
            if state.step(line_number, line.trim()).is_some() {
                continue;
            }
            for visible in line.split('`').step_by(2) {
                let mut rest = visible;
                while let Some((_, tail)) = rest.split_once("[[") {
                    let Some((target, after)) = tail.split_once("]]") else {
                        break;
                    };
                    let target = target
                        .split('|')
                        .next()
                        .unwrap_or("")
                        .split('#')
                        .next()
                        .unwrap_or("")
                        .trim();
                    if let Ok(other) = resolve_note(graph, target)
                        && note.id != other.id
                    {
                        let mut pair = [note.id.clone(), other.id.clone()];
                        pair.sort();
                        pairs.insert((pair[0].clone(), pair[1].clone()));
                    } else if !target.is_empty() && resolve_note(graph, target).is_err() {
                        broken
                            .entry(note.id.clone())
                            .or_default()
                            .insert(target.to_owned());
                    }
                    rest = after;
                }
            }
        }
    }
    for note in graph.iter_mut() {
        note.broken_wikilinks = broken
            .remove(&note.id)
            .unwrap_or_default()
            .into_iter()
            .collect();
    }
    for (a, b) in pairs {
        for (from, to) in [(&a, &b), (&b, &a)] {
            let note = graph.iter_mut().find(|n| &n.id == from).unwrap();
            if let Some(edge) = note.neighbors.iter_mut().find(|n| &n.id == to) {
                edge.edge_type = "concept+wikilink".into();
                edge.weight += 1.0;
            } else {
                note.neighbors
                    .push(make_neighbor(to, Vec::new(), "wikilink", 1.0));
            }
        }
    }
    let metadata: BTreeMap<_, _> = graph
        .iter()
        .map(|n| {
            (
                n.id.clone(),
                (n.title.clone(), n.path.clone(), n.collection.clone()),
            )
        })
        .collect();
    for note in graph.iter_mut() {
        for neighbor in &mut note.neighbors {
            if let Some((title, path, collection)) = metadata.get(&neighbor.id) {
                neighbor.title = title.clone();
                neighbor.path = path.clone();
                neighbor.collection = collection.clone();
            }
        }
    }
}

async fn query_concepts(limit: usize) -> Result<Vec<ConceptCount>> {
    let db = open_index().await?;
    let conn = db.connect()?;
    let mut rows = conn.query("SELECT content FROM records", ()).await?;
    let mut counts = BTreeMap::<String, usize>::new();
    while let Some(row) = rows.next().await? {
        let note = serde_json::from_str::<GraphNote>(&row.get::<String>(0)?)?;
        for concept in note.concepts {
            *counts.entry(concept).or_default() += 1;
        }
    }
    let mut concepts = counts
        .into_iter()
        .map(|(concept, notes)| ConceptCount { concept, notes })
        .collect::<Vec<_>>();
    concepts.sort_by(|a, b| {
        b.notes
            .cmp(&a.notes)
            .then_with(|| a.concept.cmp(&b.concept))
    });
    concepts.truncate(limit);
    Ok(concepts)
}

async fn query_status() -> Result<Value> {
    let db = open_index().await?;
    let conn = db.connect()?;
    let mut rows = conn.query("SELECT content FROM records", ()).await?;
    let mut graph = Vec::new();
    while let Some(row) = rows.next().await? {
        graph.push(serde_json::from_str::<GraphNote>(&row.get::<String>(0)?)?);
    }
    let concepts = graph
        .iter()
        .flat_map(|note| &note.concepts)
        .collect::<BTreeSet<_>>()
        .len();
    let edges = graph.iter().map(|note| note.neighbors.len()).sum::<usize>() / 2;
    Ok(serde_json::json!({"notes":graph.len(),"concepts":concepts,"edges":edges}))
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
