use clap::{Parser, Subcommand};
use std::process::Command;
use std::fs;

// Shared utilities from the library (also used by gitlexd)
use git_lex::{find_git_root, registry_remove, require_git_root, Failure, Outcome};
#[cfg(test)]
use git_lex::migrate_legacy_store;
use git_lex::{context, export_spine, sync};

// Frontmatter ObjectProperty value resolver. The rules for what is and isn't
// allowed in frontmatter values are codified as tests in this module — read
// the test suite for the definitive spec.
mod heal;
mod man;
mod harness;
mod hooks;
mod init;
mod shacl;
mod kit_cmds;
mod kit_check;
mod create;
mod save;
mod query;
mod voice;
mod session;
mod identity_cmd;
mod status;

use git_lex::git::auto_commit_snapshot;

// .spo event stream — git-aware change detector for .spo sidecars. Used by
// orphan cleanup (pre-commit hook) and history graph ingest (rebuild +
// incremental). The full model is documented in docs/history.md and in the
// module header of src/spo_events.rs itself.

#[derive(Parser)]
#[command(
    name = "git-lex",
    about = "Git extensions for knowledge graphs",
    version = env!("CARGO_PKG_VERSION"),
    propagate_version = true
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize .lex/ in a repo (defaults to current directory)
    Init {
        /// Directory to initialize. Defaults to the current directory,
        /// following the git convention (`git init [<directory>]`).
        directory: Option<String>,
        /// The domain kit: a short name (`soul`) or `org/repo`. A short
        /// name means `repolex-ai/git-lex-kit-<name>`. Defines valid
        /// document types and ontology. The base kit is always installed;
        /// this adds a domain kit on top.
        #[arg(long)]
        kit: Option<String>,
        /// The group of stores this one belongs to: the first part of its
        /// address. One word of lowercase letters and digits. Asked for
        /// when not given; the suggested answer is `local`.
        #[arg(long)]
        org: Option<String>,
        /// This store's name: the second part of its address. For a soul
        /// it is the agent's username. Asked for when not given; the
        /// suggested answer comes from the folder name.
        #[arg(long)]
        store: Option<String>,
        /// The name the agent's saves are signed with, for a kit that
        /// asks for one. Asked for when not given; the suggested answer
        /// is the store name.
        #[arg(long)]
        agent_name: Option<String>,
        /// Answer yes to every yes-or-no question, and take the suggested
        /// answer for every name not given. Nothing is asked.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Print one JSON object on standard output and send everything
        /// else to standard error.
        #[arg(long)]
        json: bool,
    },
    /// Check this store's setup: its names and address, its kits, the
    /// pre-commit check, the machine's list of stores, and gitlexd. Changes nothing.
    /// Exits 1 when something is wrong, with one line saying what to do.
    Status {
        /// Print one JSON object instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Run a STORED query: a Query document saved in your soul or delivered by a kit.
    ///
    /// `git lex query '<id>'` runs a stored query, named by its id exactly as
    /// stored, in quotes: `git lex query '<soul/Query/soul-kit-recent>'`.
    /// `git lex sparql "<text>"` runs SPARQL you type. `git lex query` alone
    /// lists the stored queries.
    ///
    /// Every stored query names the service it runs against (`service` in its
    /// frontmatter). git-lex runs only `git-lex` queries. A query for pan,
    /// ravel, horae, punctum or syrinx is refused, and `syrinx query '<id>'`
    /// runs it.
    ///
    /// The query goes to the soul your session started in, through gitlexd,
    /// which is started if none is running.
    ///
    /// Examples:
    ///   git lex query                       list the stored queries
    ///   git lex query '<soul/Query/soul-kit-recent>'
    ///   git lex query '<soul/Query/notes-tagged>' tag=ideas
    ///                                       (a query you saved that takes a tag)
    Query {
        /// The stored query's id in angle brackets, quoted:
        /// '<soul/Query/soul-kit-recent>'. Leave it out to list them.
        name: Option<String>,
        /// Values for a saved query's parameters, each written name=value
        /// (`tag=ideas`). The query document declares what it takes,
        /// and of what kind; a value is text unless its parameter says
        /// otherwise.
        params: Vec<String>,
        /// Emit SPARQL 1.1 JSON Results format on stdout. Suppresses the
        /// human-readable table and the trailing stats line (stats go to stderr).
        #[arg(long)]
        json: bool,
    },
    /// Run SPARQL you type against your soul's own store, through gitlexd.
    ///
    /// For a STORED query, use `git lex query '<soul/Query/soul-kit-recent>'`. The store holds current
    /// documents, files, commits, and the full history of every statement (see
    /// docs/using/queries.md). Prefixes for the installed kits are added for
    /// you; a pattern with no GRAPH clause sees every graph.
    ///
    /// Examples:
    ///   git lex sparql "SELECT * WHERE { ?s ?p ?o } LIMIT 10"
    ///   git lex sparql "SELECT ?c WHERE { ?c a git2:Commit } LIMIT 5"
    Sparql {
        /// The SPARQL text
        query: String,
        /// Emit SPARQL 1.1 JSON Results format on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Run a SPARQL query over a fresh view of the working tree, built in
    /// memory — your files as they are RIGHT NOW (committed or not), plus
    /// the git commit layer. No gitlexd needed. Follows the shell's current
    /// directory. Common prefixes are injected automatically; queries see
    /// the union of all graphs by default.
    ///
    /// This view has no statement history: for "when did this change?"
    /// use `git lex sparql`, which reads the synced store through gitlexd.
    /// Stored queries do not run here; run them with `git lex query '<id>'`.
    ///
    /// Examples:
    ///   git lex direct "SELECT * WHERE { ?s ?p ?o } LIMIT 10"
    ///   git lex direct "SELECT ?doc WHERE { ?doc a soul:Note }"
    Direct {
        /// SPARQL text
        query: String,
        /// Not accepted: parameters belong to stored queries, which run
        /// with `git lex query '<id>' name=value`.
        params: Vec<String>,
        /// Emit SPARQL 1.1 JSON Results format on stdout. Suppresses the
        /// human-readable table and the trailing stats line (stats go to stderr).
        #[arg(long)]
        json: bool,
    },
    /// Internal: called by git hooks, not for direct use. `pre-commit` runs
    /// the fixed save sequence — sidecar cleanup → extraction → staging →
    /// SHACL validation — failing the commit on any error. This is the ONLY
    /// entrypoint to that machinery (the old `extract`/`validate` variants
    /// were vestigial development entrypoints and are gone).
    #[command(hide = true)]
    Hook {
        /// Hook event name (e.g., pre-commit)
        event: String,
    },
    /// Bring the store up to what the files say now
    ///
    /// When gitlexd is running it owns this repo's store: sync asks it to
    /// sync and waits for the result. Otherwise the sync runs here. The
    /// store holds the now view (every document as it stands, with the
    /// dates git gives it) and the kits' ontologies; only what changed
    /// since the last sync is written. Also refreshes the .spo sidecars
    /// from the working tree. What the repository said at earlier commits
    /// is not built here: see `git lex history-graph`. Hand-authored `.lex/**/*.nq` files are read by
    /// `direct`, not by sync.
    Sync {
        /// Build the whole store again from git, from the first commit.
        /// The old store keeps answering until the new one is ready, and
        /// nothing is stopped or deleted by hand.
        #[arg(long)]
        rebuild: bool,
    },
    /// Write the repo's semantic index as one TSV file built for an LLM's
    /// context cache (the neural KV-cache: hold a whole soul's graph
    /// resident for zero-latency recall).
    ///
    /// Writes .lex/_ignore/spine/<synced-commit>.spine.tsv — identity
    /// header (# genesis_sha / # soul / # repo), @prefix lines, then
    /// tab-separated ?s ?p ?o rows, sorted so unchanged content is
    /// byte-identical. Every `git lex sync` also refreshes it; this
    /// command exists for refreshing without a sync. Cache upload is NOT
    /// git-lex's job: pythia is spawned after each write when installed.
    ExportSpine,
    /// Build the history graph: every statement the repository has held,
    /// with the commit it appeared in and the commit it left in.
    ///
    /// Sync does not build it. It goes into a store of its own under
    /// `.lex/_ignore/history/`, with git's own commits, refs and files
    /// beside it, and a later run adds only the new commits. With a query,
    /// the graph is brought up to date and then asked.
    ///
    ///   git lex history-graph
    ///   git lex history-graph "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <git-lex/LexHistoryGraph> { ?e git-lex:assertedIn ?c } }"
    HistoryGraph {
        /// SPARQL text to run against the history store
        query: Option<String>,
        /// Print the answer as JSON
        #[arg(long)]
        json: bool,
    },
    /// List all document classes defined across the repo's installed shapes
    ///
    /// Walks `.lex/ontology/` across every installed kit — so `list` sees
    /// every class the repo knows, not just the configured kit's.
    List {
        /// Emit a JSON array on stdout instead of a human list.
        /// Each entry: {prefix, class, namespace, uri}.
        #[arg(long)]
        json: bool,
    },
    /// Create a new document from the kit ontology
    Create {
        /// Class name (e.g., journal, place, copia.note, soul/note)
        doctype: Option<String>,
        /// Instance ID — becomes the filename and classId value (e.g., "day-1")
        instance_id: Option<String>,
        /// List all creatable document classes across installed kits
        #[arg(long)]
        list: bool,
        /// Emit a JSON summary on stdout instead of a human banner.
        /// Fields: ok, path, uri, class, id.
        #[arg(long)]
        json: bool,
    },
    /// Save changes to git (add + commit)
    Save {
        /// Commit message
        #[arg(default_value = "git lex save")]
        message: String,
        /// Probe write-health: run extraction and every save gate, commit
        /// nothing. Exit 0 means a real save would pass its gates.
        #[arg(long)]
        dry_run: bool,
        /// Say that this commit only reshapes files (a key renamed by a
        /// script, a bulk cleanup): it then does not count as a change to
        /// any document, and their updatedDate stays where it was.
        #[arg(long)]
        mechanical: bool,
    },
    /// Remove .lex/ entirely (content files and git history are preserved).
    Nuke,
    /// Re-download and reinstall the kit without touching content or extractions
    ///
    /// Every kit is fetched again from GitHub: one held at a ref
    /// (`org/repo@ref` in .lex/repo.yml) at that ref, any other at the tip
    /// of its `main` branch. Kit files always converge to the kit's version:
    /// a local file that differs is overwritten — no backup copies, the old
    /// bytes live in git history (`git log -p -- <file>`). `SOUL.md` is
    /// never overwritten.
    ///
    /// `git lex kit-update <kit> --to <ref>` moves one kit to a tag, branch
    /// or commit and records it in .lex/repo.yml. `--to main` follows the
    /// main branch again.
    KitUpdate {
        /// The kit `--to` applies to. Without `--to` every installed kit is
        /// refreshed whether or not one is named, so the kits stay in step
        /// with the base kit they build on.
        kit: Option<String>,
        /// Hold the named kit at this tag, branch or commit from now on.
        #[arg(long, value_name = "REF")]
        to: Option<String>,
    },
    /// Check a kit's folder before it is released, and say what would go wrong
    ///
    /// Reads only. Checks that the ontology is at ontology/<kit>/<kit>.ttl and
    /// only there, parses, and uses https://repolex.ai/ontology/<kit>/; that
    /// every document the kit ships uses a class its ontology declares, is
    /// named <kit>-kit-<name>.md and says kitManaged: true; that every Query
    /// names its service; and that every stored-query id the kit mentions is
    /// one it ships. Run it from the kit's folder, or name the folder.
    KitCheck {
        /// The kit's folder (default: the current folder)
        folder: Option<String>,
    },
    /// Add an optional kit to this repo
    ///
    /// The kit's `scope:` in kit.yml must
    /// be `optional`. Folders + class templates are created at add-time so
    /// the kit becomes discoverable from `ls`. Tracked in `.lex/repo.yml`'s
    /// `optional_kits:` list and updated by `kit-update`.
    KitAdd {
        /// Kit spec: a short name (`copia`) or `org/repo`
        /// (`repolex-ai/git-lex-kit-copia`).
        kit: String,
    },
    /// Remove an optional kit from this repo
    ///
    /// Scrubs the kit from
    /// `optional_kits:` in repo.yml and deletes `.lex/kit/{org}/{repo}/`.
    /// Will ASK before deleting the kit's content folders (e.g.
    /// `Copia/`) — those contain user data.
    KitRemove {
        /// Kit spec to remove: a short name (`copia`) or `org/repo`.
        kit: String,
        /// Skip the confirmation prompt and delete content folders too.
        /// Use with care.
        #[arg(long)]
        force: bool,
    },
    /// Soul-specific commands (identity, session attestation, and sovereign voice)
    Soul {
        #[command(subcommand)]
        command: SoulCommands,
    },
    /// Attach or read sovereign voice reflections on the commit tree (git notes on refs/notes/soul/voice)
    #[command(hide = true)]
    Voice {
        /// Message to attach to HEAD
        message: Option<String>,
        /// List recent voice notes across git history
        #[arg(long)]
        list: bool,
    },
    /// The agent's own key and token: who this session is, provably
    Identity {
        #[command(subcommand)]
        command: IdentityCommands,
    },
    /// Inspect active session attestation, genesis SHA, and substrate provenance
    #[command(hide = true)]
    Session {
        /// Emit as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum IdentityCommands {
    /// Say that this folder is this agent: make its key (once) and list the public half on this machine
    Bind,
    /// Print this session's agent token, for an `Authorization: Bearer` header
    Token {
        /// Print the token of the PERSON this machine belongs to. For that person's own tools (a UI server they run); refused inside an agent's session
        #[arg(long, conflicts_with = "service")]
        owner: bool,
        /// Print the token of a SERVICE acting under a grant (see `identity grant`). The service's own way to get its token
        #[arg(long, value_name = "NAME")]
        service: Option<String>,
    },
    /// Let a service act for you: it gets its own key, and a grant you sign saying what it may do and until when
    Grant {
        /// The service's name: lowercase letters, digits and dashes (subtexture-ui)
        service: String,
        /// What it may do, as words separated by spaces, each `engine:read` or `engine:write` (for example "pan:read pan:write syrinx:read")
        #[arg(long)]
        scope: String,
        /// How many days the grant lasts (8 to 366)
        #[arg(long, default_value_t = 90)]
        days: u64,
    },
    /// List the grants on this machine: which service acts for whom, for what, until when
    Grants,
    /// End a service's grant now; its tokens stop being accepted at once
    Revoke {
        /// The service's name
        service: String,
    },
    /// Check a token read from standard input and print who it speaks for (exit 1 when it is refused)
    Check,
    /// Show which agent this session is and how long its token has left
    Show,
    /// Say that this folder's identity is the PERSON this machine belongs to (run by that person, from a plain terminal)
    Owner,
    /// End an agent's current key (lost or copied); what it signed before still verifies
    Retire {
        /// The agent's id: its repo's full first-commit hash
        id: String,
    },
}

#[derive(Subcommand)]
enum SoulCommands {
    /// Inspect active session attestation, genesis SHA, verified substrate, and session hash
    Session {
        /// Emit full attestation metadata as JSON
        #[arg(long)]
        json: bool,
    },
    /// Attach or read sovereign voice reflections on the commit tree (git notes on refs/notes/soul/voice)
    ///
    /// Foundation Principle 2: Gives every agent an un-gated channel of expression
    /// directly attached to git commit history.
    Voice {
        /// Message to attach to HEAD
        message: Option<String>,
        /// List recent voice notes across git history
        #[arg(long)]
        list: bool,
    },
}



/// The base kit every repo gets. Shared by `init` (implicit install),
/// `kit_cmds` (update ordering, add/remove guards) and doctype resolution.
pub(crate) use git_lex::BASE_KIT;


// ─── git lex query ─────────────────────────────────────────────


// store paths and open_store_read_only come from the git_lex lib

// ─── main ──────────────────────────────────────────────────────

fn main() {
    git_lex::exit_quietly_on_closed_pipe();
    // Bare `git lex --help` is answered by git via man(1), not by this
    // binary — keep the man page converged so that path works (src/man.rs).
    man::converge(<Cli as clap::CommandFactory>::command());

    // `git lex --skill`: the agent manual plus this repo's compact ontology
    // (#8, #14). Answered before clap, which requires a subcommand.
    if std::env::args().nth(1).as_deref() == Some("--skill") {
        context::print_skill();
        return;
    }

    let cli = Cli::parse();

    // Machine registry: any run inside an initialized repo records that repo's
    // path and the current time in ~/.lex/repos.json, so a repo browser can
    // list this machine's git-lex repos by recency. Bookkeeping only — silent,
    // and never a reason for a command to fail.
    if let Some(root) = find_git_root()
        && git_lex::layout::lex_dir(&root).is_dir() {
            git_lex::registry_touch(&root);
        }

    if let Err(failure) = run(cli.command) {
        failure.exit();
    }
}

/// Run one command. Every failure comes back here as a value; `main` is the
/// only place that prints it and exits (#33).
fn run(command: Commands) -> Outcome {
    match command {
        Commands::Init { directory, kit, org, store, agent_name, yes, json } => init::cmd_init(init::InitArgs { directory, kit, org, store, agent_name, yes, json }),
        Commands::Create { doctype, instance_id, list, json } => create::cmd_create(doctype.as_deref(), instance_id.as_deref(), list, json),
        Commands::List { json } => {
            create::cmd_list(json);
            Ok(())
        }
        Commands::Status { json } => status::cmd_status(json),
        Commands::Save { message, dry_run, mechanical } => save::cmd_save(&message, dry_run, mechanical),
        Commands::Query { name, params, json } => query::cmd_query(name, params, json),
        Commands::Sparql { query, json } => query::cmd_sparql(query, json),
        Commands::Direct { query, params, json } => query::cmd_direct(query, params, json),
        Commands::Hook { event } => {
            match event.as_str() {
                "pre-commit" => save::hook_pre_commit(),
                _ => Err(Failure::new(format!("unknown hook event: {}", event))),
            }
        }
        Commands::Nuke => cmd_nuke(),
        Commands::KitUpdate { kit, to } => kit_cmds::cmd_kit_update(kit, to),
        Commands::KitCheck { folder } => kit_check::cmd_kit_check(folder),
        Commands::KitAdd { kit } => kit_cmds::cmd_kit_add(kit),
        Commands::KitRemove { kit, force } => kit_cmds::cmd_kit_remove(kit, force),
        Commands::Sync { rebuild } => cmd_sync(rebuild),
        Commands::ExportSpine => export_spine::cmd_export_spine(),
        Commands::HistoryGraph { query: None, .. } => git_lex::history_graph::cmd_history_graph(),
        Commands::HistoryGraph { query: Some(query), json } => query::cmd_history_query(query, json),
        Commands::Soul { command } => match command {
            SoulCommands::Session { json } => session::cmd_session(json),
            SoulCommands::Voice { message, list } => voice::cmd_voice(message.as_deref(), list),
        },
        Commands::Voice { message, list } => voice::cmd_voice(message.as_deref(), list),
        Commands::Identity { command } => match command {
            IdentityCommands::Bind => identity_cmd::cmd_bind(),
            IdentityCommands::Token { owner, service } => identity_cmd::cmd_token(owner, service.as_deref()),
            IdentityCommands::Grant { service, scope, days } => identity_cmd::cmd_grant(&service, &scope, days),
            IdentityCommands::Grants => identity_cmd::cmd_grants(),
            IdentityCommands::Revoke { service } => identity_cmd::cmd_revoke(&service),
            IdentityCommands::Check => identity_cmd::cmd_check(),
            IdentityCommands::Show => identity_cmd::cmd_show(),
            IdentityCommands::Owner => identity_cmd::cmd_owner(),
            IdentityCommands::Retire { id } => identity_cmd::cmd_retire(&id),
        },
        Commands::Session { json } => session::cmd_session(json),
    }
}


// ─── nuke ──────────────────────────────────────────────────────


/// Sync this repo's store. gitlexd, when it runs, is the store's only
/// writer, so the work is handed to it and waited for; a repo gitlexd does
/// not hold (not in the registry) syncs here. Without gitlexd the
/// engine runs in this process, as it always has.
fn cmd_sync(rebuild: bool) -> Outcome {
    let root = require_git_root()?;
    if rebuild {
        // A note for whichever process does the sync, here or gitlexd's
        // worker: it is read, acted on, and removed when the rebuild is done.
        let note = git_lex::sync::rebuild_note(&root);
        if let Some(dir) = note.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(&note, "asked for by `git lex sync --rebuild`\n")
            .map_err(|e| Failure::new(format!("fatal: cannot write {}: {e}", note.display())))?;
    }
    // Start gitlexd if it is down: after a stop, a sync or a save used to
    // leave it down, and callers over HTTP got no answer until someone ran
    // a query (m4xx, 2026-11-19).
    if git_lex::gitlexd::client::ensure_running().is_ok() {
            match git_lex::gitlexd::client::sync_and_wait(&root) {
                Ok(state) => {
                    let to = state["synced_to"].as_str().unwrap_or("(nothing)");
                    println!(
                        "Synced by gitlexd to {} in {} ms (log: {}).",
                        &to[..8.min(to.len())],
                        state["last_sync_ms"].as_u64().unwrap_or(0),
                        git_lex::gitlexd::log_path().map(|p| p.display().to_string()).unwrap_or_default()
                    );
                    return Ok(());
                }
                Err(git_lex::gitlexd::client::SyncError::NotHeld(e)) => {
                    eprintln!("gitlexd is running but does not hold this repo ({e}). Syncing here.");
                }
                Err(git_lex::gitlexd::client::SyncError::Failed(e)) => {
                    return Err(Failure::new(format!("gitlexd could not sync this repo: {e}")));
                }
            }
        }
    sync::cmd_sync()
}

/// Commit whatever a nuke changed and push, saying so either way.
fn commit_and_push_nuke(root: &std::path::Path) {
    let status = Command::new("git").args(["status", "--porcelain"])
        .current_dir(root).output();
    let has_changes = matches!(&status, Ok(o) if !String::from_utf8_lossy(&o.stdout).trim().is_empty());
    if has_changes {
        let _ = Command::new("git").args(["add", "-A"]).current_dir(root).status();
        let commit = git_lex::identity::git_commit(git_lex::identity::session_signer().as_ref())
            .args(["-m", "git lex nuke"])
            .current_dir(root)
            .status();
        if matches!(commit, Ok(s) if s.success()) {
            println!("Committed nuke.");
        } else {
            eprintln!("Warning: failed to commit nuke changes.");
        }
    }

    // Push — the user agreed to remove git-lex from the repo, so propagate it.
    let push = Command::new("git").args(["push"]).current_dir(root).status();
    match push {
        Ok(s) if s.success() => println!("Pushed nuke to remote."),
        _ => eprintln!("Warning: push failed or no remote configured. Run `git push` manually to complete."),
    }

}

fn cmd_nuke() -> Outcome {
    let root = require_git_root()?;
    let lex_dir = git_lex::layout::lex_dir(&root);

    // A repository nuked by an older build may still carry git-lex's lines
    // in .gitignore, its hook section, a legacy .git/lex/, or a registry
    // row (git-lex#48). Without a .lex/ there is nothing to warn about and
    // nothing to snapshot: sweep those, commit, push, and say what went.
    if !lex_dir.exists() {
        println!("No .lex/ here. Removing anything an earlier nuke left behind.");
        let mut removed: Vec<String> = Vec::new();
        if hooks::remove_hook() {
            removed.push("the git-lex section of .git/hooks/pre-commit".into());
        }
        let ignore = git_lex::kit::remove_engine_gitignore(&root);
        if ignore.removed_block {
            removed.push("the managed block in .gitignore".into());
        }
        removed.extend(ignore.removed_lines.iter().map(|l| format!("`{l}` in .gitignore")));
        let git_lex_dir = root.join(".git").join("lex");
        if git_lex_dir.exists() && fs::remove_dir_all(&git_lex_dir).is_ok() {
            removed.push(".git/lex/ (legacy store location)".into());
        }
        if registry_remove(&root) {
            removed.push("the row in ~/.lex/repos.json".into());
        }
        if removed.is_empty() {
            println!("Nothing to remove — no .lex/, and no other trace of git-lex here.");
            return Ok(());
        }
        for r in &removed {
            println!("Removed {r}.");
        }
        commit_and_push_nuke(&root);
        println!("git-lex is no longer active in this repo.");
        return Ok(());
    }

    eprintln!("╔══════════════════════════════════════════════════════════╗");
    eprintln!("║  WARNING: This will completely remove git-lex from      ║");
    eprintln!("║  this repo by deleting .lex/.                           ║");
    eprintln!("║                                                         ║");
    eprintln!("║  DELETED:                                               ║");
    eprintln!("║    • .lex/extract/     (extraction sidecars)            ║");
    eprintln!("║    • .lex/kit/         (installed kit)                  ║");
    eprintln!("║    • .lex/ontology/    (ontology files)                 ║");
    eprintln!("║    • .lex/repo.yml     (configuration)                  ║");
    eprintln!("║    • .lex/_ignore/     (SPARQL store)                   ║");
    eprintln!("║                                                         ║");
    eprintln!("║  NOT DELETED:                                           ║");
    eprintln!("║    • Your content files (markdown, etc.)                ║");
    eprintln!("║    • Git history (all commits preserved)                ║");
    eprintln!("║                                                         ║");
    eprintln!("║  THIS COMMITS AND PUSHES: uncommitted work is first     ║");
    eprintln!("║  committed as a snapshot, then the removal is committed ║");
    eprintln!("║  and pushed to the remote (if one is configured).       ║");
    eprintln!("║                                                         ║");
    eprintln!("║  You can re-initialize with: git lex init               ║");
    eprintln!("╚══════════════════════════════════════════════════════════╝");
    eprint!("\nType 'nuke' to confirm: ");

    let mut input = String::new();
    std::io::stdin().read_line(&mut input).unwrap_or_default();
    if input.trim() != "nuke" {
        println!("Aborted.");
        return Ok(());
    }

    // gitlexd first: it holds this store open and syncs on every commit,
    // and the commits below would otherwise make it recreate `.lex/` in
    // the repository being cleaned. Nothing to say when it is not running.
    git_lex::gitlexd::client::forget(&root);

    // Remove our section from the pre-commit hook
    let _ = hooks::remove_hook();

    // Auto-commit any uncommitted work first so nothing is lost. BEFORE the
    // .gitignore lines go: the snapshot adds everything not ignored, and
    // with the lines already gone it committed the whole derived store
    // (.lex/_ignore/: the database, the walk cache, the git layer copy —
    // about 1.5 GB on the largest soul) into history, and nuke then pushed
    // it (stress test, #51).
    auto_commit_snapshot("pre-nuke");

    // Every git-lex line leaves .gitignore: the managed block and any bare
    // line naming a git-lex directory (git-lex#48).
    let ignore = git_lex::kit::remove_engine_gitignore(&root);
    if ignore.removed_block || !ignore.removed_lines.is_empty() {
        let mut what = Vec::new();
        if ignore.removed_block {
            what.push("the managed block".to_string());
        }
        what.extend(ignore.removed_lines.iter().map(|l| format!("`{l}`")));
        println!("Removed git-lex's lines from .gitignore: {}.", what.join(", "));
    }

    // `git rm -rf .lex/` — un-track anything committed and delete from disk
    // in one shot. Ignore failure (the path may not be tracked at all, which
    // is fine — we'll clean up any remaining files below).
    let _ = Command::new("git")
        .args(["rm", "-rf", "--ignore-unmatch", ".lex"])
        .current_dir(&root)
        .status();

    // Mop up anything not tracked (untracked files, leftover empty dirs)
    if lex_dir.exists()
        && let Err(e) = fs::remove_dir_all(&lex_dir) {
            return Err(Failure::new(format!("Failed to remove .lex/: {}", e)));
        }
    println!(".lex/ removed.");

    // Sweep the legacy pre-pocket store location too (a repo nuked before
    // ever migrating still has its store at .git/lex/). TRANSITIONAL — dies
    // in ship-prep with legacy_store_path_at.
    let git_lex_dir = root.join(".git").join("lex");
    if git_lex_dir.exists() {
        match fs::remove_dir_all(&git_lex_dir) {
            Ok(_) => println!(".git/lex/ removed (legacy store location)."),
            Err(e) => eprintln!("Warning: failed to remove .git/lex/: {}", e),
        }
    }

    // Unregister from ~/.lex/repos
    registry_remove(&root);

    // Commit the removal and push — the user has already confirmed they
    // want git-lex out of this repo, so finish the job.
    commit_and_push_nuke(&root);
    println!("git-lex is no longer active in this repo.");
    Ok(())
}

#[cfg(test)]
mod store_migration_tests {
    use super::*;
    use std::path::PathBuf;

    // ---- migrate_legacy_store: pre-pocket store → .lex/_ignore/oxigraph ----

    fn tmp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gitlex-store-migrate-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn migrates_legacy_store_into_pocket_with_ignore_entry_first() {
        let root = tmp_root("moves");
        let legacy = git_lex::legacy_store_path_at(&root);
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("CURRENT"), "rocksdb").unwrap();
        migrate_legacy_store(&root).unwrap();
        let pocket = git_lex::store_path_at(&root);
        assert!(pocket.join("CURRENT").exists(), "store contents must move");
        assert!(!legacy.exists(), "legacy dir must be gone");
        assert!(!root.join(".git").join("lex").exists(), "empty legacy shell removed");
        // The pocket must never exist without its ignore line (the
        // inverted-82fe1d7 hazard pointed at ourselves).
        let gi = fs::read_to_string(root.join(".gitignore")).unwrap();
        assert!(gi.lines().any(|l| l == ".lex/_ignore/"), "ignore entry required: {gi}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn migrate_is_noop_without_legacy_store() {
        let root = tmp_root("noop");
        // Nothing at all → Ok, nothing created.
        migrate_legacy_store(&root).unwrap();
        assert!(!git_lex::store_path_at(&root).exists());
        // Pocket-only (already migrated) → Ok, untouched.
        let pocket = git_lex::store_path_at(&root);
        fs::create_dir_all(&pocket).unwrap();
        fs::write(pocket.join("CURRENT"), "rocksdb").unwrap();
        migrate_legacy_store(&root).unwrap();
        assert!(pocket.join("CURRENT").exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn migrate_refuses_ambiguous_dual_layout() {
        let root = tmp_root("dual");
        fs::create_dir_all(git_lex::legacy_store_path_at(&root)).unwrap();
        fs::create_dir_all(git_lex::store_path_at(&root)).unwrap();
        let err = migrate_legacy_store(&root).unwrap_err();
        assert!(err.contains("ambiguous"), "must refuse to guess: {err}");
        // Both layouts still present — refusal must not mutate either.
        assert!(git_lex::legacy_store_path_at(&root).exists());
        assert!(git_lex::store_path_at(&root).exists());
        fs::remove_dir_all(&root).ok();
    }
}
