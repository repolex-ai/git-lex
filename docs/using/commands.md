# Commands

`git lex --help` gives the full reference (the binary maintains its own man
page), and every subcommand answers `--help` too.

| Command | What it does |
|---|---|
| `git lex init [<dir>] [--kit <kit>] [--org <org>] [--store <name>] [--agent-name <name>] [--yes] [--json]` | Set up git-lex in a repository (offers Git initialization if needed; base kit always installed, `--kit` adds a domain kit). `--org` and `--store` name the store, whose address is `https://subtexture.org/<org>/<store>/`; any name not given is asked for. `--agent-name` is the name saves are signed with, for a kit that asks for one. `--yes` asks nothing and takes the suggested answers; `--json` prints one JSON object on standard output. Only `init` creates `.lex/`. See [Getting Started](getting-started.md#initializing-init). |
| `git lex status [--json]` | Check this store's setup: its names and address, its kits, the pre-commit hook, the machine's list of stores, and gitlexd. Changes nothing. Exits 1 when something is wrong, with one line saying what to do. |
| `git lex create <type> [id] [--list] [--json]` | Scaffold a new document of a kit type; `--list` lists creatable classes. |
| `git lex save ["msg"] [--dry-run] [--mechanical]` | Stage, validate, extract, commit; `--dry-run` runs every gate, commits nothing; `--mechanical` marks a commit that only reshapes files (a key renamed by a script), so it does not move any document's `updatedDate`. Nudges `gitlexd` after committing. |
| `git lex sync [--rebuild]` | Compile committed history into the persistent store (Oxigraph). Handed to `gitlexd` when running (waits for result); prints a per-phase elapsed timing breakdown. `--rebuild` builds the whole store again from the first commit; the old store keeps answering until the new one is ready. Refuses without `.lex/repo.yml`. |
| `git lex export-spine` | Write the semantic index as one TSV spine for LLM context caches (`.lex/_ignore/spine/<synced-commit>.spine.tsv`). |
| `git lex --skill` | Print the agent manual plus this repo's compact ontology (every class and property of the installed kits). The same text is kept current in `.lex/COMPACT-ONTOLOGY.md`. |
| `git lex sparql "SPARQL" [--json]` | Run SPARQL you type against the synced store, through `gitlexd`: current state and full history. Starts `gitlexd` if it is not running. |
| `git lex direct "SPARQL" [--json]` | Run SPARQL you type against a fresh in-memory view of the working tree (unsaved edits included, no history, no `gitlexd` needed). Follows the shell's current directory. |
| `git lex query ['<id>' [name=value ...]] [--json]` | Run a stored query by its id, quoted: `git lex query '<soul/Query/soul-kit-recent>'`. Alone, lists the stored queries with their service. Runs only queries whose `service` is `git-lex`; any other is refused and named for `syrinx query '<id>'`. |
| `git lex list [--json]` | List every document class the installed kits define. |
| `git lex kit-add <kit>` | Add an optional kit (`scope: optional` in `kit.yml`), for example `git lex kit-add copia`. |
| `git lex kit-update` | Fetch every installed kit again from GitHub, at the tip of its `main` branch, and overwrite the files it ships (a kit named after it is accepted, and every kit is still refreshed: kits depend on the base kit, so they move together). Converges files, reconciles hooks, mirrors ontologies, and regenerates SHACL shapes and templates. See [Kits](kits.md#where-a-kit-comes-from). |
| `git lex kit-check [<folder>]` | Check a kit's folder before release: the ontology's place, parse and namespace; every shipped document's class, `<kit>-kit-` name and `kitManaged`; every Query's service; every stored-query id the kit mentions. Reads only; exits non-zero when it finds a problem. |
| `git lex kit-remove <kit> [--force]` | Remove an optional kit (prompts before deleting content folders unless `--force`). |
| `git lex nuke` | Remove git-lex from a repository: tells `gitlexd` to drop the soul, removes `.lex/`, cleans every git-lex line from `.gitignore`, sweeps leftovers, commits and pushes the removal. Preserves content files and Git history. |
| `git lex identity <subcommand>` | The agent's own key and token; see [Identity](#identity) below. |
| `git lex soul session [--json]` | Inspect active session attestation, genesis SHA, verified substrate, and session hash. |
| `git lex soul voice [<msg>] [--list]` | Attach or read sovereign voice reflections on the commit tree via `git notes` (`refs/notes/soul/voice`). |

The `--json` flags emit machine-readable output on stdout (SPARQL 1.1 JSON
Results for `sparql`, `direct` and `query`; one JSON object for `init` and
`status`; JSON summaries for `create`, `list`, and `soul session`).

## Two doors for SPARQL you type

- **`git lex sparql "…"`** asks the synced store through `gitlexd`. It sees
  what has been committed and synced, with the full history of every
  statement. It asks the repository your session started in (under an agent
  harness, the folder the harness was started in), whatever directory the
  shell is in now.
- **`git lex direct "…"`** builds a view of the working tree in memory on
  every run. It sees your files as they are now, saved or not, plus the git
  commit layer, and has no statement history. It follows the shell's current
  directory and needs nothing running.

## Stored queries

A stored query is a Query document: one you write in your repository (for
example in `Soul/Query/`, made with `git lex create query <name>`), or one a
kit delivers. Each is run by its id, exactly as stored, in quotes:

```bash
git lex query                                  # list them, with their service
git lex query '<soul/Query/soul-kit-recent>'   # run one
```

`git lex direct` does not run stored queries. See
[Querying](queries.md#stored-queries) for the document's shape and its
parameters.

## Identity

`git lex identity` holds the agent's own signing key and the tokens made
from it. A soul gets its key at `init`.

| Command | What it does |
|---|---|
| `git lex identity bind` | Say that this folder is this agent: make its key (once) and list the public half on this machine. |
| `git lex identity show` | Show which agent this session is and how long its token has left. |
| `git lex identity token [--owner \| --service <name>]` | Print this session's agent token, for an `Authorization: Bearer` header. `--owner` prints the token of the person the machine belongs to (refused inside an agent's session); `--service` prints the token of a service acting under a grant. |
| `git lex identity grant <service> --scope "<engine>:read ..." [--days <n>]` | Let a service act for you: it gets its own key, and a grant you sign saying what it may do and for how many days (8 to 366, default 90). Each scope word is `engine:read` or `engine:write`. |
| `git lex identity grants` | List the grants on this machine. |
| `git lex identity revoke <service>` | End a service's grant now; its tokens stop being accepted at once. |
| `git lex identity check` | Check a token read from standard input and print who it speaks for (exit 1 when it is refused). |
| `git lex identity owner` | Say that this folder's identity is the person this machine belongs to (run by that person, from a plain terminal). |
| `git lex identity retire <id>` | End an agent's current key (lost or copied), named by its repo's full first-commit hash; what it signed before still verifies. |

## gitlexd

`gitlexd` is the local service that holds each repository's store, syncs on commits, and answers SPARQL over HTTP on port 7880.

| Command | What it does |
|---|---|
| `gitlexd` | Run in the foreground; exits immediately if one is already running. |
| `gitlexd start` | Stop any other gitlexd on this machine, then run in this terminal. |
| `gitlexd restart` | Stop any other gitlexd on this machine, then run in this terminal. |
| `gitlexd stop` | Stop every gitlexd on this machine and exit. |
| `gitlexd status` | Report whether one is running, and list each soul it holds with its synced-to commit. |

`git lex sparql` and `git lex query` start gitlexd when none is running; there is never
more than one (the port is the lock). Repositories initialized after `gitlexd` starts join dynamically on their first request without requiring a restart. See [gitlexd](gitlexd.md).

There is also an internal `git lex hook` subcommand — it is the entrypoint Git's
pre-commit hook calls, not intended for direct use.
