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
/// so the daemon log carries the split (git-lex#44: on lUX a sync is
/// 35 s and nothing said where).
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
    // is repo.yml `genesis_sha:` (legacy `first_commit:` self-migrates);
    // identity.yml still written for Pool's boot-skip until its read cuts
    // over. IRIs no longer carry it — see git.rs Task-2 IRI families.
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

    if fast_path_hit(&store, &root, &head_sha) {
        // An older build left only one graph described.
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

    let onegraph_resume = validated_resume(&root, resume_point(&store, &root, &head_sha), &head_sha);
    // No resume point = the one graph is rebuilt from the first commit.
    let full_rebuild = onegraph_resume.is_none();
    clock.mark("resume point");
    if full_rebuild {
        // Killed part-way, the rebuild must not leave a store that says it
        // is synced.
        say_rebuilding(&store).map_err(|e| Failure::new(format!("ERROR: {e}")))?;
    }

    // An append keeps the git layer's graphs: the git layer step after the
    // walk updates them to exactly what a fresh load would hold (#45).
    clear_derived_graphs(&store, !full_rebuild);
    let now_present = store
        .contains_named_graph(&oxigraph::model::NamedNode::new_unchecked(now_graph_iri()))
        .unwrap_or(false);

    // The ontology graph is reloaded from the installed kit TTLs on every
    // sync: kit-update, kit-add, kit-remove and init only write the files,
    // and the next sync (run by gitlexd, which holds the store) loads them.
    // Nine files, a few thousand statements — cheaper to reload than to
    // track whether they changed (goodlux, 2026-11-10).
    crate::nquad::load_ontology_graph(&store);
    clock.mark("clear derived + reload ontology");


    let mut git_count = 0;

    // Extraction: the ONE working-tree walk WRITES both sidecar families
    // (.fm.spo + .md.spo — the one graph's source) and derives the
    // working-tree now view. The now view is NO LONGER loaded into the
    // store (Rob-ruled: the now graph died as a store product — the one
    // graph's base layer is current state), so its text is not built: the
    // sync report's fact count comes back from the walk as a number.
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

    // ─── One-graph phase: append new commits' statement events.
    // Shares the SAME resolver context, so one-graph facts resolve
    // identically to now-view facts (and the indexes build once per sync,
    // not twice). ───
    let dates_from = onegraph_resume.clone();
    let onegraph = sync_onegraph_walk(&store, &root, onegraph_resume, &resolver_ctx, &head_sha)?;
    clock.mark("history (one graph)");

    // Regenerate the git2 machinery layer (commits/signatures/refs/filetree)
    // for the HEAD this sync resolved at its start. An append loads it here,
    // AFTER the walk, writing only what changed (#45): the commit ordinals
    // are the sync marker, so HEAD's ordinal lands only once its events are
    // in. Killed before this point, the next sync resumes from the previous
    // commit and walks the same range again. A full rebuild loads it after
    // the now view (below): it writes in batches (#15), marker last.
    if !full_rebuild {
        git_count = load_git2_layer(&store, Git2Load::Diffed, &head_sha, &root)?;
        clock.mark("git layer (changes only)");
    }

    // ─── Stale graph cleanup ───
    // Subsumed by the Phase-1 clear filter: every graph not on the keep-list
    // (the one graph + repo-ontology) is removed each sync — including the
    // RETIRED families (sync/<sha>, history, meta, changeset/, blame/) and
    // all legacy urn:soul:* names. Migration off every old layout is
    // automatic on the first new-binary sync.

    // The now view follows the base layer. A full rebuild (or a store that
    // has no now view yet) copies all of it; otherwise only the subjects
    // this walk changed can differ, and only they are refreshed.
    //
    // ── Full rebuild: everything in batches, the marker LAST (#15) ──
    // Nothing is stored to say how far a sync got: the commits graph is the
    // marker (goodlux-ruled; see resume_point). A rebuild held in one store
    // transaction cost memory that grew with the whole of history, so the
    // rebuild writes the one graph, the now view and the git2 layer in
    // bounded batches — and the commit ordinals, which every "is this store
    // synced?" reader keys on, go in last, in one transaction. Killed at any
    // point before that, the store has no marker: the next sync finds no
    // resume point and rebuilds from the first commit.
    if full_rebuild {
        git_count = load_git2_layer(&store, Git2Load::BatchedMarkerLast, &head_sha, &root)?;
        clock.mark("git layer (full, batched)");
    }

    // Every sync proves the store coherent or aborts. The proof joins
    // events to commit ordinals, so it follows the git2 layer. A full
    // rebuild proves the whole store; an append proves the statements it
    // changed (goodlux, 2026-10-04).
    verify_onegraph(&store, (!full_rebuild).then_some(&onegraph.changed_statements))?;
    clock.mark("store check");

    // Each document's created and changed dates come from the commits that
    // touched its file, and are written into the now view after it is built
    // (goodlux, 2026-11-22). A store with no now view yet has no dates to
    // keep, so it reads the whole history like a rebuild.
    let whole_history = full_rebuild || !now_present || !now_load.followed_its_copy;
    write_document_dates(&store, &root, if whole_history { None } else { dates_from.as_deref() }, &head_sha)?;
    // A document that was gone and is back has no commit in the new range
    // that adds it, so its dates are read from every commit.
    if !whole_history && any_without_a_created_date(&store, &now_load.appeared) {
        write_document_dates(&store, &root, None, &head_sha)?;
    }
    clock.mark("document dates");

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
    println!("  git2 layer: {} quads; extracted: {} now-view facts", git_count, fm_count);
    println!("Store: {}", store_shown.display());

    // Spine refresh — every sync, every repo, no gate (Rob-ruled
    // 2026-08-29). Kept AFTER the sync report: sync's own success is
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
    // ══ DESIGN DECISION (Rob-ruled 2026-07-28): git-lex tracks the DEFAULT
    // BRANCH, full stop. The semantic history is the history of the project
    // as a whole — branches earn their place in it by merging, which is
    // what git branches are for. This deliberately breaks from "track
    // whatever git state you're in":
    //   - "what is true now" is never ambiguous (no branch-dependent state);
    //   - the resume point can never be poisoned by commits from refs the
    //     walk never visits (the silent-skip failure the adversarial review
    //     demonstrated);
    //   - the model fits in one sentence for the docs.
    // NOT-CHOSEN alternative, recorded for future revisiting: per-branch
    // walking with an ancestor-filtered resume (one extra git call). It
    // prevents the skip bug but NOT the deeper ambiguity — after syncing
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

    // ─── Fast path: already-synced no-op ───
    // If the commits graph already contains HEAD (the previous sync reached
    // this commit) AND the extract dir is clean (no uncommitted .spo
    // changes), every phase of sync would rebuild identical state. Skip.
    //
    // Contract this depends on: the oxigraph store is derived. If you've
    // manually mutated it, rebuild via `rm -rf .lex/_ignore/oxigraph`.
fn fast_path_hit(store: &Store, root: &std::path::Path, head_sha: &str) -> bool {
    // The ordinal, not "any fact about HEAD": the ordinals are the sync
    // marker (SYNC_MARKER_PREDICATE), written last by a batched rebuild.
    let probe = format!(
        "ASK {{ GRAPH <{}> {{ <{}> <{}> ?o }} }}",
        graph_uri("commits"), crate::git2_nquads::git2_uri(&format!("Commit/{head_sha}")), SYNC_MARKER_PREDICATE
    );
    // The synced-to statement decides when the store has one. A store last
    // written by a build without it is judged by HEAD's ordinal, and the
    // caller writes the statement once the fast path is taken.
    let already_synced = match synced_to_statement(store) {
        Some(sha) => sha == head_sha,
        None => oxigraph::sparql::SparqlEvaluator::new()
            .parse_query(&probe)
            .ok()
            .and_then(|q| q.on_store(store).execute().ok())
            .map(|r| matches!(r, oxigraph::sparql::QueryResults::Boolean(true)))
            .unwrap_or(false),
    };

    // The fast path also requires the one graph to EXIST — an
    // already-synced store from before the one-graph era (or one whose
    // graph was cleared) must fall through so the phase builds it.
    let onegraph_present = {
        let probe = format!(
            "ASK {{ GRAPH <{}> {{ ?s ?p ?o }} }}",
            spo_events::lexhistory_graph_iri()
        );
        oxigraph::sparql::SparqlEvaluator::new()
            .parse_query(&probe)
            .ok()
            .and_then(|q| q.on_store(store).execute().ok())
            .map(|r| matches!(r, oxigraph::sparql::QueryResults::Boolean(true)))
            .unwrap_or(false)
    };

    // The fast path must also be format-current: an old-subject-model
    // store (pre-re-anchor) with no new commits would otherwise report
    // "already synced" forever and never take the one-time cutover
    // rebuild. Same probe as the resume check below. A repo with no
    // sidecar-bearing files never has File facts and so never fast-
    // paths — a full sync of an empty extract tree is cheap.
    let reanchored = {
        let probe = format!(
            "ASK {{ GRAPH <{}> {{ ?s <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <https://repolex.ai/ontology/git-lex/File> }} }}",
            spo_events::lexhistory_graph_iri()
        );
        oxigraph::sparql::SparqlEvaluator::new()
            .parse_query(&probe)
            .ok()
            .and_then(|q| q.on_store(store).execute().ok())
            .map(|r| matches!(r, oxigraph::sparql::QueryResults::Boolean(true)))
            .unwrap_or(false)
    };

    if already_synced && onegraph_present && reanchored {
        // Check .lex/extract/ for uncommitted .spo changes
        let dirty = Command::new("git")
            .args(["status", "--porcelain", "--", ".lex/extract/"])
            .current_dir(root)
            .output()
            .ok()
            .map(|o| !o.stdout.is_empty())
            .unwrap_or(true); // on error, fall through to full sync
        if dirty {
            return false;
        }

        // Rewind probe (#107): "HEAD is in the commits graph" is satisfied
        // by ANY previously-synced ancestor — after `git reset --hard`,
        // HEAD is exactly that, and this fast path would print "Already
        // synced" over a one graph still carrying the rewound-away
        // commits' events. Fall through; resume_point prints the loud
        // line and forces the full rebuild.
        return rewound_event_commits(store, root, head_sha).is_empty();
    }
    false
}

/// Rewind probe (#107): commits the one graph WITNESSED that are no longer
/// on the default branch's line.
///
/// After `git reset --hard` (or a rebase), HEAD is an ancestor the store
/// already synced — so the fast path's "is HEAD in the commits graph?"
/// answers yes, and the resume point (newest stored ancestor-of-HEAD) is
/// HEAD itself, so the append phase appends nothing. Both checks look only
/// at commits that ARE on the line; neither can see events from commits
/// that no longer are. Result before this probe: rewound-away commits'
/// statement events stayed in the one graph forever, and the now view kept
/// describing a history the branch no longer has.
///
/// The one graph itself is the honest instrument: every event names the
/// commit it was witnessed in (assertedIn/retractedIn), and the walk only
/// ever follows the default branch — so every witnessed commit MUST be an
/// ancestor of HEAD. Any that isn't means the line was rewritten, and the
/// graph must be rebuilt from the line that exists now (same law as fetch
/// scope vs rebuild scope: a total change to the source needs a total
/// rebuild of the derivation).
///
/// One SPARQL DISTINCT + one `git rev-list HEAD` set. On git failure this
/// returns empty (no forced rebuild): the sync phases run their own
/// rev-list with a loud exit, so a broken repo fails there, not silently
/// here.
fn rewound_event_commits(store: &Store, root: &std::path::Path, head_sha: &str) -> Vec<String> {
    let q = format!(
        "SELECT DISTINCT ?c WHERE {{ GRAPH <{}> {{ \
           {{ ?e <{}> ?c }} UNION {{ ?e <{}> ?c }} }} }}",
        spo_events::lexhistory_graph_iri(),
        spo_events::ONEGRAPH_ASSERTED_IN,
        spo_events::ONEGRAPH_RETRACTED_IN
    );
    let commit_prefix = crate::git2_nquads::git2_uri("Commit/");
    let witnessed: Vec<String> = oxigraph::sparql::SparqlEvaluator::new()
        .parse_query(&q)
        .ok()
        .and_then(|q| q.on_store(store).execute().ok())
        .map(|r| match r {
            oxigraph::sparql::QueryResults::Solutions(sols) => sols
                .flatten()
                .filter_map(|s| match s.get("c") {
                    Some(oxigraph::model::Term::NamedNode(n)) => n
                        .as_str()
                        .strip_prefix(commit_prefix.as_str())
                        .map(|sha| sha.to_string()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        })
        .unwrap_or_default();
    if witnessed.is_empty() {
        return Vec::new();
    }
    let out = Command::new("git")
        .args(["rev-list", head_sha])
        .current_dir(root)
        .output();
    let Ok(out) = out else { return Vec::new() };
    if !out.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let on_line: std::collections::HashSet<&str> =
        stdout.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    witnessed
        .into_iter()
        .filter(|sha| !on_line.contains(sha.as_str()))
        .collect()
}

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
    // Whatever graph holds it: gitlexd calls this for every soul it serves,
    // and a graph's name now depends on whose store it is. Naming the
    // commits graph of the process's own repo found nothing in any other
    // soul's store, so gitlexd reported them all as never synced.
    let q = format!(
        "SELECT ?sha WHERE {{ GRAPH ?g {{ \
           ?c <{SYNC_MARKER_PREDICATE}> ?o ; \
              <https://repolex.ai/ontology/git-lex/git2/id> ?sha }} \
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
pub const SYNCED_TO_PREDICATE: &str = "https://repolex.ai/ontology/git-lex/syncedTo";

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
    let resume = validated_resume(&root, reached, &head_sha);
    // Unsynced while it is written: a build that stops part-way starts over.
    let failed = |e: String| Failure::new(format!("ERROR: {e}"));
    forget_synced_to(&store).map_err(failed)?;
    let ctx = crate::nquad::ResolverContext::build(&root);
    sync_onegraph_walk(&store, &root, resume, &ctx, &head_sha)?;
    write_synced_to(&store, &head_sha).map_err(failed)?;
    store.flush().map_err(|e| failed(format!("cannot write the history store: {e}")))?;
    Ok(head_sha)
}

fn resume_point(store: &Store, root: &std::path::Path, head_sha: &str) -> Option<String> {
    // ─── Rewind check FIRST (#107): if the one graph witnessed commits
    // that are no longer on the default branch's line, no resume point is
    // valid — the graph describes a history the branch no longer has, and
    // appending onto it would keep the phantom events forever. Full
    // rebuild (the walk engine clears the one graph when resume is None),
    // so the store equals what a fresh clone would derive from the line
    // that exists now.
    let rewound = rewound_event_commits(store, root, head_sha);
    if !rewound.is_empty() {
        println!(
            "One graph: history rewind detected — {} commit(s) it witnessed are no longer \
             on the default branch (git reset/rebase). FULL rebuild from the current line; \
             the rewound commits' events are dropped with their commits.",
            rewound.len()
        );
        return None;
    }

    // ─── One-graph resume point: read BEFORE Phase 1 clears the commits
    // graph. The resume commit = the NEWEST commit in the PREVIOUS sync's
    // commits graph that is an ANCESTOR OF HEAD. No stored marker
    // (Rob-ruled): the persisted commit data IS the marker — a no-change
    // commit still lands in the commits graph, so "newest in store" is the
    // true high-water mark. The ancestor gate is belt and braces: the
    // commits graph holds only HEAD's line, but a store synced before that
    // (built from every ref) can still carry a feature-branch or
    // fetched-ahead remote tip until its first sync on this build, and
    // taking the bare max ordinal would make that tip the resume point.
    let onegraph_resume: Option<String> = {
        let q = format!(
            "SELECT ?sha WHERE {{ GRAPH <{}> {{ \
               ?c <{SYNC_MARKER_PREDICATE}> ?o ; \
                  <https://repolex.ai/ontology/git-lex/git2/id> ?sha }} \
             }} ORDER BY DESC(?o)",
            graph_uri("commits")
        );
        let is_head_ancestor = |sha: &str| -> bool {
            std::process::Command::new("git")
                .args(["merge-base", "--is-ancestor", sha, head_sha])
                .current_dir(root)
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        oxigraph::sparql::SparqlEvaluator::new()
            .parse_query(&q)
            .ok()
            .and_then(|q| q.on_store(store).execute().ok())
            .and_then(|r| match r {
                oxigraph::sparql::QueryResults::Solutions(sols) => sols
                    .flatten()
                    .filter_map(|s| {
                        s.get("sha").map(|t| match t {
                            oxigraph::model::Term::Literal(l) => l.value().to_string(),
                            other => other.to_string(),
                        })
                    })
                    .find(|sha| is_head_ancestor(sha)),
                _ => None,
            })
    };

    // ─── Re-anchor format probe (identity model cutover, 2026-08-02) ───
    // A one graph built by the pre-re-anchor emitter carries path-family
    // subjects and ZERO `git-lex:File` type facts (the re-anchored emitter
    // asserts one per sidecar-bearing file). Resuming onto such a store
    // would mix two subject models in one graph — force the full rebuild
    // instead. Derived probe, no stored marker: same ethos as the resume
    // point ("the persisted data IS the marker").
    let onegraph_resume: Option<String> = match onegraph_resume {
        Some(sha) => {
            let probe = format!(
                "ASK {{ GRAPH <{}> {{ ?s <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
                 <https://repolex.ai/ontology/git-lex/File> }} }}",
                spo_events::lexhistory_graph_iri()
            );
            let file_typed = oxigraph::sparql::SparqlEvaluator::new()
                .parse_query(&probe)
                .ok()
                .and_then(|q| q.on_store(store).execute().ok())
                .map(|r| matches!(r, oxigraph::sparql::QueryResults::Boolean(true)))
                .unwrap_or(false);
            if file_typed {
                Some(sha)
            } else {
                println!(
                    "One graph: pre-re-anchor subject model detected — FULL rebuild under \
                     the identity-model emitter (one-time cutover)."
                );
                None
            }
        }
        None => None,
    };
    onegraph_resume
}

fn clear_derived_graphs(store: &Store, keep_diffed_git_graphs: bool) {
    let diffed = diffed_git_graph_iris();
    // ─── Phase 1: Clear and regenerate virtual graphs ───
    // Virtual graphs are ephemeral — rebuilt from git every sync.
    // We remove EVERY graph that is not on the keep-list below (the one
    // graph, repo-ontology, the now view), then reload. The old sync/<sha>
    // family is retired and is swept like any other graph.

    // Find all existing graph names
    // Enumerate via named_graphs(), NOT a GRAPH ?g pattern — a pattern query
    // only sees graphs holding at least one triple, so an already-empty legacy
    // graph would linger registered forever.
    let existing_graphs: Vec<String> = store
        .named_graphs()
        .filter_map(|g| g.ok())
        .map(|g| match g {
            oxigraph::model::NamedOrBlankNode::NamedNode(n) => n.as_str().to_string(),
            other => other.to_string(),
        })
        .collect();

    for graph_uri in &existing_graphs {
        // Keep-list: the one graph (persistent, append-only — incremental
        // appends; full rebuild only via the spike command or an
        // invalid-resume fallback), the repo-ontology graph (reloaded in
        // place right after this sweep) and the now view (refreshed after
        // the walk from what the walk changed). EVERYTHING else is derived and
        // regenerated — including the retired sync/<sha>, history, and meta
        // families, which this sweep removes from pre-cutover stores.
        if *graph_uri != crate::git::graph_uri("repo-ontology")
            && graph_uri != spo_events::lexhistory_graph_iri()
            && graph_uri != now_graph_iri()
            && !(keep_diffed_git_graphs && diffed.contains(graph_uri))
            && let Ok(graph) = oxigraph::model::NamedNode::new(graph_uri) {
                // remove (not clear): drops the graph's registration too, so a
                // one-time legacy name (urn:soul:*) doesn't linger as an empty
                // graph in the store forever.
                if let Err(e) = store.remove_named_graph(&graph) {
                    eprintln!("warning: failed to clear graph {}: {} — stale triples may mix with the regeneration", graph_uri, e);
                }
            }
    }
}

    // ─── Materialize the now VIEW ───
    // NamedGraph/now = the one graph's base layer (current facts), copied
    // out as a standalone graph each sync. This is a VIEW in the ruled sense
    // ("'now' is a view — a query, OR A MATERIALIZED GRAPH, derived from the
    // one graph"): derived, disposable, rebuilt every sync, never edited.
    // It exists so downstream consumers (Syrinx, viz, agents) can query
    // current state as plain triples without filtering event machinery.
fn commits_graph_iri() -> &'static str {
    static IRI: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    IRI.get_or_init(|| crate::git::graph_uri("commits"))
}

fn now_graph_iri() -> &'static str {
    static IRI: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    IRI.get_or_init(|| crate::git::graph_uri("now"))
}

const CREATED_DATE: &str = "https://repolex.ai/ontology/git-lex/createdDate";
const UPDATED_DATE: &str = "https://repolex.ai/ontology/git-lex/updatedDate";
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
/// (goodlux, 2026-11-22). One `git log` for the range: a save of one commit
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
    let file_id = NamedNodeRef::new_unchecked("https://repolex.ai/ontology/git-lex/fileId");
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
/// Nothing is stored to say how far a sync got (goodlux-ruled) — the
/// persisted commit data IS the marker. Every reader that asks "is this
/// store synced, and to where?" keys on the ordinal: the fast path, the
/// resume point, and the spine's newest-synced-commit. So a rebuild that
/// writes in batches must write the ordinals LAST, in one transaction: a
/// store without them is a store no reader mistakes for a finished one.
const SYNC_MARKER_PREDICATE: &str = "https://repolex.ai/ontology/git-lex/git2/ordinalDerived";

/// How the git2 layer goes into the store.
enum Git2Load {
    /// An append's load (#45): leaves every git graph exactly as a whole
    /// reload would, but writes only the quads that differ.
    Diffed,
    /// A full rebuild's load: bounded batches, the sync marker last (#15).
    /// One transaction held the whole layer in memory at about 3 KB a quad
    /// (measured: 1.03M quads, +2.9 GB), most of it the file tree.
    BatchedMarkerLast,
}

/// Regenerate the git2 layer (commits/signatures/refs/filetree) and load
/// it. Returns the number of quads.
fn load_git2_layer(store: &Store, how: Git2Load, head_sha: &str, root: &std::path::Path) -> Outcome<usize> {
    let previous = match how {
        Git2Load::Diffed => previous_git_layer(root, store),
        Git2Load::BatchedMarkerLast => None,
    };
    forget_git_layer_copy(root);
    let git_nq = crate::git2_nquads::generate_git2_nquads_at(Some(head_sha));
    let count = match how {
        Git2Load::Diffed => {
            load_git2_diffed(store, &git_nq, previous.as_deref())
                .map_err(|e| Failure::new(format!("ERROR: failed to load the git layer: {e}")))?;
            git_nq.lines().count()
        }
        Git2Load::BatchedMarkerLast => {
            let mut loader = MarkerLastLoader::new(store, spo_events::REBUILD_BATCH_QUADS);
            crate::git2_nquads::NqSink::push_str(&mut loader, &git_nq);
            loader.finish().map_err(|e| Failure::new(format!("ERROR: failed to load the git layer: {e}")))?
        }
    };
    keep_git_layer_copy(root, head_sha, &git_nq);
    Ok(count)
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
/// about 2 s on lUX's 417k git quads against milliseconds for the text.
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
const NOW_COPY_PREDICATE: &str = "https://repolex.ai/ontology/git-lex/nowViewCopy";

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
    rest.starts_with("<https://repolex.ai/ontology/git-lex/fileId> ").then_some(subject)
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

/// Is this N-Quads line a sync-marker quad? (`<s> <p> o <g> .` — the
/// subject is an IRI, so the predicate is the second space-separated term.)
fn is_sync_marker_line(line: &str) -> bool {
    line.split_once(' ')
        .and_then(|(_, rest)| rest.strip_prefix('<'))
        .and_then(|rest| rest.strip_prefix(SYNC_MARKER_PREDICATE))
        .is_some_and(|rest| rest.starts_with("> "))
}

/// Takes N-Quads text as it is produced and loads it `batch_quads` lines per
/// store transaction, holding back the sync-marker quads for one final
/// transaction ([`MarkerLastLoader::finish`]). The git2 layer carries no
/// blank nodes, so where a batch ends changes nothing that is stored.
struct MarkerLastLoader<'a> {
    store: &'a Store,
    batch_quads: usize,
    /// A line still waiting for its newline.
    carry: String,
    batch: String,
    held: usize,
    marker: String,
    lines: usize,
    /// The first load failure; nothing is loaded after it.
    error: Option<String>,
}

impl<'a> MarkerLastLoader<'a> {
    fn new(store: &'a Store, batch_quads: usize) -> Self {
        MarkerLastLoader {
            store,
            batch_quads: batch_quads.max(1),
            carry: String::new(),
            batch: String::new(),
            held: 0,
            marker: String::new(),
            lines: 0,
            error: None,
        }
    }

    fn line(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        self.lines += 1;
        if is_sync_marker_line(line) {
            self.marker.push_str(line);
            return;
        }
        self.batch.push_str(line);
        self.held += 1;
        if self.held >= self.batch_quads {
            self.load_batch();
        }
    }

    fn load_batch(&mut self) {
        if self.error.is_none()
            && let Err(e) = self
                .store
                .load_from_reader(RdfFormat::NQuads, Cursor::new(self.batch.as_bytes()))
        {
            self.error = Some(e.to_string());
        }
        self.batch.clear();
        self.held = 0;
    }

    /// Load what is left, then — only if every batch loaded — the marker.
    /// Returns the number of quad lines taken.
    fn finish(mut self) -> Result<usize, String> {
        let last = std::mem::take(&mut self.carry);
        if !last.is_empty() {
            self.line(&format!("{last}\n"));
        }
        self.load_batch();
        if let Some(e) = self.error {
            return Err(e);
        }
        self.store
            .load_from_reader(RdfFormat::NQuads, Cursor::new(self.marker.as_bytes()))
            .map_err(|e| e.to_string())?;
        Ok(self.lines)
    }
}

impl crate::git2_nquads::NqSink for MarkerLastLoader<'_> {
    fn push_str(&mut self, text: &str) {
        let mut rest = text;
        while let Some(end) = rest.find('\n') {
            let (head, tail) = rest.split_at(end + 1);
            if self.carry.is_empty() {
                self.line(head);
            } else {
                self.carry.push_str(head);
                let whole = std::mem::take(&mut self.carry);
                self.line(&whole);
            }
            rest = tail;
        }
        self.carry.push_str(rest);
    }
}

/// How many facts the HISTORY says are true right now — the derived half of
/// the state-parity check, compared against `base_count` (what the base layer
/// actually holds). A disagreement means the store is corrupt.
///
/// ── Why this shape (2026-08-23) ──────────────────────────────────────────
/// A statement is live when its LATEST assertion is later than its LATEST
/// retraction (and trivially live when it was never retracted). Two grouped
/// MAX aggregates and one comparison — each side scanned once.
///
/// The previous formulation asked the equivalent question the other way:
/// "does SOME assertion of this statement have no retraction at-or-after
/// it?", as a correlated FILTER NOT EXISTS carrying a two-graph join. The
/// planner ran that inner join once per candidate assertion, so cost grew
/// with events SQUARED while the aggregate form grows linearly. Measured
/// head-to-head on real stores, same answer both ways:
///
/// ```text
/// W4R3Z (24k quads,  7,237 events):   4,322 ms →     139 ms   (31x)
/// lUX (479k quads, 132,456 events): 844,446 ms →   1,560 ms  (541x)
/// ```
///
/// On lUX that one query WAS a one-commit sync: 14m04s of a 14m44s run.
///
/// EQUIVALENCE (the claim the tests below pin, including the boundary):
///   - maxAssert > maxRetract → the assertion at maxAssert has nothing
///     at-or-after it, so the old query counts it. Live both ways.
///   - maxAssert <= maxRetract → EVERY assertion has the retraction at
///     maxRetract at-or-after it, so the old query counts none of them.
///     Dead both ways — including maxAssert == maxRetract, i.e. asserted
///     and retracted in the SAME commit, which both forms treat as dead.
///   - Never asserted → neither form counts it (both are driven by asserts).
///
/// Verify no longer runs this query: [`history_counts`] replaced it (#49),
/// and the tests keep it as the oracle the one-pass count must agree with.
#[cfg(test)]
const DERIVED_COUNT_Q: &str = "\
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
PREFIX gl: <https://repolex.ai/ontology/git-lex/> \
PREFIX g2: <https://repolex.ai/ontology/git-lex/git2/> \
SELECT (COUNT(*) AS ?n) WHERE { \
  { SELECT ?tt (MAX(?oa) AS ?maxA) WHERE { \
      GRAPH <https://repolex.ai/git-lex/LexHistoryGraph> { ?a rdf:reifies ?tt ; gl:assertedIn ?ca } \
      GRAPH <https://repolex.ai/git-lex/NamedGraph/commits> { ?ca g2:ordinalDerived ?oa } \
    } GROUP BY ?tt } \
  OPTIONAL { SELECT ?tt (MAX(?orr) AS ?maxR) WHERE { \
      GRAPH <https://repolex.ai/git-lex/LexHistoryGraph> { ?r rdf:reifies ?tt ; gl:retractedIn ?cr } \
      GRAPH <https://repolex.ai/git-lex/NamedGraph/commits> { ?cr g2:ordinalDerived ?orr } \
    } GROUP BY ?tt } \
  FILTER(!BOUND(?maxR) || ?maxR < ?maxA) }";

/// What the one-graph walk did, for the now-view step after it.
struct OnegraphPhase {
    /// Statements this append asserted or retracted (empty on a rebuild).
    changed_statements: std::collections::HashSet<String>,
}

/// The resume point, or None when it cannot be resumed from.
///
/// Belt-and-braces on top of the main-only gate: a resume commit that is
/// gone, or is not an ancestor of HEAD, can only mean external interference
/// (manual store surgery, a force-push that kept the sha alive on another
/// ref). Never walk past it — fall back to a full rebuild. Decided here,
/// before any store write, because a full rebuild orders its writes
/// differently from an append (see cmd_sync).
fn validated_resume(root: &std::path::Path, resume_sha: Option<String>, head_sha: &str) -> Option<String> {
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
        "warning: one-graph resume commit {sha} is gone or not an ancestor of HEAD (history rewritten?) — FULL one-graph rebuild"
    );
    None
}

/// The one-graph walk: append the new commits' statement events (or, with
/// no resume point, rebuild the graph from the first commit). `resume_sha`
/// has been through [`validated_resume`].
fn sync_onegraph_walk(store: &Store, root: &std::path::Path, resume_sha: Option<String>, ctx: &crate::nquad::ResolverContext, head_sha: &str) -> Outcome<OnegraphPhase> {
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

    let mut changed_statements = std::collections::HashSet::new();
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
        changed_statements = outcome.changed_statements;
    } else {
        println!("One graph: up to date.");
    }
    Ok(OnegraphPhase { changed_statements })
}

/// Type the one graph for discovery, then prove the store coherent — every
/// sync, or the sync aborts. Reads the commits graph, so it runs after the
/// git2 layer is loaded.
/// The base-layer fact count verify compares with the derived count. MINUS
/// anti-join (2026-08-26 rewrite; oracle in coherence_query_tests): one hash
/// anti-join on ?s instead of a correlated NOT EXISTS probe per triple (479k
/// on lUX). Equivalent because the right side binds exactly the shared ?s.
const BASE_COUNT_Q: &str = "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <https://repolex.ai/git-lex/LexHistoryGraph> { \
   ?s ?p ?o . \
   FILTER(?p != <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies>) \
   MINUS { ?s a <https://repolex.ai/ontology/git-lex/SpoEvent> } } }";

/// What verify reads from the history graph's events (#49).
#[derive(Debug, PartialEq)]
struct HistoryCounts {
    /// SpoEvents with more than one statement, more than one assert or
    /// retract, or both directions.
    integrity_bad: u64,
    /// Distinct commits that events name and the commits graph lacks.
    dangling: u64,
    /// Statements whose latest assert (by commit ordinal) is later than
    /// their latest retract: the facts the history derives as current.
    derived_live: u64,
}

/// Verify's integrity, dangling-commit and derived-count checks in one pass
/// over three predicates of the history graph and the commit ordinals.
///
/// Each count equals its SPARQL formulation (the oracles in
/// `derived_count_tests` and `coherence_query_tests`). `derived_live` is
/// exact for integrity-clean events, which is the only case verify reads it
/// in: an integrity failure aborts first.
fn history_counts(store: &Store) -> Result<HistoryCounts, String> {
    use oxigraph::model::{GraphNameRef, NamedNodeRef, NamedOrBlankNode, NamedOrBlankNodeRef, Term};
    use std::collections::{HashMap, HashSet};

    const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
    let lh = GraphNameRef::from(NamedNodeRef::new_unchecked(spo_events::lexhistory_graph_iri()));
    let cg = GraphNameRef::from(NamedNodeRef::new_unchecked(commits_graph_iri()));
    let reifies = NamedNodeRef::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
    let asserted_in = NamedNodeRef::new_unchecked(spo_events::ONEGRAPH_ASSERTED_IN);
    let retracted_in = NamedNodeRef::new_unchecked(spo_events::ONEGRAPH_RETRACTED_IN);
    let ordinal_p = NamedNodeRef::new_unchecked(SYNC_MARKER_PREDICATE);

    // Commit → its ordinal (the largest, if a commit somehow has two: the
    // SPARQL took MAX over every pairing). An ordinal that is not an
    // xsd:integer is kept as None: the commit is still present for the
    // dangling check, and the derived count refuses to guess its order.
    let mut ordinal: HashMap<Term, Option<i64>> = HashMap::new();
    for q in store.quads_for_pattern(None, Some(ordinal_p), None, Some(cg)) {
        let q = q.map_err(|e| e.to_string())?;
        let v = match &q.object {
            Term::Literal(lit) if lit.datatype().as_str() == XSD_INTEGER => lit.value().parse::<i64>().ok(),
            _ => None,
        };
        let slot = ordinal.entry(Term::from(q.subject)).or_insert(v);
        *slot = match (*slot, v) {
            (Some(a), Some(b)) => Some(a.max(b)),
            _ => None,
        };
    }
    let order_of = |c: &Term| -> Result<Option<i64>, String> {
        match ordinal.get(c) {
            None => Ok(None),
            Some(Some(o)) => Ok(Some(*o)),
            Some(None) => Err(format!("commit {c} has an ordinal that is not an xsd:integer")),
        }
    };

    // The three predicate scans are independent; each decodes a few hundred
    // thousand quads on a large soul (lUX: 390k events), so they run side by
    // side. Per scan: subject → (the object seen, how many objects).
    type Scan<V> = Result<HashMap<NamedOrBlankNode, (V, u32)>, String>;
    let scan_directions = |pred: NamedNodeRef<'_>| -> Scan<Term> {
        let mut out: HashMap<NamedOrBlankNode, (Term, u32)> = HashMap::new();
        for q in store.quads_for_pattern(None, Some(pred), None, Some(lh)) {
            let q = q.map_err(|e| e.to_string())?;
            let slot = out.entry(q.subject).or_insert((q.object, 0));
            slot.1 += 1;
        }
        Ok(out)
    };
    // Statements are triple terms; each distinct one gets a small number.
    let scan_statements = || -> Scan<u32> {
        let mut ids: HashMap<Term, u32> = HashMap::new();
        let mut out: HashMap<NamedOrBlankNode, (u32, u32)> = HashMap::new();
        for q in store.quads_for_pattern(None, Some(reifies), None, Some(lh)) {
            let q = q.map_err(|e| e.to_string())?;
            let next = ids.len() as u32;
            let id = *ids.entry(q.object).or_insert(next);
            let slot = out.entry(q.subject).or_insert((id, 0));
            slot.1 += 1;
        }
        Ok(out)
    };
    let (statements, asserted, retracted) = std::thread::scope(|sc| {
        let st = sc.spawn(scan_statements);
        let re = sc.spawn(|| scan_directions(retracted_in));
        let asr = scan_directions(asserted_in);
        (
            st.join().unwrap_or_else(|_| Err("statement scan panicked".into())),
            asr,
            re.join().unwrap_or_else(|_| Err("retraction scan panicked".into())),
        )
    });
    let (statements, asserted, retracted) = (statements?, asserted?, retracted?);

    // Integrity: distinct events with two statements, two asserts, two
    // retracts, or both directions.
    let mut bad: HashSet<&NamedOrBlankNode> = HashSet::new();
    bad.extend(statements.iter().filter(|(_, (_, n))| *n > 1).map(|(e, _)| e));
    bad.extend(asserted.iter().filter(|(e, (_, n))| *n > 1 || retracted.contains_key(*e)).map(|(e, _)| e));
    bad.extend(retracted.iter().filter(|(_, (_, n))| *n > 1).map(|(e, _)| e));
    let integrity_bad = bad.len() as u64;

    // Dangling: a named commit with no quad at all in the commits graph.
    let named: HashSet<&Term> = asserted.values().chain(retracted.values()).map(|(c, _)| c).collect();
    let mut dangling = 0u64;
    for c in named {
        if ordinal.contains_key(c) {
            continue;
        }
        let present = match c {
            Term::NamedNode(n) => store
                .quads_for_pattern(Some(NamedOrBlankNodeRef::from(n.as_ref())), None, None, Some(cg))
                .next()
                .is_some(),
            Term::BlankNode(b) => store
                .quads_for_pattern(Some(NamedOrBlankNodeRef::from(b.as_ref())), None, None, Some(cg))
                .next()
                .is_some(),
            _ => false, // a literal or triple term can be no commit's subject
        };
        if !present {
            dangling += 1;
        }
    }

    // Derived: per statement, the latest assert against the latest retract,
    // counting only events whose commit has an ordinal (the SPARQL joined on
    // it). Live when asserted and never retracted after.
    let mut latest: HashMap<u32, (Option<i64>, Option<i64>)> = HashMap::new();
    for (event, (stmt, _)) in &statements {
        if let Some((c, _)) = asserted.get(event)
            && let Some(o) = order_of(c)?
        {
            let slot = &mut latest.entry(*stmt).or_default().0;
            *slot = Some(slot.map_or(o, |m| m.max(o)));
        }
        if let Some((c, _)) = retracted.get(event)
            && let Some(o) = order_of(c)?
        {
            let slot = &mut latest.entry(*stmt).or_default().1;
            *slot = Some(slot.map_or(o, |m| m.max(o)));
        }
    }
    let derived_live = latest
        .values()
        .filter(|(a, r)| match (a, r) {
            (Some(_), None) => true,
            (Some(a), Some(r)) => r < a,
            _ => false,
        })
        .count() as u64;

    Ok(HistoryCounts { integrity_bad, dangling, derived_live })
}

/// What to type when the end-of-sync check finds a broken store: the same
/// steps as "Rebuilding" in docs/using/history.md.
const REBUILD_HINT: &str = "To rebuild the store from your git history: run `gitlexd stop`, delete .lex/_ignore/oxigraph, then run `git lex sync`.";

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
/// in the unnamed graph, which holds nothing else (subtexture/docs/stack,
/// named graph descriptions, goodlux 2026-11-19). The description's subject
/// is the graph's name. Its class says what the graph is; the store does no
/// inference, so the parent class is stated too. A query with no GRAPH sees
/// the graphs typed `git-lex:CurrentGraph`, and a query inside one typed
/// `git-lex:OntologyGraph` is never rewritten (`crate::public_query`).
///
/// Written whole each time from the graphs the store holds, so a graph that
/// is gone leaves no description behind.
fn describe_graphs(store: &Store) -> Result<(), String> {
    use oxigraph::model::{GraphNameRef, NamedOrBlankNode};
    const GL: &str = "https://repolex.ai/ontology/git-lex/";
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
    let now_copy = default_graph_statement(store, NOW_COPY_PREDICATE);
    store.clear_graph(GraphNameRef::DefaultGraph).map_err(|e| format!("cannot clear the graph descriptions: {e}"))?;
    store
        .load_from_reader(RdfFormat::NQuads, Cursor::new(nq.as_bytes()))
        .map_err(|e| format!("the graph descriptions failed to load: {e}"))?;
    if let Some(sha) = synced_to {
        write_synced_to(store, &sha)?;
    }
    if let Some(mark) = now_copy {
        write_default_graph_statement(store, NOW_COPY_PREDICATE, &mark)?;
    }
    Ok(())
}

/// `scope`: None proves the whole store (a full rebuild); Some proves just
/// these statements (an append: what its walk asserted or retracted).
fn verify_onegraph(store: &Store, scope: Option<&std::collections::HashSet<String>>) -> Outcome {
    describe_graphs(store).map_err(|e| Failure::new(format!("ERROR: {e}")))?;

    if let Some(statements) = scope {
        let checks = match statement_checks(store, statements) {
            Ok(c) => c,
            Err(e) => {
                return Err(Failure::new(format!("ERROR: the store check at the end of sync could not run ({e}), so this sync is not trusted. Run `git lex sync` again. If it fails the same way: {REBUILD_HINT}")));
            }
        };
        if checks.integrity_bad > 0 {
            return Err(Failure::new(format!(
                "ERROR: the store's history is damaged: {} history record(s) for the facts this save changed do not name exactly one fact, or do not say whether it was added or removed. This comes from a bug in git-lex, not from your files. {REBUILD_HINT}",
                checks.integrity_bad
            )));
        }
        if checks.dangling > 0 {
            return Err(Failure::new(format!("ERROR: the store's history names {} commit(s) that are missing from its list of commits. This comes from a bug in git-lex, not from your files. {REBUILD_HINT}", checks.dangling)));
        }
        if checks.mismatched > 0 {
            return Err(Failure::new(format!("ERROR: {} of the {} fact(s) this save changed are stored as current when their history says they are not, or the other way round. This comes from a bug in git-lex, not from your files. {REBUILD_HINT}", checks.mismatched, statements.len())));
        }
        return Ok(());
    }

    let count_q = |q: &str| -> Option<u64> {
        match crate::eval_query(store, q) {
            Ok(oxigraph::sparql::QueryResults::Solutions(mut sols)) => sols
                .next()
                .and_then(|r| r.ok())
                .and_then(|r| r.get("n").map(|t| t.to_string()))
                .and_then(|v| v.split('"').nth(1).and_then(|x| x.parse().ok())),
            _ => None,
        }
    };
    // Three of the four checks come from ONE pass over the history graph's
    // event predicates (#49): structural integrity, dangling commits and the
    // derived fact count. Same checks, same answers as the SPARQL they
    // replace (kept in the tests as oracles); on lUX the three queries took
    // about 8 s of every sync. The check failing to RUN is itself a failure:
    // an unverified graph must not report a successful sync. The fourth
    // check, the base-fact count (a SPARQL anti-join), runs alongside it.
    let (counts, base_count) = std::thread::scope(|sc| {
        let pass = sc.spawn(|| history_counts(store));
        let base = count_q(&crate::git::scoped(BASE_COUNT_Q));
        (pass.join().unwrap_or_else(|_| Err("the one-pass check panicked".into())), base)
    });
    let counts = match counts {
        Ok(c) => c,
        Err(e) => {
            return Err(Failure::new(format!("ERROR: the store check at the end of sync could not run ({e}), so this sync is not trusted. Run `git lex sync` again. If it fails the same way: {REBUILD_HINT}")));
        }
    };
    // Structural integrity (runs EVERY build): each SpoEvent has exactly one
    // statement (rdf:reifies) and exactly one direction. A violation means a
    // 16-hex id collision or an emitter bug — LOUD, never silently deduped.
    if counts.integrity_bad > 0 {
        return Err(Failure::new(format!(
            "ERROR: the store's history is damaged: {} history record(s) do not name exactly one fact, or do not say whether it was added or removed. This comes from a bug in git-lex, not from your files. {REBUILD_HINT}",
            counts.integrity_bad
        )));
    }
    // ── Commit joins + state-parity (moved here from the `git lex verify`
    // command, since removed — goodlux-ruled 2026-07-29: every sync proves the
    // store coherent or aborts; the strongest corruption detector runs on
    // every build).
    let dangling = Some(counts.dangling);
    let derived_count = Some(counts.derived_live);
    match (dangling, base_count, derived_count) {
        (Some(0), Some(b), Some(d)) if b == d => {}
        (None, _, _) | (_, None, _) | (_, _, None) => {
            return Err(Failure::new(format!("ERROR: the store check at the end of sync could not run, so this sync is not trusted. Run `git lex sync` again. If it fails the same way: {REBUILD_HINT}")));
        }
        (Some(dg), _, _) if dg > 0 => {
            return Err(Failure::new(format!("ERROR: the store's history names {dg} commit(s) that are missing from its list of commits. This comes from a bug in git-lex, not from your files. {REBUILD_HINT}")));
        }
        (_, Some(b), Some(d)) => {
            return Err(Failure::new(format!("ERROR: the store's current facts ({b}) do not match what replaying its history gives ({d}). This comes from a bug in git-lex, not from your files. {REBUILD_HINT}")));
        }
    }
    Ok(())
}

/// What the store check finds for a set of statements (#49).
#[derive(Debug, Default, PartialEq)]
struct StatementChecks {
    /// Events for these statements with more than one statement, more than
    /// one assert or retract, or both directions.
    integrity_bad: u64,
    /// Distinct commits those events name that the commits graph lacks.
    dangling: u64,
    /// Statements whose presence as a plain triple in the history graph
    /// (the current state) differs from what their events derive: current
    /// exactly when the latest assert, by commit ordinal, is later than the
    /// latest retract.
    mismatched: u64,
}

/// The whole-store checks of [`history_counts`] and the base-fact count,
/// restricted to `statements` (N-Quads lines of plain triples in the
/// history graph). Every lookup is by a known term, so the cost follows the
/// number of statements a save changed, not the size of the history: on
/// lUX the whole-store form took about 4.8 s of every save (goodlux,
/// 2026-10-04: check what the save changed; a full rebuild checks it all).
fn statement_checks(store: &Store, statements: &std::collections::HashSet<String>) -> Result<StatementChecks, String> {
    use oxigraph::io::RdfParser;
    use oxigraph::model::{GraphNameRef, NamedNodeRef, NamedOrBlankNodeRef, Term, Triple};
    use std::collections::HashSet;

    const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
    let lh = GraphNameRef::from(NamedNodeRef::new_unchecked(spo_events::lexhistory_graph_iri()));
    let cg = GraphNameRef::from(NamedNodeRef::new_unchecked(commits_graph_iri()));
    let reifies = NamedNodeRef::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
    let asserted_in = NamedNodeRef::new_unchecked(spo_events::ONEGRAPH_ASSERTED_IN);
    let retracted_in = NamedNodeRef::new_unchecked(spo_events::ONEGRAPH_RETRACTED_IN);
    let ordinal_p = NamedNodeRef::new_unchecked(SYNC_MARKER_PREDICATE);

    let mut text = String::new();
    for line in statements {
        text.push_str(line.trim_end());
        text.push('\n');
    }
    let mut out = StatementChecks::default();
    let mut dangling: HashSet<Term> = HashSet::new();
    for q in RdfParser::from_format(RdfFormat::NQuads).for_reader(Cursor::new(text.as_bytes())) {
        let q = q.map_err(|e| e.to_string())?;
        let triple = Triple::new(q.subject, q.predicate, q.object);
        let term = Term::from(triple.clone());
        let mut latest_assert: Option<i64> = None;
        let mut latest_retract: Option<i64> = None;
        for ev in store.quads_for_pattern(None, Some(reifies), Some(term.as_ref()), Some(lh)) {
            let ev = ev.map_err(|e| e.to_string())?;
            let e = NamedOrBlankNodeRef::from(&ev.subject);
            let count = |p: NamedNodeRef<'_>| -> Result<Vec<Term>, String> {
                store
                    .quads_for_pattern(Some(e), Some(p), None, Some(lh))
                    .map(|q| q.map(|q| q.object).map_err(|e| e.to_string()))
                    .collect()
            };
            let statements_of = count(reifies)?;
            let asserts = count(asserted_in)?;
            let retracts = count(retracted_in)?;
            if statements_of.len() > 1 || asserts.len() > 1 || retracts.len() > 1 || (!asserts.is_empty() && !retracts.is_empty()) {
                out.integrity_bad += 1;
                continue;
            }
            for (commits, latest) in [(&asserts, &mut latest_assert), (&retracts, &mut latest_retract)] {
                for c in commits {
                    let Term::NamedNode(cn) = c else {
                        dangling.insert(c.clone());
                        continue;
                    };
                    let mut ord: Option<Option<i64>> = None;
                    for oq in store.quads_for_pattern(Some(cn.as_ref().into()), Some(ordinal_p), None, Some(cg)) {
                        let v = match oq.map_err(|e| e.to_string())?.object {
                            Term::Literal(lit) if lit.datatype().as_str() == XSD_INTEGER => lit.value().parse::<i64>().ok(),
                            _ => None,
                        };
                        ord = Some(match (ord, v) {
                            (None, v) => v,
                            (Some(Some(a)), Some(b)) => Some(a.max(b)),
                            _ => None,
                        });
                    }
                    match ord {
                        Some(Some(o)) => *latest = Some(latest.map_or(o, |l| l.max(o))),
                        Some(None) => return Err(format!("commit {c} has an ordinal that is not an xsd:integer")),
                        None => {
                            let present = store
                                .quads_for_pattern(Some(cn.as_ref().into()), None, None, Some(cg))
                                .next()
                                .is_some();
                            if !present {
                                dangling.insert(c.clone());
                            }
                        }
                    }
                }
            }
        }
        let live = match (latest_assert, latest_retract) {
            (Some(a), Some(r)) => r < a,
            (Some(_), None) => true,
            _ => false,
        };
        let stored = store.contains(oxigraph::model::QuadRef::new(
            triple.subject.as_ref(),
            triple.predicate.as_ref(),
            triple.object.as_ref(),
            lh,
        )).map_err(|e| e.to_string())?;
        if live != stored {
            out.mismatched += 1;
        }
    }
    out.dangling = dangling.len() as u64;
    Ok(out)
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
/// after it. DEV-ONLY: a stopgap so the ~10 squad repos that predate the
/// v1 data rules can exclude their pre-spec development history from the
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
/// `--after 2026-05-29` run at 17:00 skips that day's morning commits and
/// the horizon moved with the clock (#24). The midnight is spelled out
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
    //! Error paths that used to end the process (#33), now returned.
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
    /// the early one. With a bare date it was the early one only when the
    /// test ran before 00:30.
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

#[cfg(test)]
mod derived_count_tests {
    use super::*;
    use oxigraph::store::Store;

    /// The formulation `DERIVED_COUNT_Q` replaced (2026-08-23). Kept HERE, in
    /// the tests only, as the ORACLE: every fixture asserts new == old, so the
    /// rewrite is proved equivalent rather than pinned to a number someone
    /// later "fixes" to match a regression.
    const OLD_DERIVED_COUNT_Q: &str = "\
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
PREFIX gl: <https://repolex.ai/ontology/git-lex/> \
PREFIX g2: <https://repolex.ai/ontology/git-lex/git2/> \
SELECT (COUNT(DISTINCT ?tt) AS ?n) WHERE { \
  GRAPH <https://repolex.ai/git-lex/LexHistoryGraph> { ?a rdf:reifies ?tt ; gl:assertedIn ?ca } \
  GRAPH <https://repolex.ai/git-lex/NamedGraph/commits> { ?ca g2:ordinalDerived ?oa } \
  FILTER NOT EXISTS { \
    GRAPH <https://repolex.ai/git-lex/LexHistoryGraph> { ?r rdf:reifies ?tt ; gl:retractedIn ?cr } \
    GRAPH <https://repolex.ai/git-lex/NamedGraph/commits> { ?cr g2:ordinalDerived ?or } \
    FILTER(?or >= ?oa) } }";

    fn count(store: &Store, q: &str) -> u64 {
        match crate::eval_query(store, q) {
            Ok(oxigraph::sparql::QueryResults::Solutions(mut sols)) => sols
                .next()
                .and_then(|r| r.ok())
                .and_then(|r| r.get("n").map(|t| t.to_string()))
                .and_then(|v| v.split('"').nth(1).and_then(|x| x.parse().ok()))
                .expect("count query returned no usable row"),
            other => panic!("count query failed: {:?}", other.is_ok()),
        }
    }

    /// Build a store from a list of `(statement_id, direction, commit_ordinal)`
    /// events. Each statement is a distinct reified triple; each ordinal is a
    /// distinct commit in the commits graph. `dir` is "a" (assert) or "r".
    fn store_with(events: &[(&str, &str, i64)]) -> Store {
        let store = Store::new().unwrap();
        let lh = "https://repolex.ai/git-lex/LexHistoryGraph";
        let cg = "https://repolex.ai/git-lex/NamedGraph/commits";
        let mut nq = String::new();
        let mut ordinals: Vec<i64> = events.iter().map(|(_, _, o)| *o).collect();
        ordinals.sort_unstable();
        ordinals.dedup();
        for o in &ordinals {
            nq.push_str(&format!(
                "<https://ex/c{o}> <https://repolex.ai/ontology/git-lex/git2/ordinalDerived> \
                 \"{o}\"^^<http://www.w3.org/2001/XMLSchema#integer> <{cg}> .\n"
            ));
        }
        for (i, (stmt, dir, ord)) in events.iter().enumerate() {
            let pred = if *dir == "a" { "assertedIn" } else { "retractedIn" };
            // One event node per event; all events for a statement reify the
            // SAME triple term, which is what makes them the same statement.
            nq.push_str(&format!(
                "<https://ex/e{i}> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> \
                 <<( <https://ex/s{stmt}> <https://ex/p> \"v{stmt}\" )>> <{lh}> .\n\
                 <https://ex/e{i}> <https://repolex.ai/ontology/git-lex/{pred}> \
                 <https://ex/c{ord}> <{lh}> .\n"
            ));
        }
        store
            .load_from_reader(RdfFormat::NQuads, Cursor::new(nq.as_bytes()))
            .expect("fixture n-quads failed to load");
        store
    }

    fn assert_agree(events: &[(&str, &str, i64)], expected_live: u64) {
        let store = store_with(events);
        let new = count(&store, DERIVED_COUNT_Q);
        let old = count(&store, OLD_DERIVED_COUNT_Q);
        assert_eq!(new, old, "rewrite disagrees with the oracle on {events:?}");
        assert_eq!(new, expected_live, "wrong live count for {events:?}");
        let pass = history_counts(&store).expect("one-pass counts failed");
        assert_eq!(pass.derived_live, new, "one-pass derived count disagrees with the oracle on {events:?}");
    }

    #[test]
    fn asserted_never_retracted_is_live() {
        assert_agree(&[("1", "a", 1), ("2", "a", 2)], 2);
    }

    #[test]
    fn retracted_after_assert_is_dead() {
        assert_agree(&[("1", "a", 1), ("1", "r", 2)], 0);
    }

    /// THE BOUNDARY: asserted and retracted in the SAME commit. The old form
    /// kills it via `?or >= ?oa`; the new form via `maxR < maxA` being false
    /// on equality. Both say dead — this is the case a careless rewrite to
    /// `>` / `<=` would silently flip.
    #[test]
    fn assert_and_retract_in_same_commit_is_dead() {
        assert_agree(&[("1", "a", 5), ("1", "r", 5)], 0);
    }

    #[test]
    fn re_asserted_after_retract_is_live_again() {
        assert_agree(&[("1", "a", 1), ("1", "r", 2), ("1", "a", 3)], 1);
    }

    /// Retract lands BETWEEN two asserts: latest assert (5) beats latest
    /// retract (3), so live. The old form finds the assert at 5 has nothing
    /// at-or-after it; the new form compares 5 > 3.
    #[test]
    fn interleaved_events_follow_the_latest() {
        assert_agree(&[("1", "a", 1), ("1", "r", 3), ("1", "a", 5)], 1);
    }

    /// Same shape, but the last event is the retraction — dead both ways.
    #[test]
    fn interleaved_ending_in_retract_is_dead() {
        assert_agree(&[("1", "a", 1), ("1", "a", 3), ("1", "r", 5)], 0);
    }

    #[test]
    fn mixed_population_counts_only_the_live() {
        assert_agree(
            &[
                ("1", "a", 1),                              // live
                ("2", "a", 1), ("2", "r", 2),               // dead
                ("3", "a", 1), ("3", "r", 2), ("3", "a", 4), // live again
                ("4", "a", 7), ("4", "r", 7),               // dead, same commit
            ],
            2,
        );
    }

    #[test]
    fn empty_graph_counts_zero() {
        assert_agree(&[], 0);
    }

    /// A retraction with no assertion anywhere is not a live fact — neither
    /// form is driven by retractions, so both ignore it.
    #[test]
    fn retract_without_assert_is_not_live() {
        assert_agree(&[("1", "r", 2)], 0);
    }
}

#[cfg(test)]
mod coherence_query_tests {
    use oxigraph::io::RdfFormat;
    use oxigraph::store::Store;
    use std::io::Cursor;

    const LH: &str = "https://repolex.ai/git-lex/LexHistoryGraph";
    const CG: &str = "https://repolex.ai/git-lex/NamedGraph/commits";
    const GL: &str = "https://repolex.ai/ontology/git-lex/";
    const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

    /// The three formulations replaced 2026-08-26, kept as ORACLES —
    /// every fixture asserts new == old (same discipline as
    /// derived_count_tests; the rewrite is proved, not pinned to numbers).
    fn old_dangling() -> String {
        format!(
            "SELECT (COUNT(DISTINCT ?c) AS ?n) WHERE {{ GRAPH <{LH}> {{ \
               {{ ?e <{GL}assertedIn> ?c }} UNION {{ ?e <{GL}retractedIn> ?c }} }} \
               FILTER NOT EXISTS {{ GRAPH <{CG}> {{ ?c ?p ?o }} }} }}"
        )
    }
    fn new_dangling() -> String {
        format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ \
               {{ SELECT DISTINCT ?c WHERE {{ GRAPH <{LH}> {{ \
                    {{ ?e <{GL}assertedIn> ?c }} UNION {{ ?e <{GL}retractedIn> ?c }} }} }} }} \
               FILTER NOT EXISTS {{ GRAPH <{CG}> {{ ?c ?p ?o }} }} }}"
        )
    }
    fn old_base() -> String {
        format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{LH}> {{ ?s ?p ?o . \
               FILTER NOT EXISTS {{ ?s a <{GL}SpoEvent> }} \
               FILTER(?p != <{RDF}reifies>) }} }}"
        )
    }
    fn new_base() -> String {
        format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{LH}> {{ ?s ?p ?o . \
               FILTER(?p != <{RDF}reifies>) \
               MINUS {{ ?s a <{GL}SpoEvent> }} }} }}"
        )
    }
    fn old_integrity() -> String {
        format!(
            "SELECT (COUNT(DISTINCT ?e) AS ?bad) WHERE {{ GRAPH <{LH}> {{ \
               {{ ?e <{GL}assertedIn> ?a ; <{GL}retractedIn> ?r }} UNION \
               {{ ?e <{RDF}reifies> ?t1 , ?t2 . FILTER(?t1 != ?t2) }} UNION \
               {{ ?e <{GL}assertedIn> ?c1 , ?c2 . FILTER(?c1 != ?c2) }} UNION \
               {{ ?e <{GL}retractedIn> ?d1 , ?d2 . FILTER(?d1 != ?d2) }} }} }}"
        )
    }
    fn new_integrity() -> String {
        format!(
            "SELECT (COUNT(DISTINCT ?e) AS ?bad) WHERE {{ \
               {{ GRAPH <{LH}> {{ ?e <{GL}assertedIn> ?a ; <{GL}retractedIn> ?r }} }} UNION \
               {{ SELECT ?e WHERE {{ GRAPH <{LH}> {{ ?e <{RDF}reifies> ?t }} }} GROUP BY ?e HAVING(COUNT(?t) > 1) }} UNION \
               {{ SELECT ?e WHERE {{ GRAPH <{LH}> {{ ?e <{GL}assertedIn> ?c }} }} GROUP BY ?e HAVING(COUNT(?c) > 1) }} UNION \
               {{ SELECT ?e WHERE {{ GRAPH <{LH}> {{ ?e <{GL}retractedIn> ?d }} }} GROUP BY ?e HAVING(COUNT(?d) > 1) }} }}"
        )
    }

    fn store_from(nq: &str) -> Store {
        let store = Store::new().unwrap();
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(nq.as_bytes())).unwrap();
        store
    }

    fn n(store: &Store, q: &str) -> u64 {
        match crate::eval_query(store, q) {
            Ok(oxigraph::sparql::QueryResults::Solutions(mut sols)) => sols
                .next().and_then(|r| r.ok())
                .and_then(|r| r.iter().next().map(|(_, t)| t.to_string()))
                .and_then(|v| v.split('"').nth(1).and_then(|x| x.parse().ok()))
                .expect("no count row"),
            _ => panic!("query failed"),
        }
    }

    fn agree(store: &Store, old: &str, new: &str, expected: u64, what: &str) {
        let o = n(store, old);
        let nw = n(store, new);
        assert_eq!(nw, o, "{what}: rewrite disagrees with oracle");
        assert_eq!(nw, expected, "{what}: wrong count");
        // Verify reads integrity and dangling from the one-pass counts (#49).
        let pass = super::history_counts(store).expect("one-pass counts failed");
        if what.starts_with("dangling") {
            assert_eq!(pass.dangling, nw, "{what}: one-pass count disagrees with oracle");
        }
        if what.starts_with("integrity") {
            assert_eq!(pass.integrity_bad, nw, "{what}: one-pass count disagrees with oracle");
        }
    }

    /// Random histories, checked against the SPARQL oracles: integrity on
    /// every population, dangling and the derived count on clean ones (the
    /// only case verify reads them in — an integrity failure aborts first).
    /// The scoped store check (#49) against the whole-store one, on random
    /// histories: the same integrity verdict on damaged ones; on clean ones
    /// the same dangling count, and a base layer built from the events
    /// passes both, while each statement flipped (current when it should not
    /// be, or missing when it should be there) is caught exactly once.
    #[test]
    fn scoped_check_agrees_with_whole_store_on_random_histories() {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |m: u64| -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        let int = "^^<http://www.w3.org/2001/XMLSchema#integer>";
        for round in 0..400 {
            let dirty = round % 4 == 0;
            let commits = 1 + next(6);
            let mut nq = String::new();
            let mut ord: Vec<Option<u64>> = Vec::new();
            for c in 0..commits {
                if next(12) == 0 {
                    ord.push(None); // missing from the commits graph
                } else {
                    let o = 1 + next(5);
                    ord.push(Some(o));
                    nq.push_str(&format!("<https://ex/c{c}> <{GL}git2/ordinalDerived> \"{o}\"{int} <{CG}> .\n"));
                }
            }
            let mut latest: std::collections::HashMap<u64, (Option<u64>, Option<u64>)> = Default::default();
            for e in 0..next(14) {
                let stmt = next(5);
                nq.push_str(&format!("<https://ex/e{e}> <{RDF}type> <{GL}SpoEvent> <{LH}> .\n"));
                nq.push_str(&format!(
                    "<https://ex/e{e}> <{RDF}reifies> <<( <https://ex/s{stmt}> <https://ex/p> \"v{stmt}\" )>> <{LH}> .\n"
                ));
                let c = next(commits);
                let assert = next(2) == 0;
                let dir = if assert { "assertedIn" } else { "retractedIn" };
                nq.push_str(&format!("<https://ex/e{e}> <{GL}{dir}> <https://ex/c{c}> <{LH}> .\n"));
                let slot = latest.entry(stmt).or_default();
                if let Some(o) = ord[c as usize] {
                    let side = if assert { &mut slot.0 } else { &mut slot.1 };
                    *side = Some(side.map_or(o, |x| x.max(o)));
                }
                if dirty && next(3) == 0 {
                    nq.push_str(&match next(3) {
                        0 => format!("<https://ex/e{e}> <{RDF}reifies> <<( <https://ex/s{}> <https://ex/p> \"v{}\" )>> <{LH}> .\n", (stmt + 1) % 5, (stmt + 1) % 5),
                        1 => format!("<https://ex/e{e}> <{GL}assertedIn> <https://ex/c{}> <{LH}> .\n", next(commits)),
                        _ => format!("<https://ex/e{e}> <{GL}retractedIn> <https://ex/c{}> <{LH}> .\n", next(commits)),
                    });
                }
            }
            // The base layer as the walk would leave it, then some flips.
            let mut flips = 0u64;
            let mut scope = std::collections::HashSet::new();
            for stmt in 0..5u64 {
                let line = format!("<https://ex/s{stmt}> <https://ex/p> \"v{stmt}\" <{LH}> .");
                let live = match latest.get(&stmt) {
                    Some((Some(a), Some(r))) => r < a,
                    Some((Some(_), None)) => true,
                    _ => false,
                };
                let flip = next(5) == 0;
                if live != flip {
                    nq.push_str(&line);
                    nq.push('\n');
                }
                if flip {
                    flips += 1;
                }
                scope.insert(line);
            }
            let store = store_from(&nq);
            let whole = super::history_counts(&store).expect("whole-store counts");
            let scoped = super::statement_checks(&store, &scope).expect("scoped checks");
            assert_eq!(scoped.integrity_bad > 0, whole.integrity_bad > 0, "integrity, round {round}:\n{nq}");
            if whole.integrity_bad > 0 {
                continue;
            }
            assert_eq!(scoped.dangling, whole.dangling, "dangling, round {round}:\n{nq}");
            if whole.dangling > 0 {
                continue;
            }
            assert_eq!(scoped.mismatched, flips, "mismatched, round {round}:\n{nq}");
            if flips == 0 {
                assert_eq!(whole.derived_live, n(&store, super::BASE_COUNT_Q), "whole-store parity, round {round}:\n{nq}");
            }
        }
    }

    /// An append's check reads only what it is given: damage elsewhere in
    /// the history is the full rebuild's to find.
    #[test]
    fn scoped_check_reads_only_its_statements() {
        let int = "^^<http://www.w3.org/2001/XMLSchema#integer>";
        let nq = format!(
            "<https://ex/c1> <{GL}git2/ordinalDerived> \"1\"{int} <{CG}> .\n\
             <https://ex/e1> <{RDF}reifies> <<( <https://ex/a> <https://ex/p> \"1\" )>> <{LH}> .\n\
             <https://ex/e1> <{GL}assertedIn> <https://ex/c1> <{LH}> .\n\
             <https://ex/a> <https://ex/p> \"1\" <{LH}> .\n\
             <https://ex/e2> <{RDF}reifies> <<( <https://ex/b> <https://ex/p> \"2\" )>> <{LH}> .\n\
             <https://ex/e2> <{GL}assertedIn> <https://ex/gone> <{LH}> .\n"
        );
        let store = store_from(&nq);
        let a: std::collections::HashSet<String> =
            [format!("<https://ex/a> <https://ex/p> \"1\" <{LH}> .")].into_iter().collect();
        assert_eq!(super::statement_checks(&store, &a).unwrap(), super::StatementChecks::default());
        let b: std::collections::HashSet<String> =
            [format!("<https://ex/b> <https://ex/p> \"2\" <{LH}> .")].into_iter().collect();
        let found = super::statement_checks(&store, &b).unwrap();
        assert_eq!((found.dangling, found.mismatched), (1, 0));
    }

    #[test]
    fn one_pass_counts_agree_with_sparql_on_random_histories() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |m: u64| -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        for round in 0..300 {
            let dirty = round % 3 == 0;
            let commits = 1 + next(6);
            let mut nq = String::new();
            // Most commits carry an ordinal; some carry only a summary (in the
            // graph, no ordinal); a few are missing from the commits graph.
            for c in 0..commits {
                match next(10) {
                    0 => {}
                    1 => nq.push_str(&format!("<https://ex/c{c}> <{GL}git2/summary> \"s\" <{CG}> .\n")),
                    _ => nq.push_str(&format!(
                        "<https://ex/c{c}> <{GL}git2/ordinalDerived> \"{}\"^^<http://www.w3.org/2001/XMLSchema#integer> <{CG}> .\n",
                        1 + next(5)
                    )),
                }
            }
            for e in 0..next(12) {
                let stmt = next(4);
                nq.push_str(&format!(
                    "<https://ex/e{e}> <{RDF}reifies> <<( <https://ex/s{stmt}> <https://ex/p> \"v{stmt}\" )>> <{LH}> .\n"
                ));
                let dir = if next(2) == 0 { "assertedIn" } else { "retractedIn" };
                nq.push_str(&format!("<https://ex/e{e}> <{GL}{dir}> <https://ex/c{}> <{LH}> .\n", next(commits + 1)));
                if dirty && next(4) == 0 {
                    let extra = match next(3) {
                        0 => format!("<https://ex/e{e}> <{RDF}reifies> <<( <https://ex/x{e}> <https://ex/p> \"w\" )>> <{LH}> .\n"),
                        1 => format!("<https://ex/e{e}> <{GL}assertedIn> <https://ex/c{}> <{LH}> .\n", next(commits + 1)),
                        _ => format!("<https://ex/e{e}> <{GL}retractedIn> <https://ex/c{}> <{LH}> .\n", next(commits + 1)),
                    };
                    nq.push_str(&extra);
                }
            }
            let store = store_from(&nq);
            let pass = super::history_counts(&store).expect("one-pass counts failed");
            assert_eq!(pass.integrity_bad, n(&store, &new_integrity()), "integrity, round {round}:\n{nq}");
            if pass.integrity_bad == 0 {
                assert_eq!(pass.dangling, n(&store, &new_dangling()), "dangling, round {round}:\n{nq}");
                assert_eq!(pass.derived_live, n(&store, super::DERIVED_COUNT_Q), "derived, round {round}:\n{nq}");
            }
        }
    }

    #[test]
    fn dangling_counts_only_commitless_commits() {
        let nq = format!(
            "<https://ex/e1> <{GL}assertedIn> <https://ex/c1> <{LH}> .\n\
             <https://ex/e2> <{GL}retractedIn> <https://ex/cX> <{LH}> .\n\
             <https://ex/e3> <{GL}assertedIn> <https://ex/cX> <{LH}> .\n\
             <https://ex/c1> <{GL}git2/ordinalDerived> \"1\" <{CG}> .\n"
        );
        let s = store_from(&nq);
        // cX referenced twice but counted ONCE; c1 present in commits → 0.
        agree(&s, &old_dangling(), &new_dangling(), 1, "dangling");
    }

    #[test]
    fn dangling_zero_when_all_commits_known() {
        let nq = format!(
            "<https://ex/e1> <{GL}assertedIn> <https://ex/c1> <{LH}> .\n\
             <https://ex/c1> <{GL}git2/ordinalDerived> \"1\" <{CG}> .\n"
        );
        agree(&store_from(&nq), &old_dangling(), &new_dangling(), 0, "dangling-clean");
    }

    #[test]
    fn base_count_excludes_event_triples_and_reifies() {
        let nq = format!(
            "<https://ex/doc> <https://ex/p> \"base fact\" <{LH}> .\n\
             <https://ex/doc> <https://ex/q> \"another\" <{LH}> .\n\
             <https://ex/e1> <{RDF}type> <{GL}SpoEvent> <{LH}> .\n\
             <https://ex/e1> <{GL}assertedIn> <https://ex/c1> <{LH}> .\n\
             <https://ex/e1> <{RDF}reifies> <<( <https://ex/doc> <https://ex/p> \"base fact\" )>> <{LH}> .\n"
        );
        // Only the two base facts count: event's own triples excluded by
        // subject, reifies excluded by predicate.
        agree(&store_from(&nq), &old_base(), &new_base(), 2, "base_count");
    }

    #[test]
    fn integrity_arms_agree_and_dedup_the_violator() {
        let nq = format!(
            // eBoth: both directions (arm 1) AND two asserts (arm 3) — ONE event.
            "<https://ex/eBoth> <{GL}assertedIn> <https://ex/c1> <{LH}> .\n\
             <https://ex/eBoth> <{GL}assertedIn> <https://ex/c2> <{LH}> .\n\
             <https://ex/eBoth> <{GL}retractedIn> <https://ex/c1> <{LH}> .\n\
             # eTwoReify: two different statements (arm 2).\n\
             <https://ex/eTwoReify> <{RDF}reifies> <<( <https://ex/s1> <https://ex/p> \"a\" )>> <{LH}> .\n\
             <https://ex/eTwoReify> <{RDF}reifies> <<( <https://ex/s2> <https://ex/p> \"b\" )>> <{LH}> .\n\
             # eClean: one statement, one direction.\n\
             <https://ex/eClean> <{RDF}reifies> <<( <https://ex/s3> <https://ex/p> \"c\" )>> <{LH}> .\n\
             <https://ex/eClean> <{GL}assertedIn> <https://ex/c1> <{LH}> .\n"
        );
        // Two distinct violators; the double-violator counts once.
        agree(&store_from(&nq), &old_integrity(), &new_integrity(), 2, "integrity");
    }

    #[test]
    fn integrity_zero_on_clean_events() {
        let nq = format!(
            "<https://ex/e1> <{RDF}reifies> <<( <https://ex/s1> <https://ex/p> \"a\" )>> <{LH}> .\n\
             <https://ex/e1> <{GL}assertedIn> <https://ex/c1> <{LH}> .\n\
             <https://ex/e2> <{RDF}reifies> <<( <https://ex/s1> <https://ex/p> \"a\" )>> <{LH}> .\n\
             <https://ex/e2> <{GL}retractedIn> <https://ex/c2> <{LH}> .\n"
        );
        agree(&store_from(&nq), &old_integrity(), &new_integrity(), 0, "integrity-clean");
    }
}

/// A full rebuild writes the git2 layer and the now view in batches (#15).
/// The batches must not change what is stored, and a load that stops early
/// must leave a store that no reader takes for a synced one.
#[cfg(test)]
mod batched_rebuild_tests {
    use super::*;
    use crate::git2_nquads::NqSink;

    const CG: &str = "https://repolex.ai/git-lex/NamedGraph/commits";
    const FT: &str = "https://repolex.ai/git-lex/NamedGraph/filetree/abc";
    const LH: &str = "https://repolex.ai/git-lex/LexHistoryGraph";
    const G2: &str = "https://repolex.ai/ontology/git-lex/git2/";
    const GL: &str = "https://repolex.ai/ontology/git-lex/";
    const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";

    /// A small git2 layer in the producer's own order: per commit, facts
    /// with the ordinal in the middle; then the file tree, whose
    /// commit → file links land back in the commits graph.
    fn git2_layer() -> String {
        let mut nq = String::new();
        for (n, sha) in ["aaa", "bbb", "ccc"].iter().enumerate() {
            let c = format!("<https://repolex.ai/git-lex/git2/Commit/{sha}>");
            nq.push_str(&format!("{c} <{RDF}type> <{G2}Commit> <{CG}> .\n"));
            nq.push_str(&format!("{c} <{G2}id> \"{sha}\" <{CG}> .\n"));
            nq.push_str(&format!("{c} <{G2}ordinalDerived> \"{}\"^^<{XSD_INT}> <{CG}> .\n", n + 1));
            nq.push_str(&format!("{c} <{G2}summary> \"a | b <{G2}ordinalDerived> c\" <{CG}> .\n"));
        }
        for path in ["x.md", "y.md"] {
            let e = format!("<https://repolex.ai/git-lex/git2/IndexEntry/{path}>");
            nq.push_str(&format!("{e} <{RDF}type> <{G2}IndexEntry> <{FT}> .\n"));
            nq.push_str(&format!("{e} <{G2}path> \"{path}\" <{FT}> .\n"));
            nq.push_str(&format!("<https://repolex.ai/git-lex/git2/Commit/ccc> <{G2}file> {e} <{CG}> .\n"));
        }
        nq
    }

    fn quads(store: &Store) -> Vec<String> {
        let mut all: Vec<String> = store.iter().map(|q| q.unwrap().to_string()).collect();
        all.sort();
        all
    }

    fn marker_quads(store: &Store) -> usize {
        quads(store).iter().filter(|q| q.contains(&format!("<{SYNC_MARKER_PREDICATE}> \""))).count()
    }

    #[test]
    fn only_the_ordinal_predicate_is_the_marker() {
        let layer = git2_layer();
        let marker: Vec<&str> = layer.lines().filter(|l| is_sync_marker_line(l)).collect();
        assert_eq!(marker.len(), 3, "one ordinal per commit, and the summary that only MENTIONS the predicate is not one");
        assert!(marker.iter().all(|l| l.contains("/Commit/")));
    }

    #[test]
    fn batches_store_what_one_load_stores() {
        let layer = git2_layer();
        let whole = Store::new().unwrap();
        whole.load_from_reader(RdfFormat::NQuads, Cursor::new(layer.as_bytes())).unwrap();
        for batch_quads in [1, 2, 5, 1000] {
            let store = Store::new().unwrap();
            let mut loader = MarkerLastLoader::new(&store, batch_quads);
            // Hand the text over in pieces that ignore line ends, as any
            // producer is free to.
            for piece in layer.as_bytes().chunks(37) {
                loader.push_str(std::str::from_utf8(piece).unwrap());
            }
            assert_eq!(loader.finish().unwrap(), layer.lines().count());
            assert_eq!(quads(&store), quads(&whole), "batch of {batch_quads}");
        }
    }

    /// Killed before `finish`: everything but the marker may be in the store,
    /// and every "is this store synced?" reader must still say no.
    #[test]
    fn a_load_that_never_finished_reads_as_unsynced() {
        let layer = git2_layer();
        let store = Store::new().unwrap();
        // A one graph that would pass the fast path's other two probes.
        let one = format!(
            "<https://repolex.ai/git-lex/File/x.md> <{RDF}type> <{GL}File> <{LH}> .\n"
        );
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(one.as_bytes())).unwrap();
        let mut loader = MarkerLastLoader::new(&store, 1);
        loader.push_str(&layer);
        drop(loader); // never finished

        assert!(quads(&store).len() > 10, "the batches themselves were written");
        assert_eq!(marker_quads(&store), 0);
        let nowhere = std::path::Path::new("/nonexistent-git-lex-test-root");
        assert!(!fast_path_hit(&store, nowhere, "ccc"), "HEAD has facts, but no ordinal: not synced");
        assert_eq!(resume_point(&store, nowhere, "ccc"), None);

        // Finished, the marker is there.
        let mut loader = MarkerLastLoader::new(&store, 1);
        loader.push_str(&layer);
        loader.finish().unwrap();
        assert_eq!(marker_quads(&store), 3);
    }

    /// The statement says where the store is synced to, ahead of any commit
    /// ordinal, and rewriting the graph descriptions keeps it.
    #[test]
    fn the_synced_to_statement_is_the_marker() {
        let store = Store::new().unwrap();
        let mut loader = MarkerLastLoader::new(&store, 1000);
        loader.push_str(&git2_layer());
        loader.finish().unwrap();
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

    /// A store whose statement names another commit is not synced to HEAD,
    /// whatever ordinals it holds.
    /// A rebuild writes the commit ordinals before it is finished. A store
    /// stopped there must not read as synced to the newest of them.
    #[test]
    fn a_store_being_rebuilt_is_synced_to_nothing() {
        let store = Store::new().unwrap();
        let nq = format!(
            "<{c}> <{SYNC_MARKER_PREDICATE}> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> <{g}> .\n\
             <{c}> <https://repolex.ai/ontology/git-lex/git2/id> \"ccc\" <{g}> .\n",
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

    #[test]
    fn a_statement_for_another_commit_is_not_the_fast_path() {
        let store = Store::new().unwrap();
        let one = format!("<https://repolex.ai/git-lex/File/x.md> <{RDF}type> <{GL}File> <{LH}> .\n");
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(one.as_bytes())).unwrap();
        let mut loader = MarkerLastLoader::new(&store, 1000);
        loader.push_str(&git2_layer());
        loader.finish().unwrap();
        write_synced_to(&store, "bbb").unwrap();
        let nowhere = std::path::Path::new("/nonexistent-git-lex-test-root");
        assert!(!fast_path_hit(&store, nowhere, "ccc"));
    }

    /// A scratch repo root with the folder the now view's copy lives in.
    fn now_root(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("glx-now-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(crate::layout::now_copy(&root).parent().unwrap()).unwrap();
        root
    }

    fn now_line(s: &str, p: &str, o: &str) -> String {
        format!("<https://repolex.ai/soul/Note/{s}> <{GL}{p}> \"{o}\" <{}> .\n", now_graph_iri())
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

    fn store_with(nq: &str) -> Store {
        let store = Store::new().unwrap();
        store.load_from_reader(RdfFormat::NQuads, Cursor::new(nq.as_bytes())).unwrap();
        store
    }

    #[test]
    fn diffed_load_equals_clear_and_reload() {
        let (c, r, repo) = (g("commits"), g("refs"), g("repo"));
        let (ft_old, ft_new) = (g("filetree/aaa"), g("filetree/bbb"));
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
        clear_derived_graphs(&reloaded, false);
        reloaded.load_from_reader(RdfFormat::NQuads, Cursor::new(after.as_bytes())).unwrap();

        // Both ways of finding the difference: reading the store back, and
        // comparing against the text loaded last time.
        for previous in [None, Some(before.as_str())] {
            let diffed = store_with(&before);
            clear_derived_graphs(&diffed, true);
            load_git2_diffed(&diffed, &after, previous).unwrap();
            assert_eq!(all_quads(&diffed), all_quads(&reloaded), "previous text: {}", previous.is_some());
            // And the old file tree is gone, not just emptied of the new quads.
            assert!(!all_quads(&diffed).iter().any(|q| q.contains("filetree/aaa")));
        }
    }

    /// Nothing changed: the load is a no-op, and still equals a reload.
    #[test]
    fn unchanged_layer_stays_identical() {
        let c = g("commits");
        let nq = format!("<https://ex/c1> <https://ex/ord> \"1\" <{c}> .\n");
        for previous in [None, Some(nq.as_str())] {
            let diffed = store_with(&nq);
            clear_derived_graphs(&diffed, true);
            load_git2_diffed(&diffed, &nq, previous).unwrap();
            assert_eq!(all_quads(&diffed), all_quads(&store_with(&nq)));
        }
    }

    /// The file tree is one graph addressed by path (goodlux, 2026-10-03):
    /// a commit that changes one file rewrites that file's entry only, the
    /// store still ends exactly as a reload leaves it, and a store from
    /// before the change loses its per-commit `filetree/<sha>` graph.
    #[test]
    fn file_tree_updates_by_path() {
        let (c, ft) = (g("commits"), g("filetree"));
        let legacy = g("filetree/aaa");
        let e = |p: &str| format!("<https://repolex.ai/git-lex/git2/IndexEntry/{p}>");
        let tree = |head: &str, y_blob: &str| {
            let mut nq = String::new();
            for (p, blob) in [("x.md", "b1"), ("y.md", y_blob), ("z.md", "b3")] {
                nq.push_str(&format!("{} <https://ex/path> \"{p}\" <{ft}> .\n", e(p)));
                nq.push_str(&format!("{} <https://ex/id> \"{blob}\" <{ft}> .\n", e(p)));
                nq.push_str(&format!("<https://ex/{head}> <https://ex/file> {} <{c}> .\n", e(p)));
            }
            nq
        };
        let before = format!(
            "{}<https://ex/old/x.md> <https://ex/path> \"x.md\" <{legacy}> .\n",
            tree("c1", "b2")
        );
        let after = tree("c2", "b2-edited");

        let reloaded = store_with(&before);
        clear_derived_graphs(&reloaded, false);
        reloaded.load_from_reader(RdfFormat::NQuads, Cursor::new(after.as_bytes())).unwrap();

        for previous in [None, Some(before.as_str())] {
            let diffed = store_with(&before);
            clear_derived_graphs(&diffed, true);
            // Only y.md's id changed, so of the file tree's six quads, one
            // goes and one comes; the three commit links move to the new HEAD.
            load_git2_diffed(&diffed, &after, previous).unwrap();
            assert_eq!(all_quads(&diffed), all_quads(&reloaded));
            assert!(!all_quads(&diffed).iter().any(|q| q.contains("filetree/aaa")));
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
            "<https://repolex.ai/git-lex/git2/Commit/aaa> <{SYNC_MARKER_PREDICATE}> \"1\"{int} <{c}> .\n\
             <https://repolex.ai/git-lex/git2/Commit/aaa> <https://repolex.ai/ontology/git-lex/git2/id> \"aaa\" <{c}> .\n"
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
