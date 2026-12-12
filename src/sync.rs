//! `git lex sync` — build/refresh the derived knowledge graphs from git.
//!
//! Regenerates the ephemeral virtual graphs (git2 layer),
//! appends new commits' statement events to the persistent one graph
//! (with resume-or-full-rebuild logic and a structural integrity check),
//! and materializes the `now` view from the one graph's base layer.

use std::io::Cursor;
use std::process::Command;
use std::time::Instant;

use oxigraph::io::RdfFormat;
use oxigraph::store::Store;

use crate::store_path;

use crate::git::graph_uri;
use crate::spo_events;
use crate::{open_or_create_store, require_git_root, Failure, Outcome};

/// Elapsed time per phase of one sync, printed as one line of the report
/// so the daemon log carries the split (#44: on a large repository a sync
/// takes tens of seconds, and the total alone does not say where).
pub struct PhaseClock {
    last: Instant,
    phases: Vec<(&'static str, std::time::Duration)>,
}

impl PhaseClock {
    pub fn start() -> PhaseClock {
        PhaseClock { last: Instant::now(), phases: Vec::new() }
    }

    /// Close the phase that has been running since the last mark.
    pub fn mark(&mut self, name: &'static str) {
        let now = Instant::now();
        self.phases.push((name, now - self.last));
        self.last = now;
    }

    /// `open 12 ms · git layer 20 145 ms · ...`, phases in the order they ran.
    pub fn report(&self) -> String {
        self.phases
            .iter()
            .map(|(n, d)| format!("{n} {} ms", d.as_millis()))
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

pub fn cmd_sync() -> Outcome {
    cmd_sync_into(None)
}

/// [`cmd_sync`], writing into the store at `store_dir` instead of the
/// repository's own. gitlexd syncs into a copy of the store and swaps it in
/// when the sync succeeds, so queries keep reading the old store meanwhile
/// (#46). The copy must already exist or be creatable; nothing is migrated.
pub fn cmd_sync_into(store_dir: Option<&std::path::Path>) -> Outcome {
    let start = Instant::now();
    let mut clock = PhaseClock::start();

    let root = require_git_root()?;
    // Set up for git-lex at all? Only `git lex init` may create `.lex/`;
    // a sync in a repository without it (nuked, or never initialized)
    // refuses instead of writing a repo.yml and a store of its own.
    crate::require_lex_repo(&root)?;

    // Identity floor: wake (sync) fails loud on a soul repo missing its
    // root SOUL.md (#29 — restorable via kit-update).
    crate::soul_md::require_soul_md(&root)?;

    gate_default_branch(&root)?;


    // Identity: resolve + record the genesis SHA ONCE per sync. Authority
    // is repo.yml `genesis_sha:` (a `first_commit:` key is migrated to it);
    // identity.yml is also written, for a consumer that reads it at boot.
    // IRIs do not carry the genesis SHA — see the IRI families in git.rs.
    crate::git::ensure_genesis_recorded();
    let store = match store_dir {
        None => open_or_create_store()?,
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .map_err(|e| Failure::new(format!("fatal: cannot create store directory {}: {e}", dir.display())))?;
            Store::open(dir)
                .map_err(|e| Failure::new(format!("fatal: cannot open the store at {}: {e}", dir.display())))?
        }
    };
    let store_shown = store_dir.map(std::path::Path::to_path_buf).or_else(store_path).unwrap_or_default();
    clock.mark("open");

    // Get current HEAD commit
    let head_sha = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    if head_sha.is_empty() {
        println!("No commits yet. Nothing to sync.");
        return Ok(());
    }

    // `git lex sync --rebuild`: start from nothing. In gitlexd this runs on
    // a copy, so the store being read is untouched until the swap.
    let rebuild_note = rebuild_note(&root);
    let rebuild_asked = rebuild_note.is_file();
    if rebuild_asked {
        println!("  Rebuilding the whole store from git, as asked.");
        let all: Vec<_> = store.named_graphs().filter_map(|g| g.ok()).collect();
        for g in &all {
            if let Err(e) = store.remove_named_graph(g) {
                return Err(Failure::new(format!("ERROR: could not clear the store for a rebuild: {e}")));
            }
        }
        say_rebuilding(&store).map_err(|e| Failure::new(format!("ERROR: {e}")))?;
    }

    // A store built under another root (before this repo had a squad and a
    // store name, or under different ones) holds graphs this build never
    // reads. Drop them; with them gone nothing is found to resume from, and
    // the store is rebuilt from the first commit under its own names.
    drop_foreign_graphs(&store);

    if already_synced(&store, &root, &head_sha) {
        describe_graphs(&store).map_err(|e| Failure::new(format!("ERROR: {e}")))?;
        // A store last written by a build without the synced-to statement.
        if synced_to_statement(&store).is_none() {
            write_synced_to(&store, &head_sha).map_err(|e| Failure::new(format!("ERROR: {e}")))?;
        }
        let elapsed = start.elapsed();
        println!(
            "Already synced at {} ({:.1}ms).",
            &head_sha[..8.min(head_sha.len())],
            elapsed.as_secs_f64() * 1000.0
        );
        // The ontology graph reloads here too, so a sync with no new commit
        // still picks up kit files written since the last one.
        crate::nquad::load_ontology_graph(&store);
        // Converge the spine even on the fast path: a no-op when current,
        // and it heals a spine that failed to write on an earlier sync.
        clock.mark("fast path");
        crate::export_spine::refresh_after_sync(&root, &store);
        clock.mark("spine");
        crate::context::refresh(&root);
        println!("  phases: {}", clock.report());
        return Ok(());
    }

    // The commit this store was last synced to, when it is still on the
    // line that leads to HEAD. Read before anything is removed: a store
    // from before the synced-to statement says it with its commits graph.
    let previous = validated_previous(&root, synced_marker(&store), &head_sha);
    let from_nothing = previous.is_none();
    clock.mark("previous sync");
    if from_nothing {
        // Killed part-way, this must not leave a store that says it is
        // synced.
        say_rebuilding(&store).map_err(|e| Failure::new(format!("ERROR: {e}")))?;
    }

    // The store holds the now view and the kits' ontologies. Every other
    // graph is from an older build (the history graph and git's commits,
    // refs and files among them) and is removed.
    remove_other_graphs(&store);
    let now_present = store
        .contains_named_graph(&oxigraph::model::NamedNode::new_unchecked(now_graph_iri()))
        .unwrap_or(false);

    // The ontology graph is reloaded from the installed kit TTLs on every
    // sync: kit-update, kit-add, kit-remove and init only write the files,
    // and the next sync (run by gitlexd, which holds the store) loads them.
    crate::nquad::load_ontology_graph(&store);
    clock.mark("old graphs + ontology");

    // One walk of the working tree writes both sidecar families (.fm.spo
    // and .md.spo) and gives the now view's text.
    let resolver_ctx = crate::nquad::ResolverContext::build(&root);
    let walk = crate::nquad::generate_frontmatter_nquads_with(
        &root,
        &resolver_ctx,
        crate::nquad::NowWalkOpts { write_sidecars: true, build_nquads: true },
    )?;
    let fm_errors = walk.errors;
    if fm_errors > 0 {
        eprintln!(
            "warning: {fm_errors} live document(s) carry values the data rules reject (each is listed above with its file). \
These are in your WORKING FILES, not history — fix the listed files and the warning goes away for good."
        );
    }
    let fm_count = walk.facts;
    clock.mark("documents (walk + sidecars)");

    // The now view is what the walk just read from the files.
    let now_load = load_now_from_walk(&store, &root, &walk.nquads, &head_sha)?;
    drop(walk);
    clock.mark("now view");

    // Each document's created and changed dates come from the commits that
    // touched its file, and are written into the now view after it is
    // built. A store with no now view yet has no dates to keep, so it
    // reads every commit.
    let whole_history = from_nothing || !now_present || !now_load.followed_its_copy;
    write_document_dates(&store, &root, if whole_history { None } else { previous.as_deref() }, &head_sha)?;
    // A document that was gone and is back has no commit in the new range
    // that adds it, so its dates are read from every commit.
    if !whole_history && any_without_a_created_date(&store, &now_load.appeared) {
        write_document_dates(&store, &root, None, &head_sha)?;
    }
    clock.mark("document dates");

    describe_graphs(&store).map_err(|e| Failure::new(format!("ERROR: {e}")))?;
    write_default_graph_statement(&store, SYNCED_UNDER_PREDICATE, &crate::walkcache::context_hash(&root))
        .map_err(|e| Failure::new(format!("ERROR: {e}")))?;
    write_synced_to(&store, &head_sha).map_err(|e| Failure::new(format!("ERROR: {e}")))?;
    store
        .flush()
        .map_err(|e| Failure::new(format!("ERROR: failed to write the store to disk: {e}")))?;
    clock.mark("flush");
    if rebuild_asked {
        // Only now: a rebuild that failed above is asked for again next time.
        let _ = std::fs::remove_file(&rebuild_note);
    }

    let elapsed = start.elapsed();

    println!(
        "Synced in {:.1}ms:",
        elapsed.as_secs_f64() * 1000.0
    );
    println!("  {} now-view facts", fm_count);
    println!("Store: {}", store_shown.display());

    // Spine refresh — every sync, every repo, no gate (per
    // goodlux). Kept AFTER the sync report: sync's own success is
    // already printed, and any failure here demotes to a warning, so a
    // cache artifact can never fail or mask a sync.
    crate::export_spine::refresh_after_sync(&root, &store);
    clock.mark("spine");
    // The agent context is a function of the installed kits only; this is
    // the safety net behind kit-add/kit-remove/kit-update. Written only
    // when its bytes change.
    crate::context::refresh(&root);
    println!("  phases: {}", clock.report());
    Ok(())
}

fn gate_default_branch(root: &std::path::Path) -> Outcome {
    // ══ DESIGN DECISION (per goodlux): git-lex tracks the DEFAULT
    // BRANCH only. The semantic history is the history of the project
    // as a whole — branches earn their place in it by merging, which is
    // what git branches are for. This deliberately does not track
    // whatever git state the working tree is in:
    //   - what is true now is never ambiguous (no branch-dependent state);
    //   - the resume point can never be poisoned by commits from refs the
    //     walk never visits, which would make a later sync silently skip
    //     commits;
    //   - the model fits in one sentence for the docs.
    // NOT-CHOSEN alternative: per-branch
    // walking with an ancestor-filtered resume (one extra git call). It
    // prevents the silent skip but NOT the deeper ambiguity — after syncing
    // two diverged branches, the base layer reflects whichever synced
    // last. If real branch-tracking demand appears, that ambiguity is the
    // problem to solve first.
    let current = git_current_branch(root);
    let default = git_default_branch(root);
    match &current {
        Some(b) if *b == default => Ok(()),
        Some(b) => Err(Failure::new(format!(
            "sync tracks the default branch ('{default}') only — you are on '{b}'.\n\
             git-lex records the project's merged history; merge your branch, then sync."
        ))),
        None => Err(Failure::new(format!(
            "sync tracks the default branch ('{default}') only — HEAD is detached.\n\
             check out '{default}' and re-run."
        ))),
    }
}

/// True when there is nothing for a sync to do: the store says it is
/// synced to HEAD, it holds a now view and no graph from an older build,
/// and no sidecar has changed since the last commit.
fn already_synced(store: &Store, root: &std::path::Path, head_sha: &str) -> bool {
    use oxigraph::model::NamedOrBlankNode;
    if synced_marker(store).as_deref() != Some(head_sha) {
        return false;
    }
    // The now view depends on the program and the kits' ontology as well as
    // the commit: a new build or a kit-update at the same commit reads the
    // same files into other statements.
    if default_graph_statement(store, SYNCED_UNDER_PREDICATE).as_deref()
        != Some(crate::walkcache::context_hash(root).as_str())
    {
        return false;
    }
    let (now, ontology) = (now_graph_iri(), crate::git::graph_uri("repo-ontology"));
    let mut has_now = false;
    for graph in store.named_graphs().flatten() {
        match graph {
            NamedOrBlankNode::NamedNode(n) if n.as_str() == now => has_now = true,
            NamedOrBlankNode::NamedNode(n) if n.as_str() == ontology => {}
            _ => return false,
        }
    }
    if !has_now {
        return false;
    }
    // On any doubt, sync.
    Command::new("git")
        .args(["status", "--porcelain", "--", ".lex/extract/"])
        .current_dir(root)
        .output()
        .ok()
        .is_some_and(|o| o.status.success() && o.stdout.is_empty())
}

/// Remove every graph but the now view and the kits' ontologies.
fn remove_other_graphs(store: &Store) {
    use oxigraph::model::NamedOrBlankNode;
    let (now, ontology) = (now_graph_iri(), crate::git::graph_uri("repo-ontology"));
    // named_graphs(), not a GRAPH ?g pattern: a pattern sees only graphs
    // that hold a statement, and an empty one would stay registered.
    let all: Vec<NamedOrBlankNode> = store.named_graphs().flatten().collect();
    for graph in all {
        let name = match &graph {
            NamedOrBlankNode::NamedNode(n) => n.as_str().to_string(),
            other => other.to_string(),
        };
        if name == now || name == ontology {
            continue;
        }
        if let Err(e) = store.remove_named_graph(&graph) {
            eprintln!("warning: could not remove the graph {name}: {e}");
        }
    }
}

    // ─── Fast path: already-synced no-op ───
    // If the commits graph already contains HEAD (the previous sync reached
    // this commit) AND the extract dir is clean (no uncommitted .spo
    // changes), every phase of sync would rebuild identical state. Skip.
    //
    // Contract this depends on: the oxigraph store is derived. If you've
    // manually mutated it, rebuild via `rm -rf .lex/_ignore/oxigraph`.

/// The commit the store is synced to: the newest commit in its commits
/// graph, by ordinal. The ordinals are the sync marker (a batched rebuild
/// writes them last), so a store with none has never completed a sync.
pub fn synced_marker(store: &Store) -> Option<String> {
    if let Some(sha) = synced_to_statement(store) {
        // Empty while a rebuild is under way: synced to nothing yet.
        return (!sha.is_empty()).then_some(sha);
    }
    // A store last written by a build without the synced-to statement: the
    // newest commit ordinal says where it got to.
    // Whatever graph holds it: gitlexd calls this for every repository it
    // serves, and a graph's name depends on whose store it is. Naming the
    // commits graph of the process's own repo would find nothing in any
    // other store, and gitlexd would report them all as never synced.
    let q = format!(
        "SELECT ?sha WHERE {{ GRAPH ?g {{ \
           ?c <{SYNC_MARKER_PREDICATE}> ?o ; \
              <https://subtexture.org/ontology/git-lex/git2/id> ?sha }} \
         }} ORDER BY DESC(?o) LIMIT 1"
    );
    let results = oxigraph::sparql::SparqlEvaluator::new()
        .parse_query(&q)
        .ok()?
        .on_store(store)
        .execute()
        .ok()?;
    match results {
        oxigraph::sparql::QueryResults::Solutions(sols) => sols.flatten().next().and_then(|s| {
            s.get("sha").map(|t| match t {
                oxigraph::model::Term::Literal(l) => l.value().to_string(),
                other => other.to_string(),
            })
        }),
        _ => None,
    }
}

/// The commit a finished sync left the store at: one statement in the
/// unnamed graph, beside the graph descriptions, written last. Every reader
/// that asks how far the store is synced reads it ([`synced_marker`]), so
/// the answer does not depend on which other graphs the store keeps.
pub const SYNCED_TO_PREDICATE: &str = "https://subtexture.org/ontology/git-lex/syncedTo";

/// The program and kit ontology a finished sync read the files under
/// ([`crate::walkcache::context_hash`]). A sync at the same commit under
/// another one is not a no-op.
const SYNCED_UNDER_PREDICATE: &str = "https://subtexture.org/ontology/git-lex/syncedUnder";

fn synced_to_statement(store: &Store) -> Option<String> {
    default_graph_statement(store, SYNCED_TO_PREDICATE)
}

/// The value of the one statement with `predicate` in the unnamed graph.
fn default_graph_statement(store: &Store, predicate: &str) -> Option<String> {
    use oxigraph::model::{GraphNameRef, NamedNodeRef, Term};
    store
        .quads_for_pattern(None, Some(NamedNodeRef::new_unchecked(predicate)), None, Some(GraphNameRef::DefaultGraph))
        .flatten()
        .find_map(|q| match q.object {
            Term::Literal(l) => Some(l.value().to_string()),
            _ => None,
        })
}

/// Take the synced-to statement out, so a store that is about to be rebuilt
/// reads as unsynced until the rebuild finishes.
fn forget_synced_to(store: &Store) -> Result<(), String> {
    forget_default_graph_statement(store, SYNCED_TO_PREDICATE)
}

fn forget_default_graph_statement(store: &Store, predicate: &str) -> Result<(), String> {
    use oxigraph::model::{GraphNameRef, NamedNodeRef};
    let old: Vec<_> = store
        .quads_for_pattern(None, Some(NamedNodeRef::new_unchecked(predicate)), None, Some(GraphNameRef::DefaultGraph))
        .flatten()
        .collect();
    for q in &old {
        store.remove(q).map_err(|e| format!("cannot remove a statement about the store: {e}"))?;
    }
    Ok(())
}

/// Say that the store is being rebuilt and is synced to nothing. The
/// statement stays, empty, so that what the rebuild has written so far is
/// never read as the mark of a store from before the statement existed.
fn say_rebuilding(store: &Store) -> Result<(), String> {
    write_synced_to(store, "")
}

/// Say that the store is synced to `head_sha`. The last write of a sync.
fn write_synced_to(store: &Store, head_sha: &str) -> Result<(), String> {
    write_default_graph_statement(store, SYNCED_TO_PREDICATE, head_sha)
}

fn write_default_graph_statement(store: &Store, predicate: &str, value: &str) -> Result<(), String> {
    use oxigraph::model::{GraphName, Literal, NamedNode, Quad};
    forget_default_graph_statement(store, predicate)?;
    let quad = Quad::new(
        NamedNode::new_unchecked(crate::git::store_root()),
        NamedNode::new_unchecked(predicate),
        Literal::new_simple_literal(value),
        GraphName::DefaultGraph,
    );
    store.insert(&quad).map(|_| ()).map_err(|e| format!("cannot write a statement about the store: {e}"))
}

/// Build the history graph, or bring it up to HEAD, in a store of its own
/// at `dir`. It holds that one graph and the commit it reaches; the store
/// queries are answered from is not touched. It is built up to `at`, or to
/// HEAD when none is given. Returns the commit reached.
pub fn build_history_into(dir: &std::path::Path, at: Option<&str>) -> Outcome<String> {
    let root = require_git_root()?;
    crate::require_lex_repo(&root)?;
    gate_default_branch(&root)?;
    crate::git::ensure_genesis_recorded();
    let commit = format!("{}^{{commit}}", at.unwrap_or("HEAD"));
    let head_sha = Command::new("git")
        .args(["rev-parse", "--verify", "-q", &commit])
        .current_dir(&root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Failure::new(format!("ERROR: there is no commit {} to build history up to", at.unwrap_or("HEAD"))))?;

    std::fs::create_dir_all(dir)
        .map_err(|e| Failure::new(format!("fatal: cannot create {}: {e}", dir.display())))?;
    let store = Store::open(dir)
        .map_err(|e| Failure::new(format!("fatal: cannot open the history store at {}: {e}", dir.display())))?;
    let reached = synced_to_statement(&store);
    if reached.as_deref() == Some(head_sha.as_str()) {
        return Ok(head_sha);
    }
    let resume = validated_previous(&root, reached, &head_sha);
    // Unsynced while it is written: a build that stops part-way starts over.
    let failed = |e: String| Failure::new(format!("ERROR: {e}"));
    forget_synced_to(&store).map_err(failed)?;
    let ctx = crate::nquad::ResolverContext::build(&root);
    sync_onegraph_walk(&store, &root, resume, &ctx, &head_sha)?;
    // git's own commits, refs and files, which the events are joined to
    // for a commit's place in the order and its date.
    load_git2_layer(&store, &head_sha, &root)?;
    write_synced_to(&store, &head_sha).map_err(failed)?;
    store.flush().map_err(|e| failed(format!("cannot write the history store: {e}")))?;
    Ok(head_sha)
}

    // ─── Materialize the now VIEW ───
    // NamedGraph/now = the one graph's base layer (current facts), copied
    // out as a standalone graph each sync. It is a VIEW (a materialized
    // graph derived from the one graph, where a query would also do):
    // derived, disposable, rebuilt every sync, never edited.
    // It exists so downstream consumers (Syrinx, viz, agents) can query
    // current state as plain triples without filtering event machinery.

fn now_graph_iri() -> &'static str {
    static IRI: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    IRI.get_or_init(|| crate::git::graph_uri("now"))
}

const CREATED_DATE: &str = "https://subtexture.org/ontology/git-lex/createdDate";
const UPDATED_DATE: &str = "https://subtexture.org/ontology/git-lex/updatedDate";
const DOCUMENT_DATE_PREDICATES: [&str; 2] = [CREATED_DATE, UPDATED_DATE];

/// What the commits say about one markdown file: when it was added, if
/// that happened in the commits read, and when it last changed.
#[derive(Debug, Clone, PartialEq)]
struct FileDates {
    created: Option<String>,
    updated: String,
}

/// Read `git log --reverse --format=%x01<date>%x02<mechanical trailer> -z --name-status -M50%` output
/// (oldest commit first) into the dates of every markdown file still
/// present at the end. A rename carries the date the file was created; a
/// deleted file is dropped; a file added again starts over.
fn parse_file_dates(raw: &str) -> std::collections::HashMap<String, FileDates> {
    let mut files: std::collections::HashMap<String, FileDates> = std::collections::HashMap::new();
    let mut date = String::new();
    // A commit that only reshaped files (`git lex save --mechanical`)
    // adds, renames and deletes like any other, and changes no date.
    let mut mechanical = false;
    let mut tokens = raw.split('\0').map(|t| t.trim_start_matches('\n'));
    while let Some(token) = tokens.next() {
        if let Some(header) = token.strip_prefix('\u{1}') {
            let (d, trailer) = header.split_once('\u{2}').unwrap_or((header, ""));
            date = d.trim().to_string();
            mechanical = trailer.trim() == "true";
            continue;
        }
        let Some(status) = token.chars().next() else { continue };
        match status {
            'R' | 'C' => {
                let (Some(old), Some(new)) = (tokens.next(), tokens.next()) else { break };
                let carried = if status == 'R' { files.remove(old) } else { files.get(old).cloned() };
                let updated = match (&carried, mechanical) {
                    (Some(f), true) => f.updated.clone(),
                    (None, true) => continue,
                    _ => date.clone(),
                };
                let created = carried.and_then(|f| f.created).or_else(|| (status == 'C').then(|| date.clone()));
                files.insert(new.to_string(), FileDates { created, updated });
            }
            'D' => {
                if let Some(path) = tokens.next() {
                    files.remove(path);
                }
            }
            'A' => {
                if let Some(path) = tokens.next() {
                    files.insert(path.to_string(), FileDates { created: Some(date.clone()), updated: date.clone() });
                }
            }
            _ => {
                if let Some(path) = tokens.next()
                    && !mechanical
                {
                    files
                        .entry(path.to_string())
                        .and_modify(|f| f.updated = date.clone())
                        .or_insert(FileDates { created: None, updated: date.clone() });
                }
            }
        }
    }
    files
}

#[cfg(test)]
mod file_dates_tests {
    use super::*;

    #[test]
    fn dates_follow_a_file_through_edits_a_rename_and_a_delete() {
        // Three commits, oldest first, as `git log -z --name-status` prints them.
        let raw = "\u{1}2026-01-01T10:00:00-08:00\0\nA\0Note/a.md\0A\0Note/b.md\0A\0Note/c.md\0\
                   \u{1}2026-02-01T10:00:00-08:00\0\nM\0Note/a.md\0R100\0Note/b.md\0Note/b2.md\0\
                   \u{1}2026-03-01T10:00:00-08:00\0\nD\0Note/c.md\0M\0Note/old.md\0";
        let files = parse_file_dates(raw);
        let get = |p: &str| files.get(p).cloned();
        // Edited: created stays, changed moves.
        assert_eq!(get("Note/a.md"), Some(FileDates { created: Some("2026-01-01T10:00:00-08:00".into()), updated: "2026-02-01T10:00:00-08:00".into() }));
        // Renamed: the new name keeps the day the file was created.
        assert_eq!(get("Note/b.md"), None);
        assert_eq!(get("Note/b2.md"), Some(FileDates { created: Some("2026-01-01T10:00:00-08:00".into()), updated: "2026-02-01T10:00:00-08:00".into() }));
        // Deleted: gone.
        assert_eq!(get("Note/c.md"), None);
        // A commit marked mechanical moves no date, whatever it touched.
        let swept = format!("{raw}\u{1}2026-04-01T10:00:00-08:00\u{2}true\0\nM\0Note/a.md\0R090\0Note/b2.md\0Note/b3.md\0A\0Note/new.md\0");
        let files2 = parse_file_dates(&swept);
        assert_eq!(files2.get("Note/a.md").map(|f| f.updated.as_str()), Some("2026-02-01T10:00:00-08:00"));
        assert_eq!(files2.get("Note/b3.md").map(|f| f.updated.as_str()), Some("2026-02-01T10:00:00-08:00"));
        assert_eq!(files2.get("Note/new.md").map(|f| f.updated.as_str()), Some("2026-04-01T10:00:00-08:00"));
        // Changed but added before the commits read: no created date claimed.
        assert_eq!(get("Note/old.md"), Some(FileDates { created: None, updated: "2026-03-01T10:00:00-08:00".into() }));
    }
}

/// Write `git-lex:createdDate` and `git-lex:updatedDate` into the now view
/// for every document whose file the commits after `from` touched (every
/// commit, when `from` is None). The dates are the commits' own, so a
/// document needs no date line and a change to its text alone still counts
/// (per goodlux). One `git log` for the range: a save of one commit
/// reads one commit.
///
/// The date goes on the Thing the file expresses (whatever names the file
/// as its `fileId`), or on the File itself when no Thing does. A markdown
/// file the store does not hold is skipped.
fn write_document_dates(store: &Store, root: &std::path::Path, from: Option<&str>, head_sha: &str) -> Outcome {
    use oxigraph::model::{GraphNameRef, Literal, NamedNode, NamedNodeRef, NamedOrBlankNode, Quad, TermRef};
    let fail = |e: String| Failure::new(format!("ERROR: could not write the documents' dates into the store: {e}"));
    let exclude = from.map(|sha| format!("^{sha}"));
    let format = format!(
        "--format=%x01%cI%x02%(trailers:key={},valueonly,separator=%x20)",
        crate::MECHANICAL_TRAILER
    );
    let mut args = vec!["log", "--reverse", format.as_str(), "-z", "--name-status", "-M50%"];
    if let Some(x) = &exclude {
        args.push(x);
    }
    args.extend([head_sha, "--", "*.md"]);
    let out = Command::new("git")
        .args(&args)
        .current_dir(root)
        .output()
        .map_err(|e| fail(format!("git log did not start: {e}")))?;
    if !out.status.success() {
        return Err(fail(format!("git log failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    let files = parse_file_dates(&String::from_utf8_lossy(&out.stdout));

    let now = NamedNode::new_unchecked(now_graph_iri());
    let now_ref = GraphNameRef::from(now.as_ref());
    let file_id = NamedNodeRef::new_unchecked("https://subtexture.org/ontology/git-lex/fileId");
    let created_p = NamedNode::new_unchecked(CREATED_DATE);
    let updated_p = NamedNode::new_unchecked(UPDATED_DATE);
    let date_time = NamedNodeRef::new_unchecked("http://www.w3.org/2001/XMLSchema#dateTime");
    let whole_history = from.is_none();

    for (path, dates) in &files {
        let Ok(file) = NamedNode::new(crate::git::file_iri(&crate::nquad::uri_encode_path(path))) else { continue };
        let mut subjects: Vec<NamedOrBlankNode> = store
            .quads_for_pattern(None, Some(file_id), Some(TermRef::from(file.as_ref())), Some(now_ref))
            .map(|q| q.map(|q| q.subject))
            .collect::<Result<_, _>>()
            .map_err(|e| fail(e.to_string()))?;
        if subjects.is_empty() {
            let held = store
                .quads_for_pattern(Some(file.as_ref().into()), None, None, Some(now_ref))
                .next()
                .is_some();
            if !held {
                continue;
            }
            subjects.push(file.clone().into());
        }
        for subject in subjects {
            let existing = |p: &NamedNode| -> Result<Vec<Quad>, Failure> {
                store
                    .quads_for_pattern(Some(subject.as_ref()), Some(p.as_ref()), None, Some(now_ref))
                    .collect::<Result<_, _>>()
                    .map_err(|e| fail(e.to_string()))
            };
            for q in existing(&updated_p)? {
                store.remove(&q).map_err(|e| fail(e.to_string()))?;
            }
            let updated = Literal::new_typed_literal(dates.updated.as_str(), date_time);
            store
                .insert(&Quad::new(subject.clone(), updated_p.clone(), updated, now.clone()))
                .map_err(|e| fail(e.to_string()))?;
            let Some(created) = &dates.created else { continue };
            let had = existing(&created_p)?;
            // Reading every commit, git's answer replaces whatever was
            // there. Reading only the new ones, a date already held is the
            // older and stays.
            if !whole_history && !had.is_empty() {
                continue;
            }
            for q in had {
                store.remove(&q).map_err(|e| fail(e.to_string()))?;
            }
            let created = Literal::new_typed_literal(created.as_str(), date_time);
            store
                .insert(&Quad::new(subject.clone(), created_p.clone(), created, now.clone()))
                .map_err(|e| fail(e.to_string()))?;
        }
    }
    Ok(())
}

/// The sync marker: git2 commit ordinals in the commits graph.
///
/// Nothing is stored to say how far a sync got (per goodlux) — the
/// persisted commit data IS the marker. Every reader that asks "is this
/// store synced, and to where?" keys on the ordinal: the fast path, the
/// resume point, and the spine's newest-synced-commit. So a rebuild that
/// writes in batches must write the ordinals LAST, in one transaction: a
/// store without them is a store no reader mistakes for a finished one.
const SYNC_MARKER_PREDICATE: &str = "https://subtexture.org/ontology/git-lex/git2/ordinalDerived";

/// Regenerate the git2 layer (commits, signatures, refs, files) at
/// `head_sha` and load it, writing only the quads that differ from what the
/// store holds. Returns the number of quads.
fn load_git2_layer(store: &Store, head_sha: &str, root: &std::path::Path) -> Outcome<usize> {
    let previous = previous_git_layer(root, store);
    forget_git_layer_copy(root);
    let git_nq = crate::git2_nquads::generate_git2_nquads_at(Some(head_sha));
    load_git2_diffed(store, &git_nq, previous.as_deref())
        .map_err(|e| Failure::new(format!("ERROR: failed to load the git layer: {e}")))?;
    keep_git_layer_copy(root, head_sha, &git_nq);
    Ok(git_nq.lines().count())
}

/// The git2 graphs an append updates in place instead of reloading: all of
/// them, since no address in the layer changes with every commit.
fn diffed_git_graph_iris() -> [String; 4] {
    [graph_uri("commits"), graph_uri("refs"), graph_uri("repo"), graph_uri("filetree")]
}

/// Load freshly generated git2 N-Quads so the store ends exactly as if the
/// diffed graphs had been removed and the text loaded whole (#45): quads
/// the text no longer has are removed and only new ones are written. A
/// graph in the text that is not diffed is written as it comes.
///
/// `previous` is the text this function loaded last time, when that is
/// known to be what the store holds ([`previous_git_layer`]). The
/// difference is then taken between the two texts, line by line; without
/// it, the store's diffed graphs are read back and compared quad by quad,
/// which takes seconds at a few hundred thousand git quads against
/// milliseconds for the text.
///
/// Stale quads go first, in one transaction, then everything new in one
/// bulk text load (the per-quad transaction path is several times slower
/// at this size). Killed in between, the store has lost some stale facts
/// and gained nothing: never two ordinals for one commit, and the next sync
/// computes the same difference again.
fn load_git2_diffed(store: &Store, git_nq: &str, previous: Option<&str>) -> Result<(), String> {
    load_diffed(store, git_nq, previous, &diffed_git_graph_iris(), &[]).map(|_| ())
}

/// The diffed load itself, for any set of graphs. A quad whose predicate is
/// in `kept` and that the text does not state is left in the store: it was
/// put there by something other than the text. Returns the quads removed.
fn load_diffed(
    store: &Store,
    git_nq: &str,
    previous: Option<&str>,
    graphs: &[String],
    kept: &[&str],
) -> Result<Vec<oxigraph::model::Quad>, String> {
    use oxigraph::io::RdfParser;
    use oxigraph::model::{NamedNodeRef, Quad};
    use std::collections::HashSet;

    let diffed: Vec<String> = graphs.iter().map(|g| format!("<{g}>")).collect();
    // Every line the producer writes ends in its graph: `... <graph> .`
    let is_diffed = |line: &str| -> bool {
        line.trim_end()
            .strip_suffix(" .")
            .and_then(|l| l.rsplit_once(' '))
            .is_some_and(|(_, g)| diffed.iter().any(|d| d == g))
    };
    let quad_lines = |text: &'_ str| -> Vec<String> {
        text.lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .map(str::to_string)
            .collect()
    };
    let mut fresh = String::with_capacity(git_nq.len());
    let mut wanted_lines: HashSet<String> = HashSet::new();
    for line in quad_lines(git_nq) {
        if is_diffed(&line) {
            wanted_lines.insert(line);
        } else {
            fresh.push_str(&line);
            fresh.push('\n');
        }
    }
    let parse = |text: &str| -> Result<Vec<Quad>, String> {
        RdfParser::from_format(RdfFormat::NQuads)
            .for_reader(Cursor::new(text.as_bytes()))
            .map(|q| q.map_err(|e| e.to_string()))
            .collect()
    };

    let stale: Vec<Quad> = match previous {
        Some(prev) => {
            // A line may be written more than once (the document walk
            // repeats a link stated twice), so the previous text is taken
            // as a set: a repeat must not read as gone.
            let previous_lines: HashSet<String> = quad_lines(prev).into_iter().filter(|l| is_diffed(l)).collect();
            let mut stale_text = String::new();
            for line in previous_lines {
                if !wanted_lines.remove(&line) {
                    stale_text.push_str(&line);
                    stale_text.push('\n');
                }
            }
            for line in &wanted_lines {
                fresh.push_str(line);
                fresh.push('\n');
            }
            parse(&stale_text)?
        }
        None => {
            let mut wanted_text = String::new();
            for line in &wanted_lines {
                wanted_text.push_str(line);
                wanted_text.push('\n');
            }
            let mut wanted: HashSet<Quad> = parse(&wanted_text)?.into_iter().collect();
            let mut stale = Vec::new();
            for g in graphs {
                let graph = NamedNodeRef::new_unchecked(g);
                for q in store.quads_for_pattern(None, None, None, Some(graph.into())) {
                    let q = q.map_err(|e| e.to_string())?;
                    if !wanted.remove(&q) && !kept.contains(&q.predicate.as_str()) {
                        stale.push(q);
                    }
                }
            }
            // What is left is new. oxigraph prints a quad as N-Quads.
            for q in &wanted {
                fresh.push_str(&format!("{q} .\n"));
            }
            stale
        }
    };
    if !stale.is_empty() {
        let mut txn = store.start_transaction().map_err(|e| e.to_string())?;
        for q in &stale {
            txn.remove(q);
        }
        txn.commit().map_err(|e| e.to_string())?;
    }
    store
        .load_from_reader(RdfFormat::NQuads, Cursor::new(fresh.as_bytes()))
        .map_err(|e| e.to_string())?;
    Ok(stale)
}

/// The first line of the now view copy: which commit the store was synced
/// to when it was written.
const NOW_COPY_HEAD: &str = "# git-lex now view at ";

/// What [`load_now_from_walk`] found.
struct NowLoad {
    /// False when the copy of the last text could not be used, so the view
    /// may hold documents it did not hold before.
    followed_its_copy: bool,
    /// Documents in the view now that were not in the last text.
    appeared: Vec<String>,
}

/// The statement, in the unnamed graph, that ties the copy of the now
/// view's text to the one store it describes.
const NOW_COPY_PREDICATE: &str = "https://subtexture.org/ontology/git-lex/nowViewCopy";

/// Make the now view exactly what the working-tree walk produced, writing
/// only what differs from last time.
///
/// The text the view was last loaded from is kept beside the store, so the
/// next sync can compare text with text. That copy carries a mark and the
/// store holds the same mark; the copy is used only when the two agree, and
/// otherwise the view is read back from the store and compared. A store
/// that is thrown away (a gitlexd sync that fails before its swap) takes
/// its mark with it, so the copy it left is not believed by the next.
///
/// The documents' dates come from git, not from the files, and are written
/// after this ([`write_document_dates`]). A date line in the walk's text is
/// dropped, and the dates the view holds are left alone, removed only for a
/// subject that has nothing else left.
fn load_now_from_walk(store: &Store, root: &std::path::Path, walked: &str, head_sha: &str) -> Outcome<NowLoad> {
    use oxigraph::model::{GraphNameRef, NamedNodeRef, Quad};
    let fail = |e: String| Failure::new(format!("ERROR: the now view failed to load: {e}"));
    let is_date = |line: &str| DOCUMENT_DATE_PREDICATES.iter().any(|p| line.contains(&format!("> <{p}> ")));
    let now_nq: String = walked.lines().filter(|l| !is_date(l)).flat_map(|l| [l, "\n"]).collect();
    let now_nq = now_nq.as_str();

    let copy_path = crate::layout::now_copy(root);
    let mark = default_graph_statement(store, NOW_COPY_PREDICATE);
    let previous = std::fs::read_to_string(&copy_path).ok().and_then(|text| {
        let (head, body) = text.split_once('\n')?;
        (mark.is_some() && head.strip_prefix(NOW_COPY_HEAD) == mark.as_deref()).then(|| body.to_string())
    });
    // Gone before the store changes: a sync killed part-way leaves neither
    // copy nor mark, and the next one compares against the store itself.
    let _ = std::fs::remove_file(&copy_path);
    forget_default_graph_statement(store, NOW_COPY_PREDICATE).map_err(fail)?;

    let appeared = match &previous {
        Some(prev) => {
            let had: std::collections::HashSet<&str> = prev.lines().filter_map(document_of).collect();
            let mut new: Vec<String> = now_nq.lines().filter_map(document_of).filter(|d| !had.contains(d)).map(str::to_string).collect();
            new.sort();
            new.dedup();
            new
        }
        None => Vec::new(),
    };

    let removed = load_diffed(store, now_nq, previous.as_deref(), &[now_graph_iri().to_string()], &DOCUMENT_DATE_PREDICATES)
        .map_err(fail)?;

    let now = GraphNameRef::from(NamedNodeRef::new_unchecked(now_graph_iri()));
    let mut seen = std::collections::HashSet::new();
    for q in &removed {
        if !seen.insert(q.subject.clone()) {
            continue;
        }
        let left: Vec<Quad> = store
            .quads_for_pattern(Some(q.subject.as_ref()), None, None, Some(now))
            .collect::<Result<_, _>>()
            .map_err(|e| fail(e.to_string()))?;
        if left.iter().all(|q| DOCUMENT_DATE_PREDICATES.contains(&q.predicate.as_str())) {
            for q in &left {
                store.remove(q).map_err(|e| fail(e.to_string()))?;
            }
        }
    }
    // A failed write only costs the next sync the slower comparison.
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mark = format!("{head_sha}-{}-{nanos}", std::process::id());
    if std::fs::write(&copy_path, format!("{NOW_COPY_HEAD}{mark}\n{now_nq}")).is_ok() {
        write_default_graph_statement(store, NOW_COPY_PREDICATE, &mark).map_err(fail)?;
    }
    Ok(NowLoad { followed_its_copy: previous.is_some(), appeared })
}

/// The subject of an N-Quads line that says which file a document is in.
fn document_of(line: &str) -> Option<&str> {
    let (subject, rest) = line.strip_prefix('<')?.split_once("> ")?;
    rest.starts_with("<https://subtexture.org/ontology/git-lex/fileId> ").then_some(subject)
}

/// True when any of `documents` has no created date in the now view.
fn any_without_a_created_date(store: &Store, documents: &[String]) -> bool {
    use oxigraph::model::{GraphNameRef, NamedNodeRef};
    let now = GraphNameRef::from(NamedNodeRef::new_unchecked(now_graph_iri()));
    let created = NamedNodeRef::new_unchecked(CREATED_DATE);
    documents.iter().any(|d| {
        let Ok(subject) = oxigraph::model::NamedNode::new(d.as_str()) else { return false };
        store.quads_for_pattern(Some(subject.as_ref().into()), Some(created), None, Some(now)).next().is_none()
    })
}

/// The first line of the git layer copy: which commit it was generated at.
const GIT_LAYER_COPY_HEAD: &str = "# git-lex git layer at ";

/// The git layer text the store was last loaded from, kept beside the
/// store so the next append can diff text instead of reading the store
/// back. Trusted only when it was written for the commit the store says it
/// is synced to; every load deletes it first and writes it again only once
/// the store holds it, so a sync killed in between leaves no copy, and the
/// next one takes the slow, exact path.
fn previous_git_layer(root: &std::path::Path, store: &Store) -> Option<String> {
    let text = std::fs::read_to_string(crate::layout::git_layer_copy(root)).ok()?;
    let head = text.lines().next()?.strip_prefix(GIT_LAYER_COPY_HEAD)?;
    (synced_marker(store).as_deref() == Some(head)).then_some(text)
}

fn forget_git_layer_copy(root: &std::path::Path) {
    let _ = std::fs::remove_file(crate::layout::git_layer_copy(root));
}

/// Keep the text the store now holds. A failed write only costs the next
/// sync the slow path.
fn keep_git_layer_copy(root: &std::path::Path, head_sha: &str, git_nq: &str) {
    let text = format!("{GIT_LAYER_COPY_HEAD}{head_sha}\n{git_nq}");
    let _ = std::fs::write(crate::layout::git_layer_copy(root), text);
}

/// The resume point, or None when it cannot be resumed from.
///
/// Belt-and-braces on top of the main-only gate: a resume commit that is
/// gone, or is not an ancestor of HEAD, can only mean external interference
/// (manual store surgery, a force-push that kept the sha alive on another
/// ref). Never walk past it — fall back to a full rebuild. Decided here,
/// before any store write, because a full rebuild orders its writes
/// differently from an append (see cmd_sync).
fn validated_previous(root: &std::path::Path, resume_sha: Option<String>, head_sha: &str) -> Option<String> {
    let sha = resume_sha?;
    let commit_exists = Command::new("git")
        .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .current_dir(root)
        .status()
        .map(|st| st.success())
        .unwrap_or(false);
    let is_ancestor_of_head = commit_exists
        && Command::new("git")
            .current_dir(root)
            .args(["merge-base", "--is-ancestor", &sha, head_sha])
            .status()
            .map(|st| st.success())
            .unwrap_or(false);
    if is_ancestor_of_head {
        return Some(sha);
    }
    eprintln!(
        "note: the commit last synced to, {sha}, is gone or no longer leads to HEAD (history rewritten?), so everything is read again"
    );
    None
}

/// The one-graph walk: append the new commits' statement events (or, with
/// no resume point, rebuild the graph from the first commit). `resume_sha`
/// has been through [`validated_resume`].
fn sync_onegraph_walk(store: &Store, root: &std::path::Path, resume_sha: Option<String>, ctx: &crate::nquad::ResolverContext, head_sha: &str) -> Outcome {
    let one_graph_uri = format!("<{}>", spo_events::lexhistory_graph_iri());

    // A rev-list failure must NOT read as "no new commits" — that would make
    // sync print "up to date" over a range it never walked. Fail the sync.
    let rev_list = |range: &[&str]| -> Outcome<Vec<String>> {
        let mut args = vec!["rev-list", "--topo-order", "--reverse"];
        args.extend_from_slice(range);
        let out = Command::new("git")
            .args(&args)
            .current_dir(root)
            .output()
            .map_err(|e| Failure::new(format!("ERROR: git rev-list spawn failed: {e}")))?;
        if !out.status.success() {
            return Err(Failure::new(format!(
                "ERROR: git rev-list {:?} failed ({}): {}",
                range,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect())
    };

    let (mut shas, full_rebuild) = match &resume_sha {
        Some(sha) => {
            let exclude = format!("^{sha}");
            (rev_list(&[exclude.as_str(), head_sha])?, false)
        }
        None => (rev_list(&[head_sha])?, true),
    };

    // DEV-ONLY horizon (see resolve_dev_horizon): on a full rebuild, drop
    // everything before the horizon commit; it becomes the walk's first
    // commit and diffs against the empty tree (the whole tree asserts as
    // of the horizon).
    let mut horizon_start: Option<String> = None;
    if full_rebuild
        && let Some(h) = resolve_dev_horizon(root)
            && let Some(pos) = shas.iter().position(|s| *s == h) {
                let dropped = pos;
                shas.drain(..pos);
                horizon_start = Some(h);
                println!(
                    "One graph: dev_history_horizon active — {dropped} pre-horizon commit(s) excluded from the walk."
                );
            }

    if !shas.is_empty() {
        let commits = match spo_events::collect_commits_from_shas(&shas, horizon_start.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                return Err(Failure::new(format!(
                    "ERROR: could not read commit diffs: {e}\n\
                     Sync aborted; the one graph was not updated. A failing diff usually means repository corruption — run `git fsck`."
                )));
            }
        };

        let outcome = match spo_events::onegraph_walk_engine(
            &commits,
            store,
            &one_graph_uri,
            ctx,
            false, // show_progress — sync prints its own phase summary
            full_rebuild, // clear_first only on a full rebuild
        ) {
            Ok(outcome) => outcome,
            Err(e) if full_rebuild => {
                // A rebuild writes in batches, so the graph holds the part
                // built before the failure. It carries no sync marker (the
                // git2 layer is not loaded yet), so the next sync rebuilds.
                return Err(Failure::new(format!(
                    "ERROR: one-graph rebuild failed: {e}\n\
                     Sync aborted part-way through a full rebuild: the store is INCOMPLETE until a sync succeeds. Fix the cause and re-run `git lex sync` — it will rebuild from the first commit again."
                )));
            }
            Err(e) => {
                // An append loads its events once, at the end of the walk,
                // so nothing of this commit range was written.
                return Err(Failure::new(format!(
                    "ERROR: one-graph build failed: {e}\n\
                     Sync aborted; the one graph was not updated for this commit range. Fix the cause and re-run `git lex sync`."
                )));
            }
        };
        println!(
            "One graph: {} {} commit(s), {} event(s) seen, {} emitted.",
            if full_rebuild { "full rebuild —" } else { "appended" },
            commits.len(),
            outcome.events_seen,
            outcome.events_emitted
        );
    } else {
        println!("One graph: up to date.");
    }
    Ok(())
}

/// Where `git lex sync --rebuild` leaves its request for the next sync.
pub fn rebuild_note(root: &std::path::Path) -> std::path::PathBuf {
    crate::layout::ignore_dir(root).join("rebuild-asked")
}

/// Remove every named graph that is not under this store's own git-lex
/// names. A plain repo's root is the platform root, where this removes
/// nothing.
fn drop_foreign_graphs(store: &Store) {
    let mine = format!("{}git-lex/", crate::git::store_root());
    let foreign: Vec<oxigraph::model::NamedNode> = store
        .named_graphs()
        .filter_map(|g| match g.ok()? {
            oxigraph::model::NamedOrBlankNode::NamedNode(n) if !n.as_str().starts_with(&mine) => Some(n),
            _ => None,
        })
        .collect();
    if foreign.is_empty() {
        return;
    }
    println!("  This store was built under another address. Rebuilding it under {}.", crate::git::store_root());
    // The exported spine is named by commit and holds the old addresses.
    if let Some(root) = crate::find_git_root() {
        let _ = std::fs::remove_dir_all(crate::layout::spine_dir(&root));
    }
    for g in &foreign {
        if let Err(e) = store.remove_named_graph(g) {
            eprintln!("  warning: could not remove the graph {}: {e}", g.as_str());
        }
    }
}

/// The store says what its own named graphs are: one description per graph,
/// in the unnamed graph, which holds nothing else but the statements about
/// the store itself (per goodlux). The description's subject
/// is the graph's name. Its class says what the graph is; the store does no
/// inference, so the parent class is stated too. A query with no GRAPH sees
/// the graphs typed `git-lex:CurrentGraph`, and a query inside one typed
/// `git-lex:OntologyGraph` is never rewritten (`crate::public_query`).
///
/// Written whole each time from the graphs the store holds, so a graph that
/// is gone leaves no description behind.
fn describe_graphs(store: &Store) -> Result<(), String> {
    use oxigraph::model::{GraphNameRef, NamedOrBlankNode};
    const GL: &str = "https://subtexture.org/ontology/git-lex/";
    const A: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>";
    let (owner, visibility) = match crate::find_git_root() {
        Some(root) => {
            let y = crate::RepoYml::load(&root);
            let owner = crate::soul_md::soul_kit_installed(&root)
                .then(|| y.username.clone().filter(|n| crate::identity::valid_username(n)))
                .flatten()
                .map(|user| format!("{}soul/Soul/{user}", crate::git::store_root()));
            (owner, y.visibility.clone().filter(|v| ["private", "shared", "public"].contains(&v.as_str())))
        }
        None => (None, None),
    };
    let (history, now, ontology) =
        (spo_events::lexhistory_graph_iri(), now_graph_iri(), crate::git::graph_uri("repo-ontology"));
    let mut nq = String::new();
    for graph in store.named_graphs() {
        let NamedOrBlankNode::NamedNode(graph) = graph.map_err(|e| format!("cannot list the store's graphs: {e}"))? else {
            continue;
        };
        let g = graph.as_str();
        let kind = if g == history {
            Some("LexHistoryGraph")
        } else if g == now {
            Some("CurrentGraph")
        } else if g == ontology {
            Some("OntologyGraph")
        } else {
            None
        };
        nq.push_str(&format!("<{g}> {A} <{GL}NamedGraph> .\n"));
        if let Some(kind) = kind {
            nq.push_str(&format!("<{g}> {A} <{GL}{kind}> .\n"));
        }
        if let Some(owner) = &owner {
            nq.push_str(&format!("<{g}> <{GL}owner> <{owner}> .\n"));
        }
        if let Some(visibility) = &visibility {
            nq.push_str(&format!("<{g}> <{GL}visibility> \"{visibility}\" .\n"));
        }
    }
    // The unnamed graph also holds the statements about the store itself,
    // which this rewrite must not lose.
    let synced_to = synced_to_statement(store);
    let synced_under = default_graph_statement(store, SYNCED_UNDER_PREDICATE);
    let now_copy = default_graph_statement(store, NOW_COPY_PREDICATE);
    store.clear_graph(GraphNameRef::DefaultGraph).map_err(|e| format!("cannot clear the graph descriptions: {e}"))?;
    store
        .load_from_reader(RdfFormat::NQuads, Cursor::new(nq.as_bytes()))
        .map_err(|e| format!("the graph descriptions failed to load: {e}"))?;
    if let Some(sha) = synced_to {
        write_synced_to(store, &sha)?;
    }
    if let Some(context) = synced_under {
        write_default_graph_statement(store, SYNCED_UNDER_PREDICATE, &context)?;
    }
    if let Some(mark) = now_copy {
        write_default_graph_statement(store, NOW_COPY_PREDICATE, &mark)?;
    }
    Ok(())
}

/// The branch HEAD is on, or None when detached.
fn git_current_branch(root: &std::path::Path) -> Option<String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

/// The repo's default branch: `main` if it exists, else `master`, else
/// whatever branch HEAD is on (single-branch repos with custom names keep
/// working — there is nothing to diverge from).
fn git_default_branch(root: &std::path::Path) -> String {
    for cand in ["main", "master"] {
        let ok = Command::new("git")
            .current_dir(root)
            .args(["show-ref", "--verify", "--quiet", &format!("refs/heads/{cand}")])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return cand.to_string();
        }
    }
    git_current_branch(root).unwrap_or_else(|| "main".to_string())
}

/// Resolve `dev_history_horizon:` (a DATE in repo.yml) to the first commit
/// after it. DEV-ONLY: a stopgap so a repository that predates the
/// v1 data rules can exclude its earlier development history from the
/// graph without touching git. Normal repos never set this. The first
/// walked commit diffs against the EMPTY tree, so the whole tree asserts
/// as of the horizon — untouched old documents keep their facts; only the
/// pre-horizon CHURN is excluded.
fn resolve_dev_horizon(root: &std::path::Path) -> Option<String> {
    let date = crate::RepoYml::load(root).dev_history_horizon?;
    let first = first_commit_on_or_after(root, date.trim());
    if first.is_none() {
        eprintln!("warning: dev_history_horizon '{date}' matches no commit — walking full history");
    }
    first
}

/// The first commit on HEAD's line at or after 00:00:00 (local time) on
/// `date`. Git reads a BARE date as that date at the CURRENT time of day, so
/// `--after <date>` run at 17:00 skips that day's morning commits and
/// the horizon would move with the clock (#24). The midnight is spelled out
/// unless the value already carries a time.
fn first_commit_on_or_after(root: &std::path::Path, date: &str) -> Option<String> {
    let after = if date.contains(':') {
        date.to_string()
    } else {
        format!("{date} 00:00:00")
    };
    let out = Command::new("git")
        .current_dir(root)
        .args(["rev-list", "--reverse", "--after", &after, "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

#[cfg(test)]
mod failure_path_tests {
    //! Error paths return a failure instead of ending the process (#33).
    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let ok = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn repo(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("glx-failure-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        git(&d, &["init", "-q", "-b", "main"]);
        git(&d, &["commit", "-q", "--allow-empty", "-m", "one"]);
        d
    }

    #[test]
    fn sync_on_another_branch_is_refused_with_the_reason() {
        let d = repo("branch");
        assert_eq!(gate_default_branch(&d), Ok(()));
        git(&d, &["checkout", "-q", "-b", "feature"]);
        let f = gate_default_branch(&d).unwrap_err();
        assert_eq!(f.code, 1);
        assert!(f.message.contains("you are on 'feature'"), "{}", f.message);
        assert!(f.message.contains("merge your branch, then sync"), "{}", f.message);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sync_on_a_detached_head_is_refused() {
        let d = repo("detached");
        git(&d, &["checkout", "-q", "--detach"]);
        let f = gate_default_branch(&d).unwrap_err();
        assert!(f.message.contains("HEAD is detached"), "{}", f.message);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_soul_repo_without_soul_md_is_refused() {
        let d = repo("soulmd");
        std::fs::create_dir_all(crate::layout::lex_dir(&d)).unwrap();
        std::fs::write(crate::layout::repo_yml(&d), "name: x\nkit: repolex-ai/git-lex-kit-soul\n").unwrap();
        let f = crate::soul_md::require_soul_md(&d).unwrap_err();
        assert!(f.message.starts_with("fatal: root SOUL.md is missing"), "{}", f.message);
        std::fs::write(d.join("SOUL.md"), "# x\n").unwrap();
        assert_eq!(crate::soul_md::require_soul_md(&d), Ok(()));
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod dev_horizon_tests {
    use super::*;

    fn git(root: &std::path::Path, date: &str, args: &[&str]) {
        let ok = Command::new("git")
            .current_dir(root)
            .args(args)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git {args:?} failed");
    }

    /// Two commits on the horizon date, one just after midnight and one just
    /// before the next. Whatever time of day this test runs, the horizon is
    /// the early one. With a bare date it would be the early one only when
    /// the test ran before 00:30.
    #[test]
    fn horizon_is_the_days_first_commit_at_any_time_of_day() {
        let dir = std::env::temp_dir().join(format!("gitlex-horizon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.as_path();
        git(root, "2026-06-30T12:00:00", &["init", "-q", "."]);
        for t in ["2026-06-30T12:00:00", "2026-07-01T00:30:00", "2026-07-01T23:30:00"] {
            git(root, t, &["commit", "-q", "--allow-empty", "-m", t]);
        }
        let early = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD~1"])
            .output()
            .unwrap();
        let early = String::from_utf8_lossy(&early.stdout).trim().to_string();
        let got = first_commit_on_or_after(root, "2026-07-01");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, Some(early));
    }
}


/// A full rebuild writes the git2 layer and the now view in batches (#15).
/// The batches must not change what is stored, and a load that stops early
/// must leave a store that no reader takes for a synced one.
#[cfg(test)]
mod batched_rebuild_tests {
    use super::*;

    const CG: &str = "https://subtexture.org/git-lex/NamedGraph/commits";
    const FT: &str = "https://subtexture.org/git-lex/NamedGraph/filetree/abc";
    const G2: &str = "https://subtexture.org/ontology/git-lex/git2/";
    const GL: &str = "https://subtexture.org/ontology/git-lex/";
    const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";

    /// A small git2 layer in the producer's own order: per commit, facts
    /// with the ordinal in the middle; then the file tree, whose
    /// commit → file links land back in the commits graph.
    fn git2_layer() -> String {
        let mut nq = String::new();
        for (n, sha) in ["aaa", "bbb", "ccc"].iter().enumerate() {
            let c = format!("<https://subtexture.org/git-lex/git2/Commit/{sha}>");
            nq.push_str(&format!("{c} <{RDF}type> <{G2}Commit> <{CG}> .\n"));
            nq.push_str(&format!("{c} <{G2}id> \"{sha}\" <{CG}> .\n"));
            nq.push_str(&format!("{c} <{G2}ordinalDerived> \"{}\"^^<{XSD_INT}> <{CG}> .\n", n + 1));
            nq.push_str(&format!("{c} <{G2}summary> \"a | b <{G2}ordinalDerived> c\" <{CG}> .\n"));
        }
        for path in ["x.md", "y.md"] {
            let e = format!("<https://subtexture.org/git-lex/git2/IndexEntry/{path}>");
            nq.push_str(&format!("{e} <{RDF}type> <{G2}IndexEntry> <{FT}> .\n"));
            nq.push_str(&format!("{e} <{G2}path> \"{path}\" <{FT}> .\n"));
            nq.push_str(&format!("<https://subtexture.org/git-lex/git2/Commit/ccc> <{G2}file> {e} <{CG}> .\n"));
        }
        nq
    }

    fn quads(store: &Store) -> Vec<String> {
        let mut all: Vec<String> = store.iter().map(|q| q.unwrap().to_string()).collect();
        all.sort();
        all
    }

    /// The statement says where the store is synced to, ahead of any commit
    /// ordinal, and rewriting the graph descriptions keeps it.
    #[test]
    fn the_synced_to_statement_is_the_marker() {
        let store = Store::new().unwrap();
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(git2_layer().as_bytes())).unwrap();
        assert_eq!(synced_to_statement(&store), None);
        assert_eq!(synced_marker(&store).as_deref(), Some("ccc"), "an older store is read by its ordinals");

        write_synced_to(&store, "bbb").unwrap();
        assert_eq!(synced_marker(&store).as_deref(), Some("bbb"));
        write_synced_to(&store, "ccc").unwrap();
        assert_eq!(synced_marker(&store).as_deref(), Some("ccc"), "one statement, replaced");

        describe_graphs(&store).unwrap();
        assert_eq!(synced_to_statement(&store).as_deref(), Some("ccc"));

        forget_synced_to(&store).unwrap();
        assert_eq!(synced_to_statement(&store), None);
    }

    /// At the same commit, a store synced under another program or another
    /// kit ontology is not already synced: its now view was read from the
    /// files by other rules.
    #[test]
    fn a_new_ontology_at_the_same_commit_is_not_already_synced() {
        let root = std::env::temp_dir().join(format!("glx-sync-under-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(crate::layout::kit_ontology_dir(&root, "t")).unwrap();
        std::fs::write(crate::layout::repo_yml(&root), "name: x\nkit: t\n").unwrap();
        let ttl = crate::layout::kit_ontology_dir(&root, "t").join("t.ttl");
        std::fs::write(&ttl, "@prefix t: <https://example.org/old/> .\n").unwrap();
        assert!(Command::new("git").args(["init", "-q"]).current_dir(&root).status().unwrap().success());

        let store = Store::new().unwrap();
        let nq = format!("<https://example.org/d> <https://example.org/p> \"v\" <{}> .\n", now_graph_iri());
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(nq.as_bytes())).unwrap();
        write_synced_to(&store, "abc").unwrap();
        assert!(!already_synced(&store, &root, "abc"), "a store that never said what it was synced under");

        write_default_graph_statement(&store, SYNCED_UNDER_PREDICATE, &crate::walkcache::context_hash(&root)).unwrap();
        assert!(already_synced(&store, &root, "abc"));
        describe_graphs(&store).unwrap();
        assert!(already_synced(&store, &root, "abc"), "rewriting the graph descriptions keeps it");

        std::fs::write(&ttl, "@prefix t: <https://example.org/new/> .\n").unwrap();
        assert!(!already_synced(&store, &root, "abc"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A store whose statement names another commit is not synced to HEAD,
    /// whatever ordinals it holds.
    /// A rebuild writes the commit ordinals before it is finished. A store
    /// stopped there must not read as synced to the newest of them.
    #[test]
    fn a_store_being_rebuilt_is_synced_to_nothing() {
        let store = Store::new().unwrap();
        let nq = format!(
            "<{c}> <{SYNC_MARKER_PREDICATE}> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> <{g}> .\n\
             <{c}> <https://subtexture.org/ontology/git-lex/git2/id> \"ccc\" <{g}> .\n",
            c = "https://example.org/Commit/ccc",
            g = "https://example.org/commits"
        );
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(nq.as_bytes())).unwrap();
        assert_eq!(synced_marker(&store).as_deref(), Some("ccc"));
        say_rebuilding(&store).unwrap();
        assert_eq!(synced_marker(&store), None);
        write_synced_to(&store, "ccc").unwrap();
        assert_eq!(synced_marker(&store).as_deref(), Some("ccc"));
    }

    /// A scratch repo root with the folder the now view's copy lives in.
    fn now_root(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("glx-now-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(crate::layout::now_copy(&root).parent().unwrap()).unwrap();
        root
    }

    fn now_line(s: &str, p: &str, o: &str) -> String {
        format!("<https://subtexture.org/soul/Note/{s}> <{GL}{p}> \"{o}\" <{}> .\n", now_graph_iri())
    }

    fn now_quads(store: &Store) -> Vec<String> {
        quads(store).into_iter().filter(|q| q.contains(now_graph_iri())).collect()
    }

    /// Whatever the store held and whether or not the copy is trusted, the
    /// now view ends as the walk's text, plus the dates of what is still
    /// there.
    #[test]
    fn the_now_view_becomes_the_walks_text_and_keeps_its_dates() {
        let root = now_root("dates");
        let store = Store::new().unwrap();
        let first = now_line("a", "title", "A") + &now_line("b", "title", "B") + &now_line("c", "title", "C");
        load_now_from_walk(&store, &root, &first, "aaa").unwrap();
        write_synced_to(&store, "aaa").unwrap();
        assert_eq!(now_quads(&store).len(), 3);

        // Dates as write_document_dates leaves them: in the store, not in the text.
        let dates = now_line("a", "createdDate", "d1") + &now_line("b", "createdDate", "d2") + &now_line("b", "updatedDate", "d3");
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(dates.as_bytes())).unwrap();

        // a changes, b is gone, c stays, d is new.
        // A line the walk writes twice is one statement, before and after.
        let first = first.clone() + &now_line("c", "title", "C");
        let second = now_line("a", "title", "A2") + &now_line("c", "title", "C") + &now_line("c", "title", "C") + &now_line("d", "title", "D") + &now_line("d", "fileId", "d.md");
        let expect = {
            let mut e: Vec<String> = (second.clone() + &now_line("a", "createdDate", "d1"))
                .lines()
                .map(|l| l.trim_end_matches(" .").to_string())
                .collect();
            e.sort();
            e.dedup();
            e
        };
        for trusted_copy in [true, false] {
            let s = Store::new().unwrap();
            for q in store.iter() {
                s.insert(&q.unwrap()).unwrap();
            }
            if trusted_copy {
                std::fs::write(crate::layout::now_copy(&root), format!("{NOW_COPY_HEAD}aaa\n{first}")).unwrap();
                write_default_graph_statement(&s, NOW_COPY_PREDICATE, "aaa").unwrap();
            } else {
                let _ = std::fs::remove_file(crate::layout::now_copy(&root));
            }
            let load = load_now_from_walk(&s, &root, &second, "bbb").unwrap();
            assert_eq!(load.followed_its_copy, trusted_copy);
            assert_eq!(now_quads(&s), expect, "trusted copy: {trusted_copy}");
            // d was not in the last text; without that text nothing is known to be new.
            assert_eq!(load.appeared.len(), usize::from(trusted_copy));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A copy whose mark the store does not hold was written for some other
    /// store (one that was thrown away, say) and is not used.
    #[test]
    fn a_now_copy_the_store_does_not_know_is_not_trusted() {
        let root = now_root("copy");
        let store = Store::new().unwrap();
        let held = now_line("a", "title", "A") + &now_line("b", "title", "B");
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(held.as_bytes())).unwrap();
        // The copy claims the store holds only `a`: trusted, `b` would stay.
        std::fs::write(crate::layout::now_copy(&root), format!("{NOW_COPY_HEAD}zzz\n{}", now_line("a", "title", "A"))).unwrap();
        let text = now_line("a", "title", "A");
        for mark in [None, Some("yyy")] {
            let s = Store::new().unwrap();
            for q in store.iter() {
                s.insert(&q.unwrap()).unwrap();
            }
            if let Some(mark) = mark {
                write_default_graph_statement(&s, NOW_COPY_PREDICATE, mark).unwrap();
            }
            let load = load_now_from_walk(&s, &root, &text, "bbb").unwrap();
            assert!(!load.followed_its_copy);
            assert_eq!(now_quads(&s).len(), 1);
            // The copy it leaves is the one this store knows.
            let copy = std::fs::read_to_string(crate::layout::now_copy(&root)).unwrap();
            let held = default_graph_statement(&s, NOW_COPY_PREDICATE).unwrap();
            assert!(held.starts_with("bbb-"));
            assert!(copy.starts_with(&format!("{NOW_COPY_HEAD}{held}\n")));
            std::fs::write(crate::layout::now_copy(&root), format!("{NOW_COPY_HEAD}zzz\n{}", now_line("a", "title", "A"))).unwrap();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// git is where a document's dates come from: a date line in the text
    /// is not loaded, with or without a copy to compare against.
    #[test]
    fn a_date_stated_in_a_file_is_not_loaded() {
        let root = now_root("stated");
        let store = Store::new().unwrap();
        let text = now_line("a", "title", "A") + &now_line("a", "updatedDate", "stated");
        load_now_from_walk(&store, &root, &text, "aaa").unwrap();
        assert_eq!(now_quads(&store).len(), 1);
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(now_line("a", "updatedDate", "from-git").as_bytes())).unwrap();
        let load = load_now_from_walk(&store, &root, &text, "bbb").unwrap();
        assert!(load.followed_its_copy);
        assert_eq!(now_quads(&store).iter().filter(|q| q.contains("updatedDate")).count(), 1);
        assert!(now_quads(&store).iter().any(|q| q.contains("from-git")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_document_is_the_subject_of_a_file_id_line() {
        let g = now_graph_iri();
        assert_eq!(document_of(&format!("<https://x/Note/a> <{GL}fileId> <https://x/File/a.md> <{g}> .")), Some("https://x/Note/a"));
        assert_eq!(document_of(&now_line("a", "title", "A")), None);
    }
}

#[cfg(test)]
mod phase_clock_tests {
    use super::PhaseClock;

    #[test]
    fn phases_are_reported_in_order_with_milliseconds() {
        let mut c = PhaseClock::start();
        c.mark("open");
        std::thread::sleep(std::time::Duration::from_millis(12));
        c.mark("git layer");
        c.mark("flush");
        let r = c.report();
        let names: Vec<&str> = r.split(" · ").map(|p| p.rsplit_once(' ').map(|(a, _)| a.rsplit_once(' ').map(|(n, _)| n).unwrap_or(a)).unwrap_or(p)).collect();
        assert_eq!(names, ["open", "git layer", "flush"], "{r}");
        let git_ms: u128 = r.split(" · ").nth(1).unwrap().trim_start_matches("git layer ").trim_end_matches(" ms").parse().unwrap();
        assert!(git_ms >= 12, "{r}");
    }
}

/// An append's git layer writes only what changed (#45). The store it
/// leaves must be the one a clear-and-reload leaves, quad for quad.
#[cfg(test)]
mod diffed_git_load_tests {
    use super::*;
    use std::collections::HashSet;

    fn g(name: &str) -> String {
        graph_uri(name)
    }

    fn all_quads(store: &Store) -> HashSet<String> {
        store.iter().map(|q| q.unwrap().to_string()).collect()
    }

    /// Empty the git layer's graphs and leave every other graph alone.
    fn clear_git_graphs(store: &Store) {
        for graph in diffed_git_graph_iris() {
            let _ = store.remove_named_graph(&oxigraph::model::NamedNode::new_unchecked(graph));
        }
    }

    fn store_with(nq: &str) -> Store {
        let store = Store::new().unwrap();
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(nq.as_bytes())).unwrap();
        store
    }

    #[test]
    fn diffed_load_equals_clear_and_reload() {
        let (c, r, repo) = (g("commits"), g("refs"), g("repo"));
        let (ft_old, ft_new) = (g("filetree"), g("filetree"));
        let lh = spo_events::lexhistory_graph_iri();
        let int = "^^<http://www.w3.org/2001/XMLSchema#integer>";
        // Before: two commits, a file link from the old HEAD, one branch, and
        // the old HEAD's file tree. Plus history, which the git load never touches.
        let before = format!(
            "<https://ex/c1> <https://ex/ord> \"1\"{int} <{c}> .\n\
             <https://ex/c2> <https://ex/ord> \"2\"{int} <{c}> .\n\
             <https://ex/c2> <https://ex/file> <https://ex/aaa/x.md> <{c}> .\n\
             <https://ex/main> <https://ex/target> <https://ex/c2> <{r}> .\n\
             <https://ex/repo> <https://ex/name> \"old\" <{repo}> .\n\
             <https://ex/aaa/x.md> <https://ex/path> \"x.md\" <{ft_old}> .\n\
             <https://ex/e1> <https://ex/assertedIn> <https://ex/c1> <{lh}> .\n"
        );
        // After: a third commit, the numbering shifted (a fetch can do that),
        // the file link and the branch moved, the repo fact changed, a new tree.
        let after = format!(
            "<https://ex/c1> <https://ex/ord> \"1\"{int} <{c}> .\n\
             <https://ex/c2> <https://ex/ord> \"3\"{int} <{c}> .\n\
             <https://ex/c3> <https://ex/ord> \"2\"{int} <{c}> .\n\
             <https://ex/c3> <https://ex/file> <https://ex/bbb/x.md> <{c}> .\n\
             <https://ex/main> <https://ex/target> <https://ex/c3> <{r}> .\n\
             <https://ex/repo> <https://ex/name> \"new\" <{repo}> .\n\
             <https://ex/bbb/x.md> <https://ex/path> \"x.md\" <{ft_new}> .\n"
        );

        let reloaded = store_with(&before);
        clear_git_graphs(&reloaded);
        reloaded.load_from_reader(RdfFormat::NQuads, Cursor::new(after.as_bytes())).unwrap();

        // Both ways of finding the difference: reading the store back, and
        // comparing against the text loaded last time.
        for previous in [None, Some(before.as_str())] {
            let diffed = store_with(&before);
            load_git2_diffed(&diffed, &after, previous).unwrap();
            assert_eq!(all_quads(&diffed), all_quads(&reloaded), "previous text: {}", previous.is_some());
            assert!(!all_quads(&diffed).iter().any(|q| q.contains("/aaa/x.md")));
        }
    }

    /// Nothing changed: the load is a no-op, and still equals a reload.
    #[test]
    fn unchanged_layer_stays_identical() {
        let c = g("commits");
        let nq = format!("<https://ex/c1> <https://ex/ord> \"1\" <{c}> .\n");
        for previous in [None, Some(nq.as_str())] {
            let diffed = store_with(&nq);
            load_git2_diffed(&diffed, &nq, previous).unwrap();
            assert_eq!(all_quads(&diffed), all_quads(&store_with(&nq)));
        }
    }

    /// The file tree is one graph addressed by path (per goodlux):
    /// a commit that changes one file rewrites that file's entry only, the
    /// store still ends exactly as a reload leaves it, and a store that
    /// holds a per-commit `filetree/<sha>` graph loses it.
    #[test]
    fn file_tree_updates_by_path() {
        let (c, ft) = (g("commits"), g("filetree"));
        let e = |p: &str| format!("<https://subtexture.org/git-lex/git2/IndexEntry/{p}>");
        let tree = |head: &str, y_blob: &str| {
            let mut nq = String::new();
            for (p, blob) in [("x.md", "b1"), ("y.md", y_blob), ("z.md", "b3")] {
                nq.push_str(&format!("{} <https://ex/path> \"{p}\" <{ft}> .\n", e(p)));
                nq.push_str(&format!("{} <https://ex/id> \"{blob}\" <{ft}> .\n", e(p)));
                nq.push_str(&format!("<https://ex/{head}> <https://ex/file> {} <{c}> .\n", e(p)));
            }
            nq
        };
        let before = tree("c1", "b2");
        let after = tree("c2", "b2-edited");

        let reloaded = store_with(&before);
        clear_git_graphs(&reloaded);
        reloaded.load_from_reader(RdfFormat::NQuads, Cursor::new(after.as_bytes())).unwrap();

        for previous in [None, Some(before.as_str())] {
            let diffed = store_with(&before);
            // Only y.md's id changed, so of the file tree's six quads, one
            // goes and one comes; the three commit links move to the new HEAD.
            load_git2_diffed(&diffed, &after, previous).unwrap();
            assert_eq!(all_quads(&diffed), all_quads(&reloaded));
            assert!(all_quads(&diffed).iter().any(|q| q.contains("b2-edited")));
            assert!(!all_quads(&diffed).iter().any(|q| q.contains("\"b2\"")));
        }
    }

    /// The copy of the git layer is trusted only for the commit the store
    /// is synced to; anything else, or no copy, takes the exact slow path.
    #[test]
    fn git_layer_copy_is_trusted_only_at_the_synced_commit() {
        let root = std::env::temp_dir().join(format!("glx-gitcopy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(crate::layout::ignore_dir(&root)).unwrap();
        let c = g("commits");
        let int = "^^<http://www.w3.org/2001/XMLSchema#integer>";
        let layer = format!(
            "<https://subtexture.org/git-lex/git2/Commit/aaa> <{SYNC_MARKER_PREDICATE}> \"1\"{int} <{c}> .\n\
             <https://subtexture.org/git-lex/git2/Commit/aaa> <https://subtexture.org/ontology/git-lex/git2/id> \"aaa\" <{c}> .\n"
        );
        let store = store_with(&layer);
        assert!(previous_git_layer(&root, &store).is_none(), "no copy");
        keep_git_layer_copy(&root, "aaa", &layer);
        assert!(previous_git_layer(&root, &store).is_some(), "copy at the synced commit");
        keep_git_layer_copy(&root, "bbb", &layer);
        assert!(previous_git_layer(&root, &store).is_none(), "copy at another commit");
        forget_git_layer_copy(&root);
        assert!(previous_git_layer(&root, &store).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
