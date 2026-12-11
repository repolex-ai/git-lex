# git-lex

**Turn any Git repo of Markdown into a queryable knowledge graph.**

Git-lex turns your Markdown files and Git history into a W3C RDF/SPARQL knowledge graph without running a separate database. Write plain notes and documents with lightweight frontmatter, and git-lex extracts, validates, and indexes everything straight into Git. 

Git-lex is an ideal choice to use as a sub-harness for persistent, long-lived AI agents, as it is standards-based and compatible with any agent harness. 

Agents ❤️ Git and we ❤️ agents ... give your agent's soul a forever home with our [soul kit](https://github.com/subtexture-org/git-lex-kit-soul). ✨

Full git-lex documentation is [here](https://github.com/subtexture-org/git-lex/blob/main/docs/index.md)

## Installation

```bash
cargo install --git https://github.com/subtexture-org/git-lex --locked
```

*(Prebuilt binaries for macOS and Linux are also available on the [Releases](https://github.com/subtexture-org/git-lex/releases) page).*

---

## Quick Start

```bash
mkdir my-graph && cd my-graph && git init
git lex init --kit soul --org local --store nova   # set up .lex/ with the soul kit
git lex status                                     # check the setup
git lex create note first-idea                     # scaffold a typed document
git lex save "my first note"                       # validate + commit; nudges gitlexd
git lex sync                                       # compile committed history into the store

# SPARQL you type, asked of the synced store through gitlexd (started if needed):
git lex sparql "SELECT * WHERE { ?s ?p ?o } LIMIT 10"

# The same question over the working tree, built in memory, no daemon:
git lex direct "SELECT * WHERE { ?s ?p ?o } LIMIT 10"

# Stored queries: list them, then run one by its id
git lex query
git lex query '<soul/Query/soul-kit-recent>'
```

`--org` and `--store` name the store (its address is
`https://subtexture.org/<org>/<store>/`); leave them off and `init` asks, or pass
`--yes` to take the suggested answers. `git lex status` says what is set up
and exits 1, with one line saying what to do, when something is wrong.

---

## Why git-lex?

Most knowledge management tools, wikis, and agent memory architectures force you into an awkward split: either you keep notes in simple text files and lose structured, relational querying, or you maintain a complex external database (like Neo4j, vector stores, or triplestores) that drifts out of sync with your files and version control.

Git-lex bridges this divide by making Git itself your knowledge graph. Git already provides cryptographic identity, distributed branching, human/agent authorship, and an immutable commit timeline. By layering a W3C RDF 1.2 semantic index directly over your repository, git-lex gives you the power of SPARQL queries, schema validation, and historical time-travel—while your files remain clean, portable Markdown you can edit with any editor or AI coding agent.

Whether you are creating a persistent cognitive memory store for an autonomous agent (a "soul repo"), organizing a technical codebase, or curating personal research notes, git-lex ensures your knowledge is verifiable, durable, and completely under your control.

---

## Features

- **Git is the Database**: No external database to keep running. Your repository is the database, and the graph is derived directly from your committed files and working tree. Does not alter Git usage in any way. One small local service, `gitlexd`, keeps each repository's graph synced and answers queries; `git lex direct` works without it.
- **Fast Performance**: Written in Rust and backed by embedded Oxigraph. Git-lex is blazingly fast—many queries run in sub-12ms, making agent tool-call loops and interactive CLI querying virtually instantaneous.
- **Built for Agents from the Ground Up**: Simple, agent-friendly command-line tooling and interfaces your agents will love. Clean CLI commands, `--json` output flags for reliable machine parsing, pre-commit validation gates that prevent hallucinated schema drift, and `export-spine` to export compact semantic indexes tailored for LLM context caches.
- **Markdown-First Authoring**: Write natural Markdown notes and link them using standard markdown syntax. Lightweight YAML frontmatter defines typed properties that extract into graph statements automatically.
- **Standard SPARQL 1.2 Querying**: Query your entire graph, history included, with `git lex sparql` (through `gitlexd`, backed by the embedded Oxigraph store), run saved queries with `git lex query '<id>'`, or ask a fresh in-memory view of the working tree with `git lex direct`.
- **SHACL Pre-Commit Validation**: Prevent broken links, missing fields, and typos before they reach history. The `git lex save` command validates your documents against declarative SHACL shapes at commit time, catching errors early.
- **Files and Things Duality**: Move, rename, or reorganize files without breaking graph relations. Git-lex distinguishes between the physical file path (File Plane) and the persistent semantic concept (Thing Plane) it expresses.
- **Temporal History & Provenance**: Powered by RDF 1.2 triple terms, every statement in the graph knows exactly which commit and file asserted or retracted it. Query what was true at any point in your repo's history.
- **Modular Kit Ecosystem**: Customize your graph's ontology and document scaffolding for specific domains. Install official kits like `soul` for personal and agent memory and `copia` on top of it, or author custom kits with your own shapes and templates. Kits are fetched from GitHub.
- **Local SPARQL Endpoint**: `gitlexd` serves a standards-compliant SPARQL endpoint for every git-lex repository on the machine, on localhost, for any client that speaks HTTP.

---

## License

[Unlicense](LICENSE) — public domain.
