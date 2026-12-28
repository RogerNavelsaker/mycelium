# mycelium

Rust rewrite of coolthor/musubi: deterministic concept co-occurrence graph over Turso and `rhizome`.

Run `mycelium init` in a notes repository, then `mycelium build <path>...` with Markdown files, JSONL files, or directories containing them. Markdown concepts come from `#tags`, `[[wikilinks]]`, and frontmatter `tags:` or `concepts:` lists. JSONL records can provide an `id` and `concepts` or `tags` arrays; absent IDs use `<file>:<line>`. Note IDs for Markdown use the path without its extension.

Concepts found in more than half of the notes and notes named `index` or `map` are excluded. Build writes deterministic note and neighbor records to `.mycelium/graph.jsonl` and a query index to `.mycelium/index.db`. Use `mycelium neighbors <id>`, `mycelium concepts`, and `mycelium status` to query it. `--robot`, `--json`, or `--format human|json|robot|toon` selects output; piped output defaults to JSON.
