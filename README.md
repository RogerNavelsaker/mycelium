# mycelium

Rust rewrite of coolthor/musubi: deterministic concept co-occurrence graph over Turso and `rhizome`.

Run `mycelium init` in a notes repository, then `mycelium build <path>...` with Markdown files, JSONL files, or directories containing them. Markdown concepts come from `#tags`, `[[wikilinks]]`, and frontmatter `tags:` or `concepts:` lists. JSONL records can provide an `id` and `concepts` or `tags` arrays; absent IDs use `<file>:<line>`. Note IDs for Markdown use the path without its extension.

Concepts found in more than half of the notes and notes named `index` or `map` are excluded. Build writes deterministic note and neighbor records to `.mycelium/graph.jsonl` and a query index to `.mycelium/index.db`. Use `mycelium neighbors <id>`, `mycelium concepts`, and `mycelium status` to query it. `--robot`, `--json`, or `--format human|json|robot|toon` selects output; piped output defaults to JSON.

Markdown files with the `.mdx` extension are supported. Frontmatter accepts inline and block lists, including multi-word concepts. Fenced and inline code is ignored during tag and wikilink extraction. A `.mycelium/concepts.txt` file can list additional concepts, one per line. Concept edges use inverse document frequency, and resolvable wikilinks create explicit edges. For corpora of at most two notes, no concept is removed as a stopword.

Use `neighbors <id> --all` to see every connection, `path <from> <to>` for a shortest route, `health` and `orient` for connectivity statistics, `cold` for isolated notes, and `map` for all notes. Note queries accept IDs, basenames, and unambiguous path suffixes. `-V` and `--version` print the version.
