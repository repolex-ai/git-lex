# Getting Started

This guide will walk you through installing `git-lex`, initializing a new repository, and performing your first workflow.

---

## Installation

You can install `git-lex` using Cargo:

```bash
cargo install --git https://github.com/subtexture-org/git-lex --locked
```

Or from a local clone:

```bash
cargo install --path . --locked
```

This installs two binaries:
* `git-lex`: The core command-line utility. Since it is prefixed with `git-`, Git automatically discovers it, allowing you to invoke it as `git lex`.
* `gitlexd`: The local service that keeps every git-lex repository's graph synced and answers `git lex sparql` and `git lex query`. See [gitlexd](gitlexd.md).

> [!NOTE]
> Installing the CLI also registers a man page. You can access help documentation at any time by running `git lex --help` or `man git-lex`.

---

## Initializing Your First Repository

The first run, in a new folder:

```bash
mkdir my-graph && cd my-graph && git init
git lex init --kit soul --org local --store nova   # Set up git-lex with the soul kit
git lex status                                     # Check the setup
git lex create note first-idea                     # Scaffold a new document
git lex save "first save"                          # Commit; validation + extraction run automatically
git lex sync                                       # Build and update the synced store
git lex sparql "SELECT * WHERE { ?s ?p ?o } LIMIT 10"   # SPARQL you type, through gitlexd
git lex direct "SELECT * WHERE { ?s ?p ?o } LIMIT 10"   # The working tree, in memory
git lex query                                           # List the stored queries
git lex query '<soul/Query/soul-kit-recent>'            # Run one by its id
```

### Initializing (`init`)
`git lex init [<dir>]` sets up git-lex in the current directory, or in `<dir>`:

1. If the folder is not yet a Git repository, it offers to run `git init`.
2. It downloads the base kit and, with `--kit`, a domain kit on top (for
   example `soul`) from GitHub. See [Kits](kits.md) for where kits come from.
3. It names the store. Every store has an org and a store name, and its
   address is `https://subtexture.org/<org>/<store>/`. Pass them as `--org` and
   `--store`; leave them off and `init` asks, suggesting `local` for the org
   and the folder's name for the store. Both are lowercase letters and digits
   (a plain store name may also have dashes) with at least one letter from `g`
   to `z`. For a soul, the store name is the agent's username.
4. It generates the SHACL validation shapes, the class folders and a
   `__ClassName.md` template for each document type, and `README.lex.md`.
5. It installs the pre-commit hook that runs extraction and validation.
6. It makes the first commit if the repository has none, gives a soul its own
   signing key (see `git lex identity` in [Commands](commands.md)), commits
   the setup files, and lists the repository in `~/.lex/repos.json` so
   `gitlexd` can find it.

It ends by printing the store's name, its address and the next commands to
run. `--yes` (`-y`) answers yes to every question and takes the suggested
answer for every name not given, so nothing is asked; `--json` prints one JSON
object on standard output (`ok`, `path`, `org`, `store`, `kit`, `kits`,
`isSoul`, `address`) and sends everything else to standard error.

> [!NOTE]
> **Only `git lex init` creates `.lex/`.** Subcommands such as `sync` and `sparql` refuse to run in a repository without `.lex/repo.yml`. Running `git lex init` again in a set-up repository asks before refreshing the kit and ontology files; your documents, extractions and the names in `repo.yml` are kept.

### Checking the setup (`status`)
`git lex status` reads the setup and changes nothing: the store's names and
address, its kits, whether it is a soul, the pre-commit hook, the machine's
list of stores, and whether `gitlexd` is running and holds this store. When
something is wrong it says what to do in one line and exits 1. `--json`
prints the same as one JSON object.

### Scaffolding (`create`)
The `git lex create <type> <id>` command initializes a new Markdown document of the specified class. It generates the required YAML frontmatter structure and prints the location of the new file. Use `--list` to see all creatable classes.

### Committing (`save`)
`git lex save "message"` is the unified entrypoint for committing changes. It stages your files, extracts frontmatter attributes into `.lex/extract/` sidecars, runs SHACL validation checks, commits the result, and nudges `gitlexd` when it is running.

### Syncing (`sync`)
`git lex sync` processes your Git history, compiling committed facts and events into the persistent Oxigraph store. When `gitlexd` is running, `sync` hands the work to the daemon and waits for completion. Every sync reports a per-phase elapsed timing breakdown.

### Querying (`sparql`, `direct` and `query`)
* **`git lex sparql "<sparql>"`**: SPARQL you type, asked of your repository's synced store through `gitlexd`. Includes statement history, full commits, and document facts. Starts `gitlexd` automatically if none is running.
* **`git lex direct "<sparql>"`**: SPARQL over an in-memory graph of your current working tree (uncommitted edits included). Needs no daemon, but has no statement history.
* **`git lex query '<id>'`**: Runs a stored query, a Query document in your repository or delivered by a kit, by its id. `git lex query` alone lists them. See [Querying](queries.md#stored-queries).

`sparql` and `query` ask the repository your session started in; `direct`
reads the repository the shell is in now.

---

## Validation at the Gate

The most important concept to understand when using `git-lex` is that **`git lex save` is the only safe write path.** 

Every save action extracts your Markdown frontmatter, reconciles it with the graph, and validates it against your kit's rules. If validation fails, the commit is blocked, and no invalid data enters the repository history.

> [!IMPORTANT]
> To preview a commit and check for validation errors without committing changes, run the dry-run flag:
> ```bash
> git lex save --dry-run
> ```

---

## Troubleshooting & Best Practices

### Git Identity Setup
`git-lex` relies on Git metadata for authorship and provenance. Ensure your local Git configuration is set before running your first save:
```bash
git config --global user.name "Your Name"
git config --global user.email "your.email@domain.com"
```

### Common Validation Failures
* **Missing Identifiers:** If you see a warning about a missing identifier property (such as `soul.Note.noteId`), add the suggested ID key-value pair to your document's frontmatter.
* **Property Collisions:** Repeated keys in a single YAML block are invalid and will cause `save` to reject the commit. Always format multiple values using a standard YAML list block rather than repeating the key.
