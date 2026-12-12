//! The git-lex library: the sync engine, the store, the registry, the query
//! surface. Used by both binaries, `git-lex` (the command line) and `gitlexd`
//! (the service).

pub mod clock;
pub mod gitlexd;
pub mod layout;
pub mod sync;
pub mod nquad;
pub mod ontology;
pub mod git;
pub mod kit;
pub mod resolve;
pub mod git2_nquads;
pub mod walkcache;
pub mod extraction;
pub mod export_spine;
pub mod history_graph;
pub mod context;
pub mod spo_events;
pub mod soul_md;
pub mod identity;
pub mod stored_query;
pub mod query_params;

use oxigraph::store::Store;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

pub const KIT_GITHUB_ORG: &str = "subtexture-org";
pub const LEGACY_KIT_GITHUB_ORG: &str = "repolex-ai";

/// A command that could not finish: what to tell the person, and the exit
/// status. Commands return this instead of exiting, so their error paths
/// can be tested in-process and other programs can call them; the two
/// binaries' `main` functions are the only places that print it and exit
/// (#33).
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    /// Printed to stderr as is; empty when everything was already said.
    pub message: String,
    pub code: i32,
}

impl Failure {
    /// Exit status 1, the status almost every failure has.
    pub fn new(message: impl Into<String>) -> Failure {
        Failure { message: message.into(), code: 1 }
    }

    pub fn with_code(message: impl Into<String>, code: i32) -> Failure {
        Failure { message: message.into(), code }
    }

    /// Print the message (if any) and exit with the code. For `main` only.
    pub fn exit(self) -> ! {
        if !self.message.is_empty() {
            eprintln!("{}", self.message);
        }
        std::process::exit(self.code)
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// What a command returns.
pub type Outcome<T = ()> = Result<T, Failure>;

/// Find the root of the current git repo.
///
/// Memoized per working directory (#90). This shells out to `git rev-parse`,
/// which is a PROCESS SPAWN — cheap once, ruinous in a loop, and the validate
/// path calls it several times for every file in the repo. Unmemoized, a
/// repo of a couple of thousand documents costs thousands of spawns per save.
///
/// Keyed on the current directory rather than cached outright because
/// `git lex init` changes directory once, and a repo root cached before
/// that would be wrong afterwards.
///
/// Reading the current directory is not free either: the system walks up
/// the folders to spell it, and a walk asks for the root once or more per
/// document. So the last answer is kept and given back without asking,
/// until this process changes directory through [`enter_dir`], which is
/// the only way git-lex changes it.
pub fn find_git_root() -> Option<PathBuf> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static MEMO: OnceLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> = OnceLock::new();

    if let Some(root) = ROOT_HERE.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(root);
    }
    let cwd = std::env::current_dir().ok()?;
    let memo = MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    let kept = memo.lock().unwrap().get(&cwd).cloned();
    let found = match kept {
        Some(hit) => hit,
        None => {
            let found = git_root_uncached();
            // Only a root that was found is remembered. "Not a repository"
            // can stop being true while this process runs: `git lex init`
            // asks first and runs `git init` after.
            if found.is_some() {
                memo.lock().unwrap().insert(cwd.clone(), found.clone());
            }
            found
        }
    };
    // Kept only if the directory is still the one the answer is for: a
    // change of directory on another thread in between must not leave the
    // old root kept for good.
    if found.is_some() {
        let mut here = ROOT_HERE.lock().unwrap_or_else(|e| e.into_inner());
        if std::env::current_dir().ok().as_ref() == Some(&cwd) {
            *here = found.clone();
        }
    }
    found
}

/// The repository root of the directory this process is in, once found.
static ROOT_HERE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Change this process's directory. Every change goes through here, so
/// that [`find_git_root`] stops giving the root of the directory left.
pub fn enter_dir(path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
    let mut here = ROOT_HERE.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_current_dir(path)?;
    *here = None;
    Ok(())
}

fn git_root_uncached() -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if output.status.success() {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Some(PathBuf::from(path))
    } else {
        None
    }
}

/// Path to the oxigraph store directory: `{repo_root}/.lex/_ignore/oxigraph/`.
/// The store is derived data (rebuildable from .spo sidecars) and never
/// version-controlled; under the pocket law (per goodlux — in any tool's
/// dotdir, `_ignore/` is machine-local, everything else is committed) it
/// lives in the worktree pocket, same shape as `.ravel/_ignore/` and
/// `.pan/_ignore/`.
pub fn store_path() -> Option<PathBuf> {
    find_git_root().map(|r| store_path_at(&r))
}

/// Open the persistent store in read-only mode. Does not acquire the
/// RocksDB write lock, so the writer (`git lex sync`) can run
/// concurrently. The view is a snapshot from open-time and will not reflect
/// later writes until the store is reopened.
pub fn open_store_read_only() -> Option<Store> {
    open_store_read_only_at(&find_git_root()?)
}

/// Store dir for an EXPLICIT repo root (multi-repo servers). The layout
/// itself is spelled in `layout`.
pub fn store_path_at(root: &std::path::Path) -> PathBuf {
    crate::layout::store_dir(root)
}

/// Legacy store dir (`.git/lex/oxigraph`). TRANSITIONAL: exists only as
/// the migration source and the read-side fallback for a repo whose store
/// has not yet been moved into the pocket by a write command. Can be
/// removed once every repo is on the pocket layout.
pub fn legacy_store_path_at(root: &std::path::Path) -> PathBuf {
    root.join(".git").join("lex").join("oxigraph")
}

/// [`open_store_read_only`] for an explicit repo root.
pub fn open_store_read_only_at(root: &std::path::Path) -> Option<Store> {
    // Exists-but-unopenable is NOT "no store": consumers map
    // None to "run `git lex sync` first", which is wrong advice for a
    // corrupt/locked store — so the open error is named before the two
    // cases collapse into one return type.
    let open_loud = |path: &std::path::Path| -> Option<Store> {
        match Store::open_read_only(path) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!(
                    "warning: a store EXISTS at {} but failed to open: {e}\n\
                     This is not a missing store — `git lex sync` will not fix an \
                     open error. If the store is corrupt, delete the directory and \
                     re-run `git lex sync` to rebuild it.",
                    path.display()
                );
                None
            }
        }
    };
    let path = store_path_at(root);
    if path.exists() {
        return open_loud(&path);
    }
    // Both-shapes read window: a repo may have its store at the legacy
    // path until its next sync/kit-update migrates it. Read it where it
    // is. TRANSITIONAL — goes when `legacy_store_path_at` goes.
    let legacy = legacy_store_path_at(root);
    if legacy.exists() {
        return open_loud(&legacy);
    }
    None
}

/// A clean one-line error when run outside a git repository — a panic +
/// backtrace here is a crash report for a user mistake.
pub fn require_git_root() -> Outcome<std::path::PathBuf> {
    find_git_root().ok_or_else(|| Failure::new("fatal: not a git repository (run this inside a repo)"))
}

/// Is this repository set up for git-lex? The one fact that says so is
/// `.lex/repo.yml`, which only `git lex init` writes. Absence is not a
/// thing to heal: `git lex nuke` deletes `.lex/` on purpose, and a command
/// that created a store or a repo.yml on its own would bring a nuked
/// repository back (#47).
pub fn lex_repo_check(root: &std::path::Path) -> Result<(), String> {
    let yml = crate::layout::repo_yml(root);
    if yml.is_file() {
        Ok(())
    } else {
        Err(format!(
            "this repository is not set up for git-lex ({} does not exist). Run: git lex init",
            yml.display()
        ))
    }
}

/// `lex_repo_check`, as a failure with the reason.
pub fn require_lex_repo(root: &std::path::Path) -> Outcome {
    lex_repo_check(root).map_err(|e| Failure::new(format!("fatal: {e}")))
}

/// Open the store, creating its directory when the repository is set up
/// for git-lex and has never synced. Never creates anything in a
/// repository without `.lex/repo.yml`.
pub fn open_or_create_store() -> Outcome<Store> {
    let root = require_git_root()?;
    require_lex_repo(&root)?;
    migrate_legacy_store(&root).map_err(|e| Failure::new(format!("fatal: {e}")))?;
    let path = crate::store_path_at(&root);
    fs::create_dir_all(&path).map_err(|e| {
        Failure::new(format!("fatal: cannot create store directory {}: {e}", path.display()))
    })?;
    Store::open(&path).map_err(|e| {
        Failure::new(format!(
            "fatal: cannot open the store at {}: {e}\n\
             (another git-lex write process may hold the lock — is a sync already running?)",
            path.display()
        ))
    })
}

/// Move a legacy store (`.git/lex/oxigraph`) into `.lex/_ignore/oxigraph`
/// (the pocket law). No-op when there is nothing legacy to move.
/// Refuses an ambiguous dual layout rather than guessing which store is
/// current. TRANSITIONAL — goes when `legacy_store_path_at` goes.
pub fn migrate_legacy_store(root: &std::path::Path) -> Result<(), String> {
    let legacy = crate::legacy_store_path_at(root);
    let pocket = crate::store_path_at(root);
    if !legacy.exists() {
        return Ok(());
    }
    if pocket.exists() {
        return Err(format!(
            "both {} and {} exist — ambiguous store layout, refusing to guess which is current. \
             The pocket path is canonical: if it is current, delete the legacy dir; \
             if unsure, delete BOTH and re-run `git lex sync` (the store is derived).",
            legacy.display(),
            pocket.display()
        ));
    }
    // Ignore entry FIRST: the pocket must never exist on disk without its
    // gitignore line, or the store is committable until the next kit-update.
    crate::kit::ensure_engine_gitignore(root);
    if let Some(parent) = pocket.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    fs::rename(&legacy, &pocket)
        .map_err(|e| format!("cannot move store {} → {}: {e}", legacy.display(), pocket.display()))?;
    println!(
        "Store migrated into the pocket: {} → {}",
        legacy.display(),
        pocket.display()
    );
    // The legacy shell (.git/lex/) holds only the store; drop it if empty.
    if let Some(shell) = legacy.parent() {
        let _ = fs::remove_dir(shell);
    }
    Ok(())
}

/// The domain kit spec from `.lex/repo.yml` (None if unset or "none").
pub fn get_kit() -> Option<String> {
    RepoYml::load(&find_git_root()?).domain_kit()
}

/// Evaluate a SPARQL query on a store via the current oxigraph API
/// (`SparqlEvaluator`). New code calls this in place of the deprecated
/// `Query::parse` + `Store::query` pair.
pub fn eval_query<'a>(
    store: &'a Store,
    q: &str,
) -> Result<oxigraph::sparql::QueryResults<'a>, String> {
    oxigraph::sparql::SparqlEvaluator::new()
        .parse_query(q)
        .map_err(|e| format!("parse: {e}"))?
        .on_store(store)
        .execute()
        .map_err(|e| format!("eval: {e}"))
}

/// [`eval_query`] with the default graph set to the UNION of all named
/// graphs — the exploration semantics `git lex query` and the viz use
/// deliberately (those surfaces browse the whole store; the W3C protocol
/// endpoint keeps standard dataset semantics). ONE parse/execute for both
/// union surfaces; the error keeps its parse-vs-eval identity
/// so callers can report a 400-class and 500-class failure differently.
pub fn eval_query_union<'a>(
    store: &'a Store,
    q: &str,
) -> Result<oxigraph::sparql::QueryResults<'a>, W3cQueryError> {
    eval_query_union_at(find_git_root().as_deref(), store, q)
}

/// [`eval_query_union`] anchored to an explicit repo root. The root is not
/// used by the evaluation itself: no in-process `SERVICE` handler is
/// attached (cross-store questions are syrinxd's, per goodlux). The
/// parameter stays so callers that know their root keep saying so.
pub fn eval_query_union_at<'a>(
    root: Option<&std::path::Path>,
    store: &'a Store,
    q: &str,
) -> Result<oxigraph::sparql::QueryResults<'a>, W3cQueryError> {
    public_query(root, store, q)
}

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
/// The class of a graph a query with no GRAPH sees, and of a graph that
/// holds an ontology (git-lex.ttl 0.22.0; each sits under the base class of
/// the same meaning in subtexture.ttl 0.6.0).
pub const CURRENT_GRAPH_CLASS: &str = "https://subtexture.org/ontology/git-lex/CurrentGraph";
pub const ONTOLOGY_GRAPH_CLASS: &str = "https://subtexture.org/ontology/git-lex/OntologyGraph";
pub const NAMED_GRAPH_CLASS: &str = "https://subtexture.org/ontology/git-lex/NamedGraph";

/// The graphs this store describes as being of `class`: the subjects typed
/// with it in the store's unnamed graph, which holds one description per
/// named graph and nothing else.
pub fn described_graphs(store: &Store, class: &str) -> Vec<oxigraph::model::NamedNode> {
    use oxigraph::model::{GraphNameRef, NamedNodeRef, NamedOrBlankNode};
    store
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new_unchecked(RDF_TYPE)),
            Some(NamedNodeRef::new_unchecked(class).into()),
            Some(GraphNameRef::DefaultGraph),
        )
        .filter_map(|q| match q.ok()?.subject {
            NamedOrBlankNode::NamedNode(n) => Some(n),
            _ => None,
        })
        .collect()
}

/// May this caller read this store? Asked by gitlexd before it runs an
/// outside query (tessera does the checking).
///
/// - The store's own agent always may. It is known by its first commit,
///   which no change of address moves.
/// - Otherwise the store's own description decides: the owner and the
///   visibility written on its current graph in the unnamed graph, and
///   whoever it is shared with. No visibility means private. The person the
///   machine belongs to may read every store.
/// - A store that does not describe its graphs says nothing, so it is
///   private: its own agent and the machine's owner.
pub fn may_read_store(
    caller: Option<&tessera::Caller>,
    store_genesis: &str,
    store: &Store,
    machine_owner: Option<&tessera::Owner>,
) -> Result<(), tessera::Denial> {
    use oxigraph::model::{GraphNameRef, NamedNodeRef, Term};
    if caller.is_some_and(|c| c.genesis == store_genesis) {
        return Ok(());
    }
    let described = described_graphs(store, CURRENT_GRAPH_CLASS).into_iter().next().or_else(|| described_graphs(store, NAMED_GRAPH_CLASS).into_iter().next());
    let said = |property: &str| -> Vec<String> {
        let Some(graph) = &described else { return Vec::new() };
        store
            .quads_for_pattern(
                Some(graph.as_ref().into()),
                Some(NamedNodeRef::new_unchecked(&format!("{PLATFORM_ROOT}ontology/git-lex/{property}"))),
                None,
                Some(GraphNameRef::DefaultGraph),
            )
            .filter_map(|q| match q.ok()?.object {
                Term::NamedNode(n) => Some(n.into_string()),
                Term::Literal(l) => Some(l.value().to_string()),
                _ => None,
            })
            .collect()
    };
    let (owner, visibility, readable_by) = (said("owner"), said("visibility"), said("readableBy"));
    let readable_by: Vec<&str> = readable_by.iter().map(String::as_str).collect();
    let policy = tessera::GraphAccess {
        owner: owner.first().map(String::as_str),
        // A word that is not one of the three is read as the strictest.
        visibility: tessera::Visibility::parse(visibility.first().map(String::as_str)).unwrap_or(tessera::Visibility::Private),
        readable_by: &readable_by,
    };
    tessera::check_read(caller, &policy, machine_owner)
}

/// The ontology index for a repo's installed kits, kept while the files it
/// was built from are unchanged. It is built from the ontology alone, never
/// from what a store holds.
fn ontology_index(root: &std::path::Path) -> Result<std::sync::Arc<calamus::Index>, String> {
    use std::sync::{Arc, Mutex, OnceLock};
    type Stamp = Vec<(PathBuf, u64, Option<std::time::SystemTime>)>;
    static MEMO: OnceLock<Mutex<std::collections::HashMap<PathBuf, (Stamp, Arc<calamus::Index>)>>> = OnceLock::new();
    let files = installed_vocabulary_ttls(root);
    let stamp: Stamp = files
        .iter()
        .map(|f| {
            let m = fs::metadata(f).ok();
            (f.clone(), m.as_ref().map_or(0, |m| m.len()), m.and_then(|m| m.modified().ok()))
        })
        .collect();
    let memo = MEMO.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Some((seen, index)) = memo.lock().unwrap().get(root)
        && *seen == stamp
    {
        return Ok(Arc::clone(index));
    }
    let texts: Vec<String> = files.iter().filter_map(|f| fs::read_to_string(f).ok()).collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let index = Arc::new(
        calamus::Index::from_turtle(&refs, &[SUBTEXTURE_NS]).map_err(|e| format!("the installed ontology does not load: {}", e.0))?,
    );
    memo.lock().unwrap().insert(root.to_path_buf(), (stamp, Arc::clone(&index)));
    Ok(index)
}

/// An address in the query written without a squad and a store name:
/// straight under the platform root, in git-lex's own names or
/// an installed kit's. In a store that has a root of its own such an address
/// matches nothing, and saying so beats an empty answer.
fn old_address_in(root: &std::path::Path, base: &str, printed: &str) -> Option<String> {
    if base == PLATFORM_ROOT {
        return None;
    }
    let mut namespaces: Vec<String> = installed_kit_specs(root).iter().map(|k| resolve_kit_spec(k).2).collect();
    namespaces.push("git-lex".to_string());
    let opener = format!("<{PLATFORM_ROOT}");
    printed.match_indices(&opener).find_map(|(at, _)| {
        let address = printed[at + 1..].split('>').next()?;
        let first = address[PLATFORM_ROOT.len()..].split('/').next()?;
        namespaces.iter().any(|n| n == first).then(|| address.to_string())
    })
}

/// The shared layer of names that no store holds; a query may use them and
/// the rewrite asks for each engine's own spelling.
pub const SUBTEXTURE_NS: &str = "https://subtexture.org/ontology/subtexture/";

/// Run a query that came from outside git-lex: `git lex query`, a saved
/// query, gitlexd's HTTP route. git-lex's own working queries do not come
/// through here.
///
/// 1. It is parsed with the store's root as its base, so `<soul/Note/x>` and
///    `GRAPH <git-lex/NamedGraph/now>` mean "in the store being asked".
/// 2. calamus rewrites shared (`subtexture:`) names to the spellings the
///    ontology declares for them. Inside a graph the store describes as
///    holding an ontology, the query is left as written.
/// 3. A pattern with no GRAPH sees the unnamed graph, where the store
///    describes its graphs, plus every graph described as a current graph
///    (per goodlux). History, the git layer and the ontology are
///    read by naming their graph. A store that does not describe its
///    graphs has no such description, and there the pattern sees every
///    graph.
/// 4. No SERVICE call leaves the machine (see `service_hint`).
pub fn public_query<'a>(
    root: Option<&std::path::Path>,
    store: &'a Store,
    q: &str,
) -> Result<oxigraph::sparql::QueryResults<'a>, W3cQueryError> {
    let base = root.map_or_else(|| PLATFORM_ROOT.to_string(), store_root_at);
    let mut query = spargebra::SparqlParser::new()
        .with_base_iri(&base)
        .map_err(|e| W3cQueryError::Parse(format!("the store's address {base} is not usable: {e}")))?
        .parse_query(q)
        .map_err(|e| W3cQueryError::Parse(e.to_string()))?;
    if let Some(root) = root {
        if let Some(old) = old_address_in(root, &base, &query.to_string()) {
            let short = old.strip_prefix(PLATFORM_ROOT).unwrap_or(&old);
            return Err(W3cQueryError::Parse(format!(
                "This query names <{old}>. Addresses in this store now begin {base}, so that address is in no graph here. \
                 Write it short, <{short}>: a short address is read as being in the store that is asked."
            )));
        }
        let index = ontology_index(root).map_err(W3cQueryError::Eval)?;
        let options = calamus::Options {
            ontology_graph_prefixes: vec![format!("{PLATFORM_ROOT}ontology/")],
            ontology_graphs: described_graphs(store, ONTOLOGY_GRAPH_CLASS).into_iter().map(|g| g.into_string()).collect(),
        };
        let report = calamus::rewrite(&mut query, &index, &options).map_err(|e| W3cQueryError::Parse(e.0))?;
        for name in &report.left_as_written {
            eprintln!(
                "note: {} is a shared name that no store holds, and inside FILTER or BIND it is compared as written, so it will match nothing. Use it in a pattern, or write the stored spelling.",
                name.as_str()
            );
        }
    }
    let mut prepared = oxigraph::sparql::SparqlEvaluator::new().without_default_http_service_handler().for_query(query);
    let current = described_graphs(store, CURRENT_GRAPH_CLASS);
    if current.is_empty() {
        prepared.dataset_mut().set_default_graph_as_union();
    } else {
        let mut view = vec![oxigraph::model::GraphName::DefaultGraph];
        view.extend(current.into_iter().map(oxigraph::model::GraphName::from));
        prepared.dataset_mut().set_default_graph(view);
    }
    prepared.on_store(store).execute().map_err(|e| W3cQueryError::Eval(service_hint(e.to_string())))
}


// ─── repo.yml — the ONE reader ─────────────────────────────────

/// The parsed `.lex/repo.yml`. This struct is the one reader: separate
/// hand-rolled line scanners of the file would each have their own
/// whitespace/quoting/list rules and drift apart. Read side only: writers
/// edit the file textually to preserve comments and ordering.
#[derive(Debug, Default, Clone, serde::Deserialize)]
pub struct RepoYml {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub kit: Option<String>,
    /// The base kit this repository uses in place of the default one, as
    /// `org/repo` or `org/repo@ref`. Absent in nearly every repository.
    #[serde(default)]
    pub base_kit: Option<String>,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub agent_email: Option<String>,
    /// LEGACY key: the genesis sha under another name.
    /// Read for self-migration only — `genesis_sha` is the canonical key
    /// (per goodlux, matching identity.yml's key and the git2
    /// ontology's genesisSha property). Sync rewrites the line in place.
    #[serde(default)]
    pub first_commit: Option<String>,
    /// The repo's genesis (first-commit) sha — its stable identity. Written
    /// by init; self-migrated from `first_commit` at sync. Replaces
    /// `.lex/identity.yml` as the authority once Pool's boot-skip read
    /// cuts over (coordinated 3-step; identity.yml still written until
    /// then).
    #[serde(default)]
    pub genesis_sha: Option<String>,
    /// DEV-ONLY stopgap: a date; history walking starts at the first
    /// commit after it. Exists for the few repos whose earliest commits
    /// do not follow the data rules. Normal repos never set this.
    #[serde(default)]
    pub dev_history_horizon: Option<String>,
    /// Which store this is: the squad it belongs to,
    /// its one-word name, and `private`, `shared` or `public`. In a soul repo the
    /// username is the one SOUL.md declares, kept in step at kit-update.
    #[serde(default)]
    pub squad: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub visibility: Option<String>,
    /// Who a `shared` store is shared with: addresses of souls or squads.
    #[serde(default)]
    pub readable_by: Vec<String>,
    #[serde(default)]
    pub optional_kits: Vec<String>,
    #[serde(default)]
    pub substrates: Vec<String>,
    /// Every other key, preserved for init's re-init carryover.
    #[serde(flatten)]
    pub extra: std::collections::HashMap<String, serde_yaml::Value>,
}

impl RepoYml {
    /// Load from `<root>/.lex/repo.yml`. Missing file = Default. A file
    /// that exists but is not valid YAML WARNS loudly and returns Default —
    /// never a silent misread.
    pub fn load(root: &std::path::Path) -> RepoYml {
        Self::load_path(&crate::layout::repo_yml(root))
    }

    /// [`RepoYml::load`] for an explicit file path.
    ///
    /// Memoized on the file's fingerprint (size + mtime), the same way the
    /// shapes reader is: the emitters ask "which kits are installed?" once
    /// per sidecar line, and parsing this YAML on every ask is a large
    /// share of a full extraction walk on a big repository. A rewrite —
    /// kit-add, kit-update, init — changes the fingerprint, so the next
    /// read parses again; a plain cache would hand kit-update the list it
    /// had just changed. The cost of the check is one stat.
    pub fn load_path(path: &std::path::Path) -> RepoYml {
        use std::sync::{Mutex, OnceLock};
        type Fingerprint = Option<(u64, Option<std::time::SystemTime>)>;
        type Memo = std::collections::HashMap<PathBuf, (Fingerprint, RepoYml)>;
        static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();

        let fingerprint: Fingerprint =
            fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()));
        let memo = MEMO.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        if let Some((seen, cached)) = memo.lock().unwrap().get(path)
            && *seen == fingerprint
        {
            return cached.clone();
        }

        let parsed = Self::parse_path(path);
        memo.lock().unwrap().insert(path.to_path_buf(), (fingerprint, parsed.clone()));
        parsed
    }

    /// The uncached read behind [`RepoYml::load_path`].
    fn parse_path(path: &std::path::Path) -> RepoYml {
        let Ok(content) = fs::read_to_string(path) else {
            return RepoYml::default();
        };
        match serde_yaml::from_str(&content) {
            Ok(v) => v,
            Err(e) => {
                eprintln!(
                    "warning: {} is not valid YAML ({e}) — treating as empty",
                    path.display()
                );
                RepoYml::default()
            }
        }
    }

    /// The domain kit, if configured and not "none".
    pub fn domain_kit(&self) -> Option<String> {
        match self.kit.as_deref().map(str::trim) {
            None | Some("") | Some("none") => None,
            Some(k) => Some(k.to_string()),
        }
    }

    /// All scalar fields as strings (known + extra) — what init's re-init
    /// carryover preserves.
    pub fn scalar_fields(&self) -> std::collections::HashMap<String, String> {
        let mut out = std::collections::HashMap::new();
        let mut put = |k: &str, v: &Option<String>| {
            if let Some(v) = v
                && !v.is_empty() { out.insert(k.to_string(), v.clone()); }
        };
        put("name", &self.name);
        put("kit", &self.kit);
        put("agent_name", &self.agent_name);
        put("agent_email", &self.agent_email);
        put("first_commit", &self.first_commit);
        put("genesis_sha", &self.genesis_sha);
        put("squad", &self.squad);
        put("username", &self.username);
        put("visibility", &self.visibility);
        for (k, v) in &self.extra {
            let s = match v {
                serde_yaml::Value::String(s) => s.clone(),
                serde_yaml::Value::Number(n) => n.to_string(),
                serde_yaml::Value::Bool(b) => b.to_string(),
                _ => continue,
            };
            if !s.is_empty() { out.insert(k.clone(), s); }
        }
        out
    }
}

// ─── Frontmatter framing (ONE authority) ───────────────────────

/// Split a document into `(frontmatter, body)` — THE frontmatter-delimiter
/// parser. Every caller frames through this one function: separate scanners
/// with their own CRLF and closing-fence rules diverge, so that a CRLF
/// file's frontmatter parses in extraction but reads as body in the viz
/// `/api/file` endpoint and in harness skill/subagent sync, silently
/// dropping its keys.
///
/// Rules, written down once:
/// - The opener is `---` as the FIRST line (`---\n` or `---\r\n`).
/// - The closer is the first subsequent line that is exactly `---`
///   (trailing whitespace/CR tolerated) — the Jekyll/Obsidian fence rule.
/// - Returns `(Some(yaml), body)` with `yaml` keeping its trailing
///   newline and `body` starting after the closer line.
/// - No opener, or an opener with no closer (a doc that TRIED to fence and
///   failed), returns `(None, content)` — callers that must be loud about
///   the malformed case check the opener themselves first.
pub fn split_frontmatter(content: &str) -> (Option<&str>, &str) {
    let after = if let Some(r) = content.strip_prefix("---\n") {
        r
    } else if let Some(r) = content.strip_prefix("---\r\n") {
        r
    } else {
        return (None, content);
    };
    let mut offset = 0usize;
    for line in after.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let fm = &after[..offset];
            let body = &after[offset + line.len()..];
            return (Some(fm), body);
        }
        offset += line.len();
    }
    (None, content)
}

/// Parse a frontmatter YAML block into an ordered mapping — THE frontmatter
/// YAML parser, and the gate that stops a repeated key from eating data.
///
/// `serde_yaml` behaves differently depending on the target type, and the
/// difference matters (#101). Deserializing into `HashMap` accepts a
/// repeated key and keeps only the LAST value, silently: a document that
/// writes one key eight times keeps one value, with exit 0 and a clean
/// save. Deserializing
/// into `Mapping` makes serde_yaml itself reject the duplicate, at any
/// nesting depth. So the target type is the gate, and this function is
/// where it is written down once.
///
/// The error text is the other half of the job (per goodlux: the
/// teaching matters more than the rejection). Repeating a key is a
/// reasonable-looking thing to write and nothing anywhere shows the author
/// that YAML already has a way to say "more than one" — so the message shows
/// the list form spelled out with the author's OWN key, not a generic
/// complaint.
pub fn parse_frontmatter_map(yaml_str: &str) -> Result<serde_yaml::Mapping, String> {
    match serde_yaml::from_str::<serde_yaml::Mapping>(yaml_str) {
        Ok(map) => Ok(map),
        Err(e) => {
            let repeated = repeated_top_level_keys(yaml_str);
            if repeated.is_empty() {
                // Either genuinely malformed YAML, or a duplicate nested
                // deeper than the scan below looks. serde's own message
                // carries the line and column either way.
                return Err(format!("malformed YAML frontmatter: {}", e));
            }
            let example = &repeated[0];
            let what = if repeated.len() == 1 {
                format!("the key `{}`", example)
            } else {
                format!("{} keys: {}", repeated.len(), repeated.join(", "))
            };
            // Assembled line by line rather than as one continued literal:
            // a `\` line-continuation eats the following line's leading
            // whitespace, which is exactly the indentation the worked
            // example needs to be copy-pasteable.
            let lines = [
                format!("frontmatter repeats {} — a repeated key does NOT add a second value.", what),
                "YAML keeps only the last one, so every earlier value is thrown away.".to_string(),
                String::new(),
                "To give a key more than one value, write a list:".to_string(),
                String::new(),
                format!("    {}:", example),
                "      - \"first value\"".to_string(),
                "      - \"second value\"".to_string(),
                String::new(),
                "Rewrite the repeated key(s) as lists and save again.".to_string(),
                format!("(YAML parser: {})", e),
            ];
            Err(lines.join("\n"))
        }
    }
}

/// Collect top-level keys that appear more than once in a frontmatter block,
/// in first-seen order.
///
/// PRESENTATION ONLY. serde_yaml is the authority on whether a duplicate
/// exists — this scan runs afterwards, purely so the error can name every
/// repeated key at once instead of making the author fix one, re-save, and
/// meet the next. git-lex frontmatter is flat `kit.Class.property` keys, so a
/// zero-indent scan sees the real cases exactly; if it ever misses one the
/// caller still reports serde's message, so a miss costs detail, never the
/// rejection itself.
fn repeated_top_level_keys(yaml_str: &str) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut repeated: Vec<String> = Vec::new();
    for line in yaml_str.lines() {
        // Zero-indent, non-comment, non-list lines only: anything indented
        // belongs to a nested mapping or a block scalar, where a colon is
        // just as likely to be prose as a key.
        if line.starts_with([' ', '\t', '#', '-']) || line.trim().is_empty() {
            continue;
        }
        let Some((key, _)) = line.split_once(':') else { continue };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        if seen.iter().any(|k| k == key) {
            if !repeated.iter().any(|k| k == key) {
                repeated.push(key.to_string());
            }
        } else {
            seen.push(key.to_string());
        }
    }
    repeated
}

/// The list-form teaching, worked out against a real class, for the
/// `__ClassName.md` reference template.
///
/// The rejection in [`parse_frontmatter_map`] catches the mistake; this is
/// the half that stops it being made (per goodlux: clear instructions for
/// writing several values matter more than the rejection). Repeating a key
/// looks entirely reasonable, and an author has to be shown that YAML
/// already has a way to say "more than one" — so the syntax has to be
/// visible on the surface people copy from, the same reason as for type
/// words (#100).
///
/// The property name is deliberately a placeholder. Which fields accept more
/// than one value is a cardinality question the kit ontologies mostly do not
/// declare, and naming a real field here would teach a claim git-lex cannot
/// stand behind — writing `someProperty` teaches the SYNTAX, which is what
/// the author is missing.
pub fn multivalue_teaching_block(short: &str, class_name: &str) -> String {
    // INSTRUCTIONS, not rationale (per goodlux): the text says how to write
    // several values and does not explain why the tool behaves as it does.
    // A reader here wants to know what to type. Show the shape first; the
    // consequence of getting it wrong is one clause at the end, not the
    // opening argument.
    format!(
        "# To give a key more than one value, list them:\n\
         #\n\
         #     {}.{}.someProperty:\n\
         #       - \"first value\"\n\
         #       - \"second value\"\n\
         #\n\
         # Write the key once. A key repeated on two lines is rejected at save.\n",
        short, class_name,
    )
}

/// The same teaching, one line, for the frontmatter `git lex create` writes.
///
/// Short by design: the template is a reference artifact that can afford a
/// worked example, but this text lands in a real document and stays there,
/// so it carries the rule and the shape and nothing else.
pub fn multivalue_teaching_line() -> &'static str {
    "# Multiple values for one key? Use a YAML list (`- value` per line) — a repeated key is rejected at save.\n"
}

// ─── Kit namespace derivation (ONE authority) ──────────────────

/// The conventional kit namespace, used ONLY as a fallback when no installed
/// TTL declares one (e.g. frontmatter referencing a kit that isn't
/// installed). Everywhere else the kit's own `@prefix` declaration is the
/// authority — this function is the single place the convention is written
/// down. The convention is the app-tier pattern (`ontology/<short>/`);
/// there is no `ontology/kit/` tier.
pub fn conventional_kit_namespace(short: &str) -> String {
    format!("https://subtexture.org/ontology/{}/", short)
}

/// The address every instance and graph in this repo's store sits under
/// (per goodlux): `https://subtexture.org/{squad}/{store}/` when
/// `.lex/repo.yml` names both, where the store name is the username for a
/// soul's store. A repo that names neither is a plain repo of markdown and
/// keeps `https://subtexture.org/`. Ontology addresses never carry it.
pub fn store_root_at(root: &std::path::Path) -> String {
    let y = RepoYml::load(root);
    match (y.squad.as_deref(), y.username.as_deref()) {
        (Some(squad), Some(user)) if identity::valid_username(squad) && identity::valid_store_name(user) => {
            format!("{PLATFORM_ROOT}{squad}/{user}/")
        }
        _ => PLATFORM_ROOT.to_string(),
    }
}

/// Where every address begins, and where the ontology lives
/// (`https://subtexture.org/ontology/...`).
pub const PLATFORM_ROOT: &str = "https://subtexture.org/";

/// The repo's a-box namespace base — DERIVED, never configured and never
/// hardcoded (per goodlux: nothing is hardcoded to the soul kit).
///
/// Derivation: `https://subtexture.org/<ns>` where `<ns>` is
///   1. the domain kit's short name (`kit: soul` → `soul`);
///   2. else the repo.yml `name:`, slugified — kit-less repos get their
///      own namespace instead of being wrongly stamped `soul`;
///   3. else `repo` — a last-resort constant so IRIs stay valid.
pub fn resource_base_at(root: &std::path::Path) -> String {
    let y = RepoYml::load(root);
    let ns = y
        .domain_kit()
        .map(|k| resolve_kit_spec(&k).2)
        .or_else(|| y.name.as_deref().map(slugify_ns).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "repo".to_string());
    format!("{}{ns}", store_root_at(root))
}

/// Slugify a repo name into a namespace segment: lowercase, spaces → `-`,
/// anything not alphanumeric/dash/dot dropped.
fn slugify_ns(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .replace(' ', "-")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '.')
        .collect()
}

/// Find a kit's own prefix declaration in TTL content. Returns
/// `(prefix_name, namespace)`.
///
/// Primary rule: the `@prefix` whose NAME equals the short kit name
/// (`@prefix soul: <...>` for kit `soul`). Matching by NAME — not by
/// namespace pattern — is what makes a namespace migration a one-line TTL
/// edit: every consumer (emitters, shapes generation, query prefix
/// injection) derives whatever the TTL declares, so the declaration can
/// move without touching code. (A scanner that matched a literal
/// namespace substring would silently fall back to the wrong pattern the
/// moment a TTL migrated.)
///
/// Fallback rule: the first `@prefix` that isn't W3C boilerplate or the
/// base `git-lex:`/`git2:` namespaces — for kits whose prefix name differs
/// from their short name.
pub fn extract_kit_prefix(content: &str, short: &str) -> Option<(String, String)> {
    let mut fallback: Option<(String, String)> = None;
    for line in content.lines() {
        let t = line.trim();
        // Accept every legal spelling: `@prefix`, Turtle-1.1 caseless
        // `PREFIX`/`prefix`, and tab or multi-space separators. A valid
        // declaration the scanner can't read silently becomes the
        // conventional-namespace fallback — wrong IRIs everywhere with
        // no warning.
        let lower = t.to_ascii_lowercase();
        let keyword_len = if lower.starts_with("@prefix") {
            "@prefix".len()
        } else if lower.starts_with("prefix") {
            "prefix".len()
        } else {
            continue;
        };
        // The keyword must be followed by whitespace ("prefixfoo:" is not
        // a declaration).
        match t.as_bytes().get(keyword_len) {
            Some(b' ') | Some(b'\t') => {}
            _ => continue,
        }
        let rest = t[keyword_len..].trim_start();
        let Some(colon) = rest.find(':') else { continue };
        let name = rest[..colon].trim();
        let after = &rest[colon + 1..];
        let (Some(s), Some(e)) = (after.find('<'), after.find('>')) else { continue };
        if s >= e { continue; }
        let ns = after[s + 1..e].to_string();
        if name == short {
            return Some((name.to_string(), ns));
        }
        let is_boilerplate = ns.contains("/shacl#")
            || ns.contains("XMLSchema")
            || ns.contains("rdf-schema")
            || ns.contains("22-rdf-syntax-ns")
            || ns.contains("/owl#")
            || name == "git-lex"
            || name == "git2";
        if !is_boilerplate && fallback.is_none() {
            fallback = Some((name.to_string(), ns));
        }
    }
    fallback
}

// ─── Machine-level registry (~/.lex/repos.json) ────────────────

/// Path to the machine-level registry: `~/.lex/repos.json`.
///
/// One JSON object — `{"repos": [{"path": …, "last_used": …}]}`. EVERY git-lex
/// run inside an initialized repo stamps that repo's entry with the current
/// time, so a repo browser can list this machine's git-lex repos by recency
/// without scanning the disk. `last_used` is null for a path carried over from
/// the legacy line-based registry, which records `init` only and keeps no
/// time.
///
/// Liveness is NOT this file's job. An entry is never dropped because the repo
/// was deleted or moved — a reader checks that `<path>/.lex` still exists and
/// skips what doesn't (per goodlux). The file records use; the disk
/// is the authority on what is still there.
fn registry_path() -> Option<PathBuf> {
    // HOME on macOS/Linux, USERPROFILE on Windows
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(|h| PathBuf::from(h).join(".lex").join("repos.json"))
}

/// The legacy registry: `~/.lex/repos`, one absolute path per line. Nothing
/// writes or reads it except this migration: its paths are folded into
/// repos.json on the first write, and only then is it deleted.
fn legacy_registry_path() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(|h| PathBuf::from(h).join(".lex").join("repos"))
}

/// Now, ISO-8601 with the machine's UTC offset (`2026-09-01T14:02:11-07:00`) —
/// the same shape and the same never-guess contract as the save-time dates.
/// No readable clock means no timestamp; the path is still recorded.
fn registry_now() -> Option<String> {
    clock::now_rfc3339()
}

/// Absolute path for the registry, resolved through symlinks when it can be.
fn registry_key(repo_path: &std::path::Path) -> String {
    match repo_path.canonicalize() {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(_) => repo_path.to_string_lossy().to_string(),
    }
}

fn entry_path(entry: &serde_json::Value) -> Option<&str> {
    entry.get("path").and_then(|p| p.as_str())
}

/// Two rows for one directory become one. A row written before a symlink
/// existed keeps the path as it was typed then; once `~/repos` is a symlink
/// to `/Volumes/disk/repos`, the same
/// repo is registered under both names. `key` resolves a path the way
/// `registry_key` does; rows that resolve alike merge into one row at the
/// resolved path, with the latest `last_used` and whichever `genesis` was
/// recorded. Keys git-lex does not know about are kept from the row that
/// was used last. Nothing is dropped: a row whose directory is gone
/// resolves to itself and stays, per the registry's rule.
fn fold_same_directory(repos: &mut Vec<serde_json::Value>, key: impl Fn(&str) -> String) {
    let mut folded: Vec<serde_json::Value> = Vec::new();
    let mut at: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in repos.drain(..) {
        let Some(path) = entry_path(&row).map(String::from) else { continue };
        let k = key(&path);
        match at.get(&k) {
            None => {
                at.insert(k.clone(), folded.len());
                let mut row = row;
                row["path"] = serde_json::Value::String(k);
                folded.push(row);
            }
            Some(&i) => {
                let newer = |a: &serde_json::Value, b: &serde_json::Value| {
                    a.get("last_used").and_then(|v| v.as_str()) > b.get("last_used").and_then(|v| v.as_str())
                };
                let (mut keep, other) = if newer(&row, &folded[i]) { (row, folded[i].clone()) } else { (folded[i].clone(), row) };
                if keep.get("genesis").and_then(|g| g.as_str()).is_none()
                    && let Some(g) = other.get("genesis").and_then(|g| g.as_str()) {
                        keep["genesis"] = serde_json::Value::String(g.to_string());
                    }
                if let (Some(k_obj), Some(o_obj)) = (keep.as_object_mut(), other.as_object()) {
                    for (name, v) in o_obj {
                        k_obj.entry(name.clone()).or_insert_with(|| v.clone());
                    }
                }
                keep["path"] = serde_json::Value::String(k);
                folded[i] = keep;
            }
        }
    }
    *repos = folded;
}

/// Read, edit, write the registry's `repos` array.
///
/// Read-modify-write on the whole document, so keys git-lex knows nothing
/// about — a browser's own state, saved beside ours — survive our writes. The
/// new file is written to a temporary name and renamed into place, so a reader
/// never catches a half-written registry.
///
/// Every git-lex command in a repository writes here, so several run at
/// once whenever several agents work. The whole read-modify-write holds an
/// exclusive lock on `repos.json.lock`: without it, two writers each read
/// the old list and the second rename drops the first one's row (#51: repos
/// created at the same moment lose their rows), and both write the same
/// temporary file.
fn registry_update(edit: impl FnOnce(&mut Vec<serde_json::Value>)) -> Result<(), String> {
    let reg = registry_path().ok_or_else(|| "no home directory".to_string())?;
    let dir = reg.parent().expect("registry path always has a parent");
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let lock_path = reg.with_extension("json.lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("cannot open {}: {e}", lock_path.display()))?;
    lock.lock().map_err(|e| format!("cannot lock {}: {e}", lock_path.display()))?;

    let mut doc: serde_json::Value = fs::read_to_string(&reg)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|v: &serde_json::Value| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));

    let mut repos: Vec<serde_json::Value> = doc
        .get("repos")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    // One-time fold of the line-based registry: its paths join the list with
    // no time, because that file records none.
    let legacy = legacy_registry_path().filter(|p| p.exists());
    if let Some(lp) = &legacy
        && let Ok(text) = fs::read_to_string(lp) {
            for line in text.lines() {
                let path = line.trim();
                if path.is_empty() || repos.iter().any(|e| entry_path(e) == Some(path)) {
                    continue;
                }
                repos.push(serde_json::json!({ "path": path, "last_used": null }));
            }
        }

    edit(&mut repos);
    fold_same_directory(&mut repos, |p| registry_key(std::path::Path::new(p)));
    repos.sort_by(|a, b| entry_path(a).unwrap_or("").cmp(entry_path(b).unwrap_or("")));
    doc["repos"] = serde_json::Value::Array(repos);

    let body = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
    let tmp = reg.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &reg).map_err(|e| e.to_string())?;

    // The legacy file goes only once its contents are safely in repos.json.
    if let Some(lp) = legacy {
        fs::remove_file(lp).ok();
    }
    Ok(())
}

/// Record `repo_path` in the registry with the current time, adding it if it
/// is not there yet.
fn registry_put(repo_path: &std::path::Path) -> Result<(), String> {
    let canonical = registry_key(repo_path);
    let now = registry_now();
    // The repo's first commit: how gitlexd keys a soul. The path is where
    // the soul happens to be; a clone or a move keeps this. None until the
    // repo has a commit; written on the next touch after it does.
    let genesis = crate::git::genesis_sha_at(repo_path);
    registry_update(move |repos| {
        if let Some(entry) = repos.iter_mut().find(|e| entry_path(e) == Some(canonical.as_str())) {
            // No clock, no write: an old-but-real time beats a null.
            if let Some(t) = now {
                entry["last_used"] = serde_json::Value::String(t);
            }
            if let Some(g) = genesis {
                entry["genesis"] = serde_json::Value::String(g);
            }
            return;
        }
        repos.push(serde_json::json!({ "path": canonical, "last_used": now, "genesis": genesis }));
    })
}

/// One registry entry whose repo is still on disk.
pub struct RegistryEntry {
    pub path: PathBuf,
    /// The repo's first commit, when the registry has recorded it.
    pub genesis: Option<String>,
    pub last_used: Option<String>,
}

/// The repos this machine knows, most recently used first, with what the
/// registry recorded about each. Liveness is decided by the disk: an entry
/// whose `<path>/.lex` is gone is skipped, not deleted.
pub fn registry_entries() -> Vec<RegistryEntry> {
    let Some(reg) = registry_path() else { return Vec::new() };
    let Ok(text) = fs::read_to_string(&reg) else { return Vec::new() };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else { return Vec::new() };
    let mut entries: Vec<RegistryEntry> = doc
        .get("repos")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    entry_path(e).map(|p| RegistryEntry {
                        path: PathBuf::from(p),
                        genesis: e.get("genesis").and_then(|g| g.as_str()).map(String::from),
                        last_used: e.get("last_used").and_then(|t| t.as_str()).map(String::from),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    // The stack's shared list names folders only. One that is listed there
    // and not here is as much this machine's as the rest.
    for path in shared_store_paths() {
        let key = registry_key(&path);
        if entries.iter().any(|e| registry_key(&e.path) == key) {
            continue;
        }
        entries.push(RegistryEntry { genesis: crate::git::genesis_sha_at(&path), path: PathBuf::from(key), last_used: None });
    }
    // Most recent first; never-timed entries (folded from the legacy file, or
    // known from the shared list alone) last.
    entries.sort_by(|a, b| b.last_used.cmp(&a.last_used));
    entries.retain(|e| crate::layout::lex_dir(&e.path).is_dir());
    entries
}

// ─── The stack's shared list of stores (stores.toml) ───────────

/// The list every tool of the Subtexture stack shares:
/// `~/.config/subtexture/stores.toml`, a `[[stores]]` table per folder with
/// its `path`. It names folders and nothing else; what a store is called
/// stays in its own `.lex/repo.yml`.
///
/// git-lex reads both this and its own `~/.lex/repos.json` while the stack
/// changes over from one to the other, per tr1pl3x, and `init` writes to
/// both.
fn shared_stores_path() -> Option<PathBuf> {
    tessera::SubtexturePaths::from_env().ok().map(|p| p.stores_registry_file())
}

/// The folders the shared list names. A list that is missing or cannot be
/// read names none: the registry of git-lex's own still answers.
fn shared_store_paths() -> Vec<PathBuf> {
    shared_stores_path().map(|f| shared_store_paths_in(&f)).unwrap_or_default()
}

fn shared_store_paths_in(file: &std::path::Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(file) else { return Vec::new() };
    let Ok(doc) = text.parse::<toml::Table>() else { return Vec::new() };
    doc.get("stores")
        .and_then(|v| v.as_array())
        .map(|rows| rows.iter().filter_map(|r| r.get("path")?.as_str().map(PathBuf::from)).collect())
        .unwrap_or_default()
}

/// Add or drop one folder in the shared list at `file`. The whole document
/// is read and written back, so a key git-lex knows nothing about is kept,
/// and written to a temporary name and renamed, so a reader never catches
/// half of it. A list that is there and cannot be read is left alone.
/// Returns whether the file changed.
fn shared_stores_edit(file: &std::path::Path, folder: &str, listed: bool) -> Result<bool, String> {
    let mut doc = match fs::read_to_string(file) {
        Ok(text) => text.parse::<toml::Table>().map_err(|e| format!("{} is not valid TOML: {e}", file.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", file.display())),
    };
    let mut rows = match doc.remove("stores") {
        Some(toml::Value::Array(rows)) => rows,
        Some(_) => return Err(format!("{}: `stores` is not a list", file.display())),
        None => Vec::new(),
    };
    let is_it = |r: &toml::Value| r.get("path").and_then(|p| p.as_str()).is_some_and(|p| registry_key(std::path::Path::new(p)) == folder);
    let had = rows.iter().any(is_it);
    if had == listed {
        return Ok(false);
    }
    if listed {
        let mut row = toml::Table::new();
        row.insert("path".into(), toml::Value::String(folder.to_string()));
        rows.push(toml::Value::Table(row));
    } else {
        rows.retain(|r| !is_it(r));
    }
    doc.insert("stores".into(), toml::Value::Array(rows));
    let body = toml::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    let dir = file.parent().ok_or_else(|| "the shared list has no folder".to_string())?;
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let tmp = file.with_extension(format!("toml.{}.tmp", std::process::id()));
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    fs::rename(&tmp, file).map_err(|e| e.to_string())?;
    Ok(true)
}

fn shared_stores_set(repo_path: &std::path::Path, listed: bool) -> Result<bool, String> {
    let file = shared_stores_path().ok_or_else(|| "no home directory".to_string())?;
    shared_stores_edit(&file, &registry_key(repo_path), listed)
}

/// The repos this machine knows, most recently used first: every registry
/// entry whose `<path>/.lex` still exists on disk. The one read API over
/// `~/.lex/repos.json`, so a router (Syrinx) or a browser lists this machine's
/// git-lex repos without parsing the file itself, and never reads the legacy
/// line-based file. Liveness is decided by the disk, per the
/// registry's own rule: an entry whose `.lex` is gone is skipped, not deleted.
pub fn registry_repos() -> Vec<PathBuf> {
    registry_entries().into_iter().map(|e| e.path).collect()
}

/// Stamp this repo as used, now. Called on EVERY git-lex run inside an
/// initialized repo, which is why it is silent on failure: ambient bookkeeping
/// must never put a warning between the user and the command they ran.
pub fn registry_touch(repo_path: &std::path::Path) {
    let _ = registry_put(repo_path);
}

/// Register a repo at `init`. Same write as `registry_touch`, but a failure
/// here is worth saying out loud: this is the moment the repo was supposed to
/// join the list.
pub fn registry_add(repo_path: &std::path::Path) {
    if let Err(e) = registry_put(repo_path) {
        eprintln!(
            "warning: {} was not added to ~/.lex/repos.json ({e}) — a repo \
             browser will not list it until the next git-lex command runs here",
            registry_key(repo_path)
        );
    }
    if let Err(e) = shared_stores_set(repo_path, true) {
        eprintln!("warning: {} was not added to the stack's shared list of stores ({e})", registry_key(repo_path));
    }
}

/// Drop a repo from the registry. No-op if it isn't there.
/// Returns true when a row for this repository was there and is gone.
pub fn registry_remove(repo_path: &std::path::Path) -> bool {
    let canonical = registry_key(repo_path);
    let target = canonical.clone();
    // Out of the shared list too, or the repository would be read back
    // from there.
    let was_shared = match shared_stores_set(repo_path, false) {
        Ok(changed) => changed,
        Err(e) => {
            eprintln!("warning: the stack's shared list of stores was not updated ({e}) — {canonical} may still be listed there");
            false
        }
    };
    let had = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let had_w = std::sync::Arc::clone(&had);
    if let Err(e) = registry_update(move |repos| {
        let before = repos.len();
        repos.retain(|entry| entry_path(entry) != Some(target.as_str()));
        had_w.store(repos.len() != before, std::sync::atomic::Ordering::SeqCst);
    }) {
        eprintln!(
            "warning: ~/.lex/repos.json was not updated ({e}) — the entry for \
             {canonical} is still listed; edit that file by hand to drop it"
        );
        return false;
    }
    had.load(std::sync::atomic::Ordering::SeqCst) || was_shared
}

#[cfg(test)]
mod shared_stores_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("git-lex-shared-stores-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_folder_is_added_once_and_dropped_and_other_keys_are_kept() {
        let dir = scratch("edit");
        let file = dir.join("sub").join("stores.toml");
        assert!(shared_store_paths_in(&file).is_empty());
        assert!(shared_stores_edit(&file, "/a/one", true).unwrap());
        assert!(!shared_stores_edit(&file, "/a/one", true).unwrap(), "listed twice");
        assert!(shared_stores_edit(&file, "/a/two", true).unwrap());
        assert_eq!(shared_store_paths_in(&file), vec![PathBuf::from("/a/one"), PathBuf::from("/a/two")]);

        // What another tool keeps in the file survives our writes.
        let text = format!("note = \"kept\"\n{}", fs::read_to_string(&file).unwrap());
        fs::write(&file, text).unwrap();
        assert!(shared_stores_edit(&file, "/a/one", false).unwrap());
        assert!(!shared_stores_edit(&file, "/a/one", false).unwrap());
        assert_eq!(shared_store_paths_in(&file), vec![PathBuf::from("/a/two")]);
        assert!(fs::read_to_string(&file).unwrap().contains("note = \"kept\""));
    }

    #[test]
    fn a_list_that_cannot_be_read_is_left_alone() {
        let dir = scratch("unreadable");
        let file = dir.join("stores.toml");
        fs::write(&file, "stores = [[[\n").unwrap();
        assert!(shared_stores_edit(&file, "/a/one", true).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "stores = [[[\n");
        assert!(shared_store_paths_in(&file).is_empty());
    }
}

/// A kit spec may end in `@ref`, naming the tag, branch or commit of the
/// kit's repository to install. Returns the spec without it, and the ref.
/// With no ref the kit follows its `main` branch.
pub fn split_kit_ref(spec: &str) -> (&str, Option<&str>) {
    match spec.split_once('@') {
        Some((kit, at)) if !at.is_empty() => (kit, Some(at)),
        Some((kit, _)) => (kit, None),
        None => (spec, None),
    }
}

/// Whether `name` can be a kit's short name: lowercase letters, digits and
/// single dashes, starting with a letter and not ending in a dash
/// (`soul`, `git-lex`). The name becomes a folder under `.lex/ontology/`
/// and a part of every key the kit's documents carry.
pub fn is_kit_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.ends_with('-')
        && !name.contains("--")
}

#[cfg(test)]
mod base_kit_tests {
    use super::*;

    #[test]
    fn the_base_kit_is_the_one_repo_yml_names_else_the_default() {
        let root = std::env::temp_dir().join(format!("git-lex-base-kit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".lex")).unwrap();
        let yml = root.join(".lex").join("repo.yml");

        std::fs::write(&yml, "name: x\nkit: repolex-ai/git-lex-kit-soul\n").unwrap();
        assert_eq!(base_kit_spec(&root), BASE_KIT);
        assert!(is_base_kit(&root, "base"));
        assert!(is_base_kit(&root, "subtexture-org/git-lex-kit-base@v1.0.0"));
        assert!(is_base_kit(&root, "repolex-ai/git-lex-kit-base@v1.0.0"));
        assert!(!is_base_kit(&root, "soul"));
        assert_eq!(installed_kit_specs(&root)[0], BASE_KIT);

        // Held at a ref: still the base kit, and listed as written.
        std::fs::write(&yml, "name: x\nkit: repolex-ai/git-lex-kit-soul\nbase_kit: repolex-ai/git-lex-kit-base@v0.1.0\n").unwrap();
        assert!(is_base_kit(&root, BASE_KIT));
        assert_eq!(installed_kit_specs(&root)[0], "repolex-ai/git-lex-kit-base@v0.1.0");

        // A fork: the default is then not this repository's base kit.
        std::fs::write(&yml, "name: x\nkit: repolex-ai/git-lex-kit-soul\nbase_kit: acme/their-base\n").unwrap();
        assert!(is_base_kit(&root, "acme/their-base@main"));
        assert!(!is_base_kit(&root, BASE_KIT));
        assert_eq!(installed_kit_specs(&root), vec!["acme/their-base", "repolex-ai/git-lex-kit-soul"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod kit_name_tests {
    use super::is_kit_name;

    #[test]
    fn a_kit_name_is_a_lowercase_word_with_single_dashes() {
        for good in ["soul", "git-lex", "copia2", "a"] {
            assert!(is_kit_name(good), "{good}");
        }
        for bad in ["", "Soul", "2soul", "-soul", "soul-", "so--ul", "so ul", "so/ul", "so.ul", "soul@v1"] {
            assert!(!is_kit_name(bad), "{bad}");
        }
    }
}

/// The `name:` an installed kit declares in its kit.yml, when it is usable
/// as a short name. A name once read is kept for the life of the process.
fn declared_kit_name(org: &str, repo: &str) -> Option<String> {
    static NAMES: std::sync::Mutex<Vec<(PathBuf, String)>> = std::sync::Mutex::new(Vec::new());
    let kit_yml = existing_kit_dir(&find_git_root()?, org, repo).join("kit.yml");
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, name)) = names.iter().find(|(path, _)| *path == kit_yml) {
        return Some(name.clone());
    }
    let text = std::fs::read_to_string(&kit_yml).ok()?;
    let name = text.lines().find_map(|l| l.strip_prefix("name:")).map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string())?;
    if !is_kit_name(&name) {
        return None;
    }
    names.push((kit_yml, name.clone()));
    Some(name)
}

/// Resolve a kit spec into (org, repo, short_name). Accepts either a short
/// form (`soul`) which is sugar for `subtexture-org/git-lex-kit-{name}`, or a
/// full `org/repo` form. Legacy `repolex-ai/git-lex-kit-*` entries resolve to
/// `subtexture-org` so existing `.lex/repo.yml` files continue working across
/// the organization move. A trailing `@ref` is not part of any of the three.
///
/// The short name of a kit given as `org/repo` is the `name:` in its
/// kit.yml once the kit is installed in this repository, so a fork may
/// carry any repository name and still be the kit it is a fork of. Before
/// it is installed, and for a kit.yml with no usable name, it is the
/// repository name without its `git-lex-kit-` prefix.
pub fn resolve_kit_spec(spec: &str) -> (String, String, String) {
    let (spec, _) = split_kit_ref(spec);
    if let Some((raw_org, repo)) = spec.split_once('/') {
        let org = if raw_org == LEGACY_KIT_GITHUB_ORG && repo.starts_with("git-lex-kit-") {
            KIT_GITHUB_ORG
        } else {
            raw_org
        };
        let short = declared_kit_name(org, repo)
            .unwrap_or_else(|| repo.strip_prefix("git-lex-kit-").unwrap_or(repo).to_string());
        (org.to_string(), repo.to_string(), short)
    } else {
        (
            KIT_GITHUB_ORG.to_string(),
            format!("git-lex-kit-{}", spec),
            spec.to_string(),
        )
    }
}

/// The default base kit. Every git-lex repo has a base kit installed; this
/// is the one it is unless `.lex/repo.yml` names another under `base_kit:`.
pub const BASE_KIT: &str = "subtexture-org/git-lex-kit-base";

/// The base kit of the repository at `root`, as written: `base_kit:` from
/// `.lex/repo.yml` (a fork of the base kit, or the base kit held at a ref),
/// else the default.
pub fn base_kit_spec(root: &std::path::Path) -> String {
    match RepoYml::load(root).base_kit.as_deref().map(str::trim) {
        Some(spec) if !spec.is_empty() => spec.to_string(),
        _ => BASE_KIT.to_string(),
    }
}

/// Whether `spec` names the base kit of the repository at `root`, whatever
/// ref either carries.
pub fn is_base_kit(root: &std::path::Path, spec: &str) -> bool {
    let ((org, repo, _), (base_org, base_repo, _)) = (resolve_kit_spec(spec), resolve_kit_spec(&base_kit_spec(root)));
    org == base_org && repo == base_repo
}

/// The folder under `.lex/ontology/` the base kit's vocabulary lives in. Every
/// other kit's folder is its short name (`soul`, `copia`).
pub const BASE_ONTOLOGY_FOLDER: &str = "git-lex";

/// The second folder the base kit ships: the Subtexture base ontology, shared
/// word for word with Pan and ravel. git-lex's own terms
/// are declared in `git-lex/` as subclasses and equivalents of these, and
/// git-lex keeps writing its own spellings. A repo whose installed base kit
/// lacks the folder simply has none, and nothing changes for it.
pub const SUBTEXTURE_ONTOLOGY_FOLDER: &str = "subtexture";

/// Every ontology folder the base kit owns.
pub const BASE_ONTOLOGY_FOLDERS: [&str; 2] = [BASE_ONTOLOGY_FOLDER, SUBTEXTURE_ONTOLOGY_FOLDER];

/// Which kits are installed in this repo. `.lex/repo.yml` is the ONLY answer
/// (per goodlux, #17): the base kit, then `kit:`, then
/// `optional_kits:` sorted. What happens to sit on disk is never consulted.
pub fn installed_kit_specs(root: &std::path::Path) -> Vec<String> {
    let ry = RepoYml::load(root);
    let mut all = vec![base_kit_spec(root)];
    let mut rest: Vec<String> = ry.optional_kits.clone();
    rest.sort();
    for spec in ry.domain_kit().into_iter().chain(rest) {
        let (org, repo, _) = resolve_kit_spec(&spec);
        let seen = all.iter().any(|k| {
            let (o, r, _) = resolve_kit_spec(k);
            o == org && r == repo
        });
        if !seen {
            all.push(spec);
        }
    }
    all
}

/// The ontology folder of every installed kit, as (folder name, path), sorted
/// by name. THE one reader of `.lex/ontology/` membership: a folder left
/// behind by a removed kit is not in repo.yml, so it is not here, so nothing
/// reads it.
pub fn installed_ontology_dirs(root: &std::path::Path) -> Vec<(String, PathBuf)> {
    let ont_root = crate::layout::ontology_dir(root);
    let mut out: Vec<(String, PathBuf)> = installed_kit_specs(root)
        .iter()
        .flat_map(|spec| {
            if is_base_kit(root, spec) {
                BASE_ONTOLOGY_FOLDERS.iter().map(|f| f.to_string()).collect()
            } else {
                vec![resolve_kit_spec(spec).2]
            }
        })
        .map(|name| (name.clone(), ont_root.join(&name)))
        .filter(|(_, dir)| dir.is_dir())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The ontology folder for one kit, named the way callers name kits: a spec
/// or a short name (`repolex-ai/git-lex-kit-soul`, `soul`, `git-lex`). None
/// when repo.yml does not list that kit, whatever is on disk.
pub fn installed_kit_ontology_dir(root: &std::path::Path, kit: &str) -> Option<PathBuf> {
    let (_, _, folder) = resolve_kit_spec(kit);
    installed_ontology_dirs(root).into_iter().find(|(name, _)| *name == folder).map(|(_, dir)| dir)
}

/// Does repo.yml list this kit (spec or short name) as installed?
pub fn is_kit_installed(root: &std::path::Path, kit: &str) -> bool {
    let (_, _, short) = resolve_kit_spec(kit);
    BASE_ONTOLOGY_FOLDERS.contains(&short.as_str())
        || installed_kit_specs(root).iter().any(|k| resolve_kit_spec(k).2 == short)
}

/// Every file under the installed kits' ontology folders, recursive, sorted.
pub fn installed_ontology_files(root: &std::path::Path) -> Vec<PathBuf> {
    fn walk(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for e in entries.filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_dir() { walk(&p, out) } else { out.push(p) }
        }
    }
    let mut out = Vec::new();
    for (_, dir) in installed_ontology_dirs(root) {
        walk(&dir, &mut out);
    }
    out.sort();
    out
}

fn is_shapes_ttl(p: &std::path::Path) -> bool {
    p.file_name().is_some_and(|n| n.to_string_lossy().ends_with("-shapes.ttl"))
}

/// Installed vocabulary TTLs: every `.ttl` that is not a GENERATED
/// `*-shapes.ttl` (derived output, not vocabulary).
pub fn installed_vocabulary_ttls(root: &std::path::Path) -> Vec<PathBuf> {
    installed_ontology_files(root)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|x| x == "ttl") && !is_shapes_ttl(p))
        .collect()
}

/// Installed generated shape files (`*-shapes.ttl`).
pub fn installed_shape_files(root: &std::path::Path) -> Vec<PathBuf> {
    installed_ontology_files(root).into_iter().filter(|p| is_shapes_ttl(p)).collect()
}

/// On-disk directory for an installed kit: returns `.lex/kit/{org}/{repo}/`
/// when present (or as the default destination when neither exists), falling
/// back to `.lex/kit/repolex-ai/{repo}/` for repositories that have not yet
/// run `git lex kit-update` since the `subtexture-org` move.
pub fn existing_kit_dir(root: &std::path::Path, org: &str, repo: &str) -> PathBuf {
    let primary = crate::layout::kit_dir(root, org, repo);
    if !primary.exists() && org == KIT_GITHUB_ORG && repo.starts_with("git-lex-kit-") {
        let legacy = crate::layout::kit_dir(root, LEGACY_KIT_GITHUB_ORG, repo);
        if legacy.exists() {
            return legacy;
        }
    }
    primary
}

/// Remove the copy of a kit left under `.lex/kit/repolex-ai/` from before the
/// `subtexture-org` move. Called once the kit is in its own folder, so the
/// repository keeps one copy of each kit and nobody reads a stale one.
pub fn remove_legacy_kit_dir(root: &std::path::Path, org: &str, repo: &str) -> std::io::Result<()> {
    if org != KIT_GITHUB_ORG || !repo.starts_with("git-lex-kit-") {
        return Ok(());
    }
    let legacy = crate::layout::kit_dir(root, LEGACY_KIT_GITHUB_ORG, repo);
    if legacy.exists() {
        std::fs::remove_dir_all(&legacy)?;
        if let Some(org_dir) = legacy.parent() {
            // Only when empty: a kit of another name may still be there.
            let _ = std::fs::remove_dir(org_dir);
        }
    }
    Ok(())
}

/// Install dir for a given kit spec, relative to the repo root.
/// `.lex/kit/{org}/{repo}/` (with legacy `repolex-ai` on-disk fallback).
pub fn kit_install_dir_for_spec(root: &std::path::Path, spec: &str) -> PathBuf {
    let (org, repo, _) = resolve_kit_spec(spec);
    existing_kit_dir(root, &org, &repo)
}

/// THE canonical install path for a static kit's ontology TTL, relative to the
/// repo root: `.lex/ontology/{short}/{short}.ttl`.
///
/// This is a CONTRACT, not a guess. A static kit ships `ontology/{short}/{short}.ttl`
/// and `git lex kit` copies that subtree verbatim into `.lex/ontology/`, so this is
/// exactly where the file lands (see `kit.rs` install dest + `find_kit_ttl` primary
/// tier — both MUST agree with this function by construction). Downstream consumers
/// (e.g. Pool's `locate_kit_copia_ontology`) may rely on this path ALONE; the
/// `.lex/kit/{org}/{repo}/` and `{Short}/.kit/` layouts are legacy and are swept
/// forward by `git lex kit-update`.
///
/// Pinned by `canonical_kit_ontology_path_is_stable` — if this formula ever changes,
/// that test breaks loudly so the move is deliberate (and consumers get re-notified)
/// rather than silent. (#8: a path that moves forces every consumer to carry a
/// fallback chain. One pinned path avoids that.)
pub fn canonical_kit_ontology_path(root: &std::path::Path, spec: &str) -> PathBuf {
    let (_, _, short) = resolve_kit_spec(spec);
    crate::layout::lex_dir(root)
        .join("ontology")
        .join(&short)
        .join(format!("{short}.ttl"))
}

/// Turn a SPARQL parse failure into a sentence, when the failure is an unbound
/// prefix.
///
/// The parser's own message for this is a five-line dump of unicode character
/// classes with the phrase "Prefix not found" buried mid-list, so it reads like
/// a syntax error in the user's own query, when the prefix is simply not
/// bound: the raw message points the reader at the wrong thing.
///
/// Returns `None` when the error is not an unbound prefix, so the raw parser
/// message still surfaces for everything else. A wrong explanation would be
/// worse than the dump.
pub fn explain_unbound_prefix(prefixed_query: &str, err: &str) -> Option<String> {
    if !err.contains("Prefix not found") {
        return None;
    }

    // What the injected block actually bound.
    let mut declared: Vec<String> = Vec::new();
    for line in prefixed_query.lines() {
        let t = line.trim_start();
        // `?` here would abandon the whole explanation the moment a line is
        // not a PREFIX line — which is every query body. Skip, never bail.
        let Some(rest) = t.strip_prefix("PREFIX ").or_else(|| t.strip_prefix("prefix ")) else {
            continue;
        };
        if let Some(name) = rest.split(':').next() {
            let name = name.trim();
            if !name.is_empty() {
                declared.push(name.to_string());
            }
        }
    }

    // Prefixes the query USES, skipping IRIs, strings, and the PREFIX lines.
    let body: String = prefixed_query
        .lines()
        .skip_while(|l| {
            let t = l.trim_start();
            t.starts_with("PREFIX ") || t.starts_with("prefix ")
        })
        .collect::<Vec<_>>()
        .join("\n");

    let mut used: Vec<String> = Vec::new();
    let b: Vec<char> = body.chars().collect();
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            // Skip a full IRI — its colons are not prefixes.
            '<' => { while i < b.len() && b[i] != '>' { i += 1; } }
            // Skip a literal.
            '"' => { i += 1; while i < b.len() && b[i] != '"' { i += 1; } }
            ch if ch.is_alphabetic() || ch == '_' => {
                let start = i;
                while i < b.len() && (b[i].is_alphanumeric() || b[i] == '_' || b[i] == '-') {
                    i += 1;
                }
                // A prefixed name is name:local — a bare trailing colon is not.
                if i < b.len() && b[i] == ':' {
                    let after = b.get(i + 1).copied().unwrap_or(' ');
                    if after.is_alphanumeric() || after == '_' {
                        let name: String = b[start..i].iter().collect();
                        if !used.contains(&name) {
                            used.push(name);
                        }
                    }
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }

    let unbound: Vec<String> = used
        .into_iter()
        .filter(|u| !declared.contains(u))
        .collect();
    if unbound.is_empty() {
        return None;
    }

    declared.sort();
    declared.dedup();
    let names = unbound
        .iter()
        .map(|u| format!("{}:", u))
        .collect::<Vec<_>>()
        .join(", ");
    let available = declared
        .iter()
        .map(|d| format!("{}:", d))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "unknown prefix {} — nothing is bound to it in this repo.\n\
         Fix, pick one: (a) add `PREFIX {}: <...>` to the query; (b) use the full \
         IRI in <angle brackets>; (c) if it belongs to a kit you expected to have, \
         run `git lex kit-update` — prefixes are bound from the ontologies actually \
         installed under .lex/ontology/.\n\
         Bound here: {}",
        names,
        unbound[0],
        available
    ))
}

/// The `PREFIX name: <ns>` binding for one installed kit, read from the kit's
/// installed shapes file — the runtime source of truth, not a guess.
///
/// Falls back to the conventional namespace when a kit ships no declaration,
/// so a kit that is installed but declares nothing still gets a usable prefix
/// rather than silently none.
fn kit_prefix_binding(root: &std::path::Path, spec: &str) -> Option<(String, String)> {
    let (_, _, short) = resolve_kit_spec(spec);
    let shapes_path =
        crate::layout::kit_ontology_dir(root, &short).join(format!("{}-shapes.ttl", short));
    if let Ok(ttl) = fs::read_to_string(&shapes_path)
        && let Some((pname, ns)) = extract_kit_prefix(&ttl, &short) {
            return Some((format!("{}:", pname), ns));
        }
    Some((format!("{}:", short), conventional_kit_namespace(&short)))
}

/// Auto-inject SPARQL prefixes into a query string. Adds standard prefixes
/// (git-lex:, git2:, git:, md:, fm:, rdf:, rdfs:, owl:, xsd:) plus the
/// kit prefix if one is configured.
pub fn add_prefixes(query: &str) -> String {
    add_prefixes_at(find_git_root().as_deref(), query)
}

/// Every prefix binding this repo answers to, as raw (name-with-colon,
/// namespace) pairs: the standard set first, then each declared-and-installed
/// kit's binding. The ONE source both the query prefix injector and the
/// export-index spine draw from, so they cannot drift.
pub fn prefix_bindings_at(root: Option<&std::path::Path>) -> Vec<(String, String)> {
    // Read kit from repo.yml, then pull the kit's prefix+namespace from its
    // installed SHACL shapes file (the runtime source of truth). Shapes live
    // at .lex/ontology/{short}/{short}-shapes.ttl.
    // EVERY installed kit, not just the domain one. With only the domain kit
    // bound, a repo whose content is mostly copia documents, with copia
    // installed as an OPTIONAL kit, could not parse the most natural first
    // query, `?s a copia:Place`. The help text promises that common prefixes
    // are injected automatically. Which kit slot a vocabulary occupies is
    // bookkeeping; it has nothing to do with how likely someone is to type
    // its prefix.
    //
    // The ONTOLOGY namespace is what gets bound, because that is what a
    // prefixed name means here: `copia:Place` is the class. Instances live
    // under a second namespace (.../copia/Place/some-place) and are NOT
    // given a prefix — that split is a known open question, not a thing to
    // deepen by minting a second binding for it.
    // Bind a kit's prefix when the repo DECLARES it and the ontology is
    // actually INSTALLED. Both halves are load-bearing:
    //
    // - Domain kit only leaves an optional kit's prefix unbound (above).
    // - Disk only would bind a kit forever after it is removed, wherever
    //   its `.lex/ontology/<short>/` folder is left behind.
    //
    // Declared-and-installed handles both, plus the case where a declared kit
    // is not installed yet: no prefix is advertised for a vocabulary that is
    // not there to answer.
    let mut kit_prefixes: Vec<(String, String)> = Vec::new();
    if let Some(r) = root {
        // The base kit's prefixes are the fixed defaults below.
        for spec in installed_kit_specs(r).into_iter().filter(|k| !is_base_kit(r, k)) {
            let (_, _, short) = resolve_kit_spec(&spec);
            // A declared kit with no ontology on disk contributes nothing.
            if installed_kit_ontology_dir(r, &spec).is_none() {
                continue;
            }
            if let Some(binding) = kit_prefix_binding(r, &short)
                && !kit_prefixes.iter().any(|(name, _)| name == &binding.0) {
                    kit_prefixes.push(binding);
                }
        }
    }

    let mut defaults = vec![
        ("git:".to_string(), "https://subtexture.org/ontology/git-lex/git/".to_string()),
        ("git-lex:".to_string(), "https://subtexture.org/ontology/git-lex/".to_string()),
        ("git2:".to_string(), "https://subtexture.org/ontology/git-lex/git2/".to_string()),
        ("md:".to_string(), "https://subtexture.org/ontology/git-lex/md/".to_string()),
        ("fm:".to_string(), "https://subtexture.org/ontology/git-lex/fm/".to_string()),
        ("subtexture:".to_string(), "https://subtexture.org/ontology/subtexture/".to_string()),
        ("rdf:".to_string(), "http://www.w3.org/1999/02/22-rdf-syntax-ns#".to_string()),
        ("rdfs:".to_string(), "http://www.w3.org/2000/01/rdf-schema#".to_string()),
        ("owl:".to_string(), "http://www.w3.org/2002/07/owl#".to_string()),
        ("xsd:".to_string(), "http://www.w3.org/2001/XMLSchema#".to_string()),
    ];
    defaults.extend(kit_prefixes);
    defaults
}

/// [`add_prefixes`] anchored to an EXPLICIT repo root instead of the process
/// cwd — the form a multi-repo server (Syrinx) must use so each request gets
/// the prefixes of the soul it landed on, never the server's own cwd.
pub fn add_prefixes_at(root: Option<&std::path::Path>, query: &str) -> String {
    let defaults: Vec<(String, String)> = prefix_bindings_at(root)
        .into_iter()
        .map(|(name, ns)| (name.clone(), format!("PREFIX {} <{}>", name, ns)))
        .collect();
    // FIXME: prefix detection is naive substring match —
    // a query using a literal that happens to contain "git:" pulls in
    // unwanted PREFIXes. Harmless (an unused PREFIX changes nothing) but
    // sloppy; match on a word boundary if it ever bites.
    let upper = query.to_uppercase();
    let mut prefix_block = String::new();
    for (short, full) in &defaults {
        if query.contains(short) && !upper.contains(&format!("PREFIX {}", short.to_uppercase())) {
            prefix_block.push_str(full);
            prefix_block.push('\n');
        }
    }
    if !upper.contains("PREFIX") {
        for (_, full) in &defaults {
            prefix_block.push_str(full);
            prefix_block.push('\n');
        }
    }
    format!("{}{}", prefix_block, query)
}


// ─── W3C SPARQL query surface ────────────────────────────────────────────────
// Shared machinery for every SPARQL surface: term serialization
// (term_to_json), the W3C SELECT envelope (solutions_to_w3c_json), and
// parse/execute (eval_query / eval_query_union). The SURFACES deliberately
// differ in dataset semantics — `git lex query` and the viz set the default
// graph to the union of all graphs (exploration), while the protocol
// endpoint (`git lex serve sparql`) keeps standard W3C semantics; the viz
// also emits its own simplified payload for the UI. But they all assemble
// through these one-per-job functions, so the shapes can't drift between
// two SPARQL paths.

/// One RDF term → W3C SPARQL 1.1 Query Results JSON object.
pub fn term_to_json(term: &oxigraph::model::Term) -> serde_json::Value {
    use oxigraph::model::Term;
    match term {
        Term::NamedNode(n) => serde_json::json!({
            "type": "uri",
            "value": n.as_str(),
        }),
        Term::BlankNode(b) => serde_json::json!({
            "type": "bnode",
            "value": b.as_str(),
        }),
        Term::Literal(l) => {
            let mut obj = serde_json::Map::new();
            obj.insert("type".to_string(), serde_json::Value::String("literal".to_string()));
            obj.insert("value".to_string(), serde_json::Value::String(l.value().to_string()));
            if let Some(lang) = l.language() {
                obj.insert("xml:lang".to_string(), serde_json::Value::String(lang.to_string()));
            } else {
                let dt = l.datatype().as_str();
                // W3C convention: only emit datatype if it's not the implicit xsd:string.
                if dt != "http://www.w3.org/2001/XMLSchema#string" {
                    obj.insert("datatype".to_string(), serde_json::Value::String(dt.to_string()));
                }
            }
            serde_json::Value::Object(obj)
        }
        // Not standard SPARQL JSON — RDF 1.2 triple terms. Emit as a nested
        // object with a "triple" type so consumers can detect and parse.
        Term::Triple(t) => serde_json::json!({
            "type": "triple",
            "value": {
                "subject": term_to_json_subject(&t.subject),
                "predicate": term_to_json(&oxigraph::model::Term::NamedNode(t.predicate.clone())),
                "object": term_to_json(&t.object),
            },
        }),
    }
}

/// Subject terms in this oxigraph version are `NamedOrBlankNode` — no
/// quoted-triple subjects yet. (RDF 1.2 triple terms are supported as
/// objects only.)
pub fn term_to_json_subject(subj: &oxigraph::model::NamedOrBlankNode) -> serde_json::Value {
    use oxigraph::model::{NamedOrBlankNode, Term};
    match subj {
        NamedOrBlankNode::NamedNode(n) => term_to_json(&Term::NamedNode(n.clone())),
        NamedOrBlankNode::BlankNode(b) => term_to_json(&Term::BlankNode(b.clone())),
    }
}

/// Outcome of a W3C protocol query, tagged with the correct media type.
pub enum W3cQueryOutcome {
    /// SELECT — `application/sparql-results+json`.
    Solutions(serde_json::Value),
    /// ASK — `application/sparql-results+json`.
    Boolean(serde_json::Value),
    /// CONSTRUCT/DESCRIBE — `application/n-triples`.
    Graph(String),
}

#[derive(Debug)]
pub enum W3cQueryError {
    /// Malformed query — the CALLER's error (HTTP 400).
    Parse(String),
    /// Evaluation failure — the STORE's error (HTTP 500).
    Eval(String),
}

/// Run `query` against `store` with the standard prefix prologue, producing
/// W3C-shaped results under STANDARD SPARQL dataset semantics — a bare
/// `?s ?p ?o` reads exactly the default graph. (There is no
/// union-default-graph switch here: against the persistent store a union
/// would merge stale sync vintages into every answer. `git lex query`'s live
/// in-memory view keeps its own union by design — that door is the
/// git-to-RDF passthrough over its own freshly-built graphs.)
pub fn w3c_query(store: &Store, query: &str) -> Result<W3cQueryOutcome, W3cQueryError> {
    w3c_query_at(find_git_root().as_deref(), store, query)
}

/// [`w3c_query`] anchored to an explicit repo root (multi-repo servers).
pub fn w3c_query_at(
    root: Option<&std::path::Path>,
    store: &Store,
    query: &str,
) -> Result<W3cQueryOutcome, W3cQueryError> {
    w3c_query_with(root, store, query, false)
}

/// [`w3c_query_at`] with the default graph set to the UNION of every named
/// graph, so a pattern with no GRAPH clause sees the whole store. This is
/// what gitlexd serves: the store keeps its data in named graphs, and the
/// strict W3C default (an empty default graph) returns zero rows to every
/// query that does not know that (per goodlux).
pub fn w3c_query_union_at(
    root: Option<&std::path::Path>,
    store: &Store,
    query: &str,
) -> Result<W3cQueryOutcome, W3cQueryError> {
    w3c_query_with(root, store, query, true)
}

fn w3c_query_with(
    root: Option<&std::path::Path>,
    store: &Store,
    query: &str,
    union: bool,
) -> Result<W3cQueryOutcome, W3cQueryError> {
    let prefixed = add_prefixes_at(root, query);
    let results = if union {
        // What gitlexd serves: the public view (see `public_query`).
        public_query(root, store, &prefixed)?
    } else {
        // No SERVICE calls: oxigraph would otherwise send a SERVICE pattern
        // over HTTP to whatever IRI the query names.
        oxigraph::sparql::SparqlEvaluator::new()
            .without_default_http_service_handler()
            .parse_query(&prefixed)
            .map_err(|e| W3cQueryError::Parse(e.to_string()))?
            .on_store(store)
            .execute()
            .map_err(|e| W3cQueryError::Eval(service_hint(e.to_string())))?
    };
    // Evaluation is lazy: a failure (a SERVICE, say) surfaces while the
    // rows are read, so the hint is applied on that path too.
    match results {
        oxigraph::sparql::QueryResults::Solutions(solutions) => Ok(W3cQueryOutcome::Solutions(
            solutions_to_w3c_json(solutions).map_err(|e| W3cQueryError::Eval(service_hint(e)))?,
        )),
        oxigraph::sparql::QueryResults::Boolean(b) => Ok(W3cQueryOutcome::Boolean(
            serde_json::json!({ "head": {}, "boolean": b }),
        )),
        oxigraph::sparql::QueryResults::Graph(triples) => {
            let mut out = String::new();
            for t in triples {
                let t = t.map_err(|e| W3cQueryError::Eval(service_hint(e.to_string())))?;
                out.push_str(&t.to_string());
                out.push_str(" .\n");
            }
            Ok(W3cQueryOutcome::Graph(out))
        }
    }
}

/// A query that names a SERVICE is asking to cross stores. git-lex does not
/// evaluate other stores in process; the one line says where to take it.
pub fn service_hint(e: String) -> String {
    if e.to_ascii_lowercase().contains("service") {
        format!(
            "{e} — git-lex answers for its own store only; a query across stores (pan, ravel) goes to Syrinx: \
             `syrinx query '<soul/Query/name>'` runs a stored one"
        )
    } else {
        e
    }
}

/// SELECT solutions → the W3C SPARQL 1.1 Query Results JSON envelope
/// (`{"head":{"vars":[…]},"results":{"bindings":[…]}}`). ONE assembler for
/// the protocol endpoint and the CLI's `--json` output, so the envelope
/// shape can't drift between them (per-term serialization is
/// shared via `term_to_json`). A per-solution error aborts with
/// `Err` — a partial result must never present as a complete one.
pub fn solutions_to_w3c_json(
    solutions: oxigraph::sparql::QuerySolutionIter<'_>,
) -> Result<serde_json::Value, String> {
    let vars: Vec<String> = solutions
        .variables()
        .iter()
        .map(|v| v.as_str().to_string())
        .collect();
    let mut bindings = Vec::new();
    for sol in solutions {
        let sol = sol.map_err(|e| e.to_string())?;
        let mut row = serde_json::Map::new();
        for var in &vars {
            if let Some(term) = sol.get(var.as_str()) {
                row.insert(var.clone(), term_to_json(term));
            }
        }
        bindings.push(serde_json::Value::Object(row));
    }
    Ok(serde_json::json!({
        "head": { "vars": vars },
        "results": { "bindings": bindings },
    }))
}

/// The `optional_kits:` list from a repo.yml (serve + kit commands).
pub fn read_repo_yml_optional_kits(path: &std::path::Path) -> Vec<String> {
    RepoYml::load_path(path).optional_kits
}


#[cfg(test)]
mod split_frontmatter_tests {
    use super::split_frontmatter;

    /// PIN: ONE fence rule for the whole crate. LF and CRLF
    /// openers both parse; the closer is a line that is exactly `---`;
    /// no opener or an unterminated fence means no frontmatter.
    #[test]
    fn one_fence_rule_for_every_consumer() {
        // LF
        let (fm, body) = split_frontmatter("---\nkey: v\n---\nbody\n");
        assert_eq!(fm, Some("key: v\n"));
        assert_eq!(body, "body\n");
        // CRLF opener — the case a naive `---\n` scanner rejects.
        let (fm, body) = split_frontmatter("---\r\nkey: v\r\n---\r\nbody");
        assert_eq!(fm, Some("key: v\r\n"));
        assert_eq!(body, "body");
        // Closer at EOF without trailing newline.
        let (fm, body) = split_frontmatter("---\nkey: v\n---");
        assert_eq!(fm, Some("key: v\n"));
        assert_eq!(body, "");
        // No opener.
        assert_eq!(split_frontmatter("plain text"), (None, "plain text"));
        // Opener but no closer: a doc that tried to fence and failed has
        // NO frontmatter — callers that must be loud check the opener.
        assert_eq!(
            split_frontmatter("---\nkey: v\nbody"),
            (None, "---\nkey: v\nbody")
        );
        // A `----` divider is NOT a closer (exact-line fence rule).
        assert_eq!(
            split_frontmatter("---\nkey: v\n----\nx").0,
            None
        );
    }
}

#[cfg(test)]
mod frontmatter_duplicate_key_tests {
    use super::*;

    #[test]
    fn repeated_key_is_rejected_and_names_the_key() {
        let yaml = "copia.Outfit.outfitId: \"abyssal-drift\"\n\
                    copia.Outfit.includesItemId: \"abyssal-veil\"\n\
                    copia.Outfit.includesItemId: \"lumen-strand\"\n";
        let err = parse_frontmatter_map(yaml).unwrap_err();
        assert!(err.contains("copia.Outfit.includesItemId"), "{}", err);
        // The whole point of the message: it shows the fix, spelled out
        // with the author's own key.
        assert!(err.contains("copia.Outfit.includesItemId:\n      - \"first value\""), "{}", err);
    }

    #[test]
    fn every_repeated_key_is_listed_not_just_the_first() {
        // serde_yaml stops at the first duplicate; the reporting scan exists
        // so an author fixes all of them in one pass instead of meeting the
        // next one on every re-save.
        let yaml = "a: 1\nb: 2\na: 3\nb: 4\nc: 5\n";
        let err = parse_frontmatter_map(yaml).unwrap_err();
        assert!(err.contains("2 keys: a, b"), "{}", err);
        assert!(!err.contains("a, b, c"), "unrepeated key should not be named: {}", err);
    }

    #[test]
    fn the_list_form_is_accepted() {
        // The form the error message teaches has to actually work.
        let yaml = "copia.Outfit.includesItemId:\n  - \"abyssal-veil\"\n  - \"lumen-strand\"\n";
        let map = parse_frontmatter_map(yaml).unwrap();
        let v = map.get(serde_yaml::Value::String("copia.Outfit.includesItemId".into())).unwrap();
        assert_eq!(v.as_sequence().unwrap().len(), 2);
    }

    #[test]
    fn nested_duplicate_is_rejected_too() {
        // serde_yaml rejects at every depth; the top-level scan finds
        // nothing here, so the message falls back to serde's own — which
        // still carries the key, line and column.
        let yaml = "outer:\n  inner: 1\n  inner: 2\n";
        let err = parse_frontmatter_map(yaml).unwrap_err();
        assert!(err.contains("duplicate entry"), "{}", err);
    }

    #[test]
    fn clean_frontmatter_parses_in_authored_order() {
        // Mapping (unlike a HashMap) keeps declaration
        // order, so anything downstream that iterates is deterministic.
        let yaml = "soul.Journal.journalId: \"day-58\"\nsoul.Journal.soulDay: 58\n";
        let map = parse_frontmatter_map(yaml).unwrap();
        let keys: Vec<&str> = map.keys().filter_map(|k| k.as_str()).collect();
        assert_eq!(keys, vec!["soul.Journal.journalId", "soul.Journal.soulDay"]);
    }

    #[test]
    fn malformed_yaml_still_reads_as_malformed() {
        let err = parse_frontmatter_map("key: [unclosed\n").unwrap_err();
        assert!(err.contains("malformed YAML frontmatter"), "{}", err);
    }

    #[test]
    fn the_reporting_scan_ignores_nested_comment_and_list_lines() {
        // A colon inside a block scalar or a list item is prose, not a key —
        // counting those would name keys that were never repeated.
        let yaml = "note: |\n  first: thing\n  first: thing\n# first: thing\nitems:\n  - first: thing\n  - first: thing\n";
        assert!(repeated_top_level_keys(yaml).is_empty());
    }
}

#[cfg(test)]
mod service_tests {
    use super::*;

    /// A SERVICE pattern is never sent anywhere: it fails in process, and
    /// the error says where cross-store questions go.
    #[test]
    fn a_service_pattern_stays_on_the_machine_and_names_syrinxd() {
        let store = Store::new().unwrap();
        let q = "SELECT ?s WHERE { SERVICE <https://subtexture.org/ontology/pan/> { ?s ?p ?o } }";
        for outcome in [w3c_query_at(None, &store, q), w3c_query_union_at(None, &store, q)] {
            match outcome {
                Err(W3cQueryError::Eval(e)) => {
                    assert!(e.contains("not supported"), "{e}");
                    assert!(e.contains("Syrinx"), "{e}");
                }
                other => panic!("expected an evaluation error, got {:?}", other.is_ok()),
            }
        }
        // `git lex direct` runs through this one: it refuses the same way,
        // and never sends the pattern over HTTP.
        let direct = eval_query_union_at(None, &store, q).and_then(|r| match r {
            oxigraph::sparql::QueryResults::Solutions(rows) => {
                for row in rows {
                    row.map_err(|e| W3cQueryError::Eval(service_hint(e.to_string())))?;
                }
                Ok(())
            }
            _ => Ok(()),
        });
        match direct {
            Err(W3cQueryError::Eval(e)) => assert!(e.contains("not supported") && e.contains("Syrinx"), "{e}"),
            other => panic!("expected an evaluation error, got {:?}", other.is_ok()),
        }
    }
}

#[cfg(test)]
mod w3c_query_tests {
    use super::*;
    use oxigraph::model::{GraphName, Literal, NamedNode, Quad};

    fn store_with_one_fact() -> Store {
        let store = Store::new().unwrap();
        store.insert(Quad::new(
            NamedNode::new("https://subtexture.org/soul/Memory/x.md").unwrap(),
            NamedNode::new("https://subtexture.org/ontology/git-lex/fm/title").unwrap(),
            Literal::new_simple_literal("hello"),
            GraphName::NamedNode(NamedNode::new("https://subtexture.org/git-lex/NamedGraph/now").unwrap()),
        ).as_ref()).unwrap();
        store
    }

    #[test]
    fn select_produces_w3c_bindings() {
        let store = store_with_one_fact();
        match w3c_query(&store, "SELECT ?s ?o WHERE { GRAPH <https://subtexture.org/git-lex/NamedGraph/now> { ?s ?p ?o } }").unwrap() {
            W3cQueryOutcome::Solutions(v) => {
                assert_eq!(v["head"]["vars"], serde_json::json!(["s", "o"]));
                let b = &v["results"]["bindings"][0];
                assert_eq!(b["s"]["type"], "uri");
                assert_eq!(b["o"]["type"], "literal");
                assert_eq!(b["o"]["value"], "hello");
            }
            _ => panic!("expected solutions"),
        }
    }

    #[test]
    fn bare_pattern_reads_only_the_default_graph() {
        // Standard SPARQL dataset semantics (no union switch): a bare
        // pattern does NOT see named-graph facts — the
        // purpose-built default graph is what bare queries read.
        let store = store_with_one_fact();
        match w3c_query(&store, "ASK { ?s ?p \"hello\" }").unwrap() {
            W3cQueryOutcome::Boolean(v) => assert_eq!(v["boolean"], false),
            _ => panic!("expected boolean"),
        }
        // The same fact IS visible when the graph is named.
        match w3c_query(&store, "ASK { GRAPH <https://subtexture.org/git-lex/NamedGraph/now> { ?s ?p \"hello\" } }").unwrap() {
            W3cQueryOutcome::Boolean(v) => assert_eq!(v["boolean"], true),
            _ => panic!("expected boolean"),
        }
    }

    #[test]
    fn malformed_query_is_parse_error() {
        let store = Store::new().unwrap();
        match w3c_query(&store, "NOT SPARQL AT ALL") {
            Err(W3cQueryError::Parse(_)) => {}
            _ => panic!("expected Parse error (the 400 class)"),
        }
    }
}

#[cfg(test)]
mod kit_prefix_tests {
    use super::*;

    #[test]
    fn name_match_wins_over_declaration_order() {
        // copia.ttl declares git-lex: and soul: BEFORE its own copia: —
        // the kit's own prefix must win by NAME, not by position.
        let ttl = "@prefix git-lex: <https://subtexture.org/ontology/git-lex/> .\n\
                   @prefix soul:  <https://subtexture.org/ontology/kit/soul/> .\n\
                   @prefix copia: <https://subtexture.org/ontology/kit/copia/> .\n";
        assert_eq!(
            extract_kit_prefix(ttl, "copia"),
            Some(("copia".into(), "https://subtexture.org/ontology/kit/copia/".into()))
        );
    }

    #[test]
    fn migrated_namespace_is_followed() {
        // THE flip test: when a kit's TTL moves off the kit/ tier, every
        // consumer derives the new namespace with zero code changes.
        let ttl = "@prefix soul: <https://subtexture.org/ontology/soul/> .\n";
        assert_eq!(
            extract_kit_prefix(ttl, "soul"),
            Some(("soul".into(), "https://subtexture.org/ontology/soul/".into()))
        );
    }

    #[test]
    fn no_declaration_yields_none_boilerplate_ignored() {
        let ttl = "@prefix sh:  <http://www.w3.org/ns/shacl#> .\n\
                   @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
                   @prefix git-lex: <https://subtexture.org/ontology/git-lex/> .\n";
        assert_eq!(extract_kit_prefix(ttl, "soul"), None);
    }

    #[test]
    fn differing_prefix_name_falls_back_to_first_non_boilerplate() {
        let ttl = "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
                   @prefix myk: <https://example.org/vocab/> .\n";
        assert_eq!(
            extract_kit_prefix(ttl, "mykit"),
            Some(("myk".into(), "https://example.org/vocab/".into()))
        );
    }
}

#[cfg(test)]
mod kit_prefix_syntax_tests {
    use super::*;

    #[test]
    fn sparql_style_and_tab_separators_parse() {
        // All legal spellings of the same declaration (one the scanner
        // could not read would silently fall through to the conventional
        // fallback).
        for ttl in [
            "PREFIX soul: <https://subtexture.org/ontology/soul/> .\n",
            "prefix soul: <https://subtexture.org/ontology/soul/> .\n",
            "@prefix\tsoul: <https://subtexture.org/ontology/soul/> .\n",
            "@prefix  soul:  <https://subtexture.org/ontology/soul/> .\n",
        ] {
            assert_eq!(
                extract_kit_prefix(ttl, "soul"),
                Some(("soul".into(), "https://subtexture.org/ontology/soul/".into())),
                "failed on: {ttl:?}"
            );
        }
    }

    #[test]
    fn keyword_needs_a_separator() {
        assert_eq!(extract_kit_prefix("prefixsoul: <https://x.example/> .\n", "soul"), None);
    }
}

#[cfg(test)]
mod store_layout_tests {
    use super::*;

    // ---- open_store_read_only_at: the both-shapes read window ----

    fn tmp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gitlex-store-layout-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_only_open_falls_back_to_legacy_layout() {
        let root = tmp_root("fallback");
        // A repo whose store has not been migrated by a write command: store
        // still at .git/lex/oxigraph. Read-only paths (serve) must find it.
        let legacy = legacy_store_path_at(&root);
        fs::create_dir_all(&legacy).unwrap();
        drop(Store::open(&legacy).unwrap()); // real store, then release the lock
        assert!(
            open_store_read_only_at(&root).is_some(),
            "read-only open must fall back to the legacy layout"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn read_only_open_prefers_the_pocket() {
        let root = tmp_root("prefers-pocket");
        // Pocket present → it wins, legacy never consulted.
        let pocket = store_path_at(&root);
        fs::create_dir_all(&pocket).unwrap();
        drop(Store::open(&pocket).unwrap());
        assert!(open_store_read_only_at(&root).is_some());
        assert!(!legacy_store_path_at(&root).exists());
        fs::remove_dir_all(&root).ok();
    }
}

#[cfg(test)]
mod prefix_explanation_tests {
    use super::*;

    const DUMP: &str = "error at 11:35: expected one of Prefix not found, ['%'], ['.'], [':']";

    /// The whole point: name the prefix, and say what IS bound.
    #[test]
    fn names_the_unbound_prefix_and_lists_what_is_bound() {
        let q = "PREFIX soul: <https://subtexture.org/ontology/soul/>\nSELECT ?s WHERE { ?s a copia:Place }";
        let msg = explain_unbound_prefix(q, DUMP).expect("an unbound prefix must be explained");
        assert!(msg.contains("copia:"), "must name the offender:\n{msg}");
        assert!(msg.contains("soul:"), "must list what is bound:\n{msg}");
    }

    /// A parse failure that is NOT an unbound prefix keeps the raw parser
    /// message. A confident wrong explanation is worse than a noisy true one.
    #[test]
    fn other_parse_errors_are_not_explained() {
        let q = "PREFIX soul: <https://subtexture.org/ontology/soul/>\nSELECT ?s WHERE { ?s a soul:Journal ";
        assert!(explain_unbound_prefix(q, "expected one of \",\", \".\", \";\"").is_none());
    }

    /// The declared-prefix scan must skip a non-PREFIX line, not return on
    /// it: returning would abandon the whole explanation at the first line
    /// of the query body — i.e. always. Every real query has a body.
    #[test]
    fn body_lines_do_not_abandon_the_scan() {
        let q = "PREFIX soul: <https://subtexture.org/ontology/soul/>\nSELECT ?s\nWHERE { ?s a copia:Place }\nLIMIT 1";
        let msg = explain_unbound_prefix(q, DUMP)
            .expect("a multi-line body must still produce an explanation");
        assert!(msg.contains("copia:"));
    }

    /// Colons inside full IRIs and literals are not prefixes.
    #[test]
    fn iris_and_literals_are_not_mistaken_for_prefixes() {
        let q = "PREFIX soul: <https://subtexture.org/ontology/soul/>\n\
                 SELECT ?s WHERE { ?s <https://example.org/a:b> \"note: not a prefix\" }";
        assert!(explain_unbound_prefix(q, DUMP).is_none(),
            "an IRI's scheme colon and a literal's colon must not be read as prefixes");
    }
}

#[cfg(test)]
mod kit_prefix_binding_tests {
    use super::*;

    /// Build a throwaway repo root: repo.yml declaring `declared`, and an
    /// installed ontology dir for each of `installed`.
    fn fake_root(tag: &str, domain: &str, optional: &[&str], installed: &[&str]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("gl-prefix-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(crate::layout::lex_dir(&root)).unwrap();
        let mut yml = format!("name: t\nkit: repolex-ai/git-lex-kit-{}\n", domain);
        if !optional.is_empty() {
            yml.push_str("optional_kits:\n");
            for o in optional {
                yml.push_str(&format!("  - repolex-ai/git-lex-kit-{}\n", o));
            }
        }
        fs::write(crate::layout::repo_yml(&root), yml).unwrap();
        for i in installed {
            fs::create_dir_all(crate::layout::kit_ontology_dir(&root, i)).unwrap();
        }
        root
    }

    /// An OPTIONAL kit's prefix must bind. Binding only the domain kit
    /// makes the most natural query in a mostly-copia repo fail to parse.
    #[test]
    fn optional_kit_prefix_is_bound() {
        let root = fake_root("opt", "soul", &["copia"], &["soul", "copia"]);
        let out = add_prefixes_at(Some(&root), "SELECT ?s WHERE { ?s a copia:Place }");
        assert!(out.contains("PREFIX copia:"), "optional kit must bind:\n{out}");
        let _ = fs::remove_dir_all(&root);
    }

    /// A kit REMOVED from repo.yml must stop being bound, even
    /// when .lex/ontology/<short>/ is still on disk. Reading the
    /// disk alone would keep the prefix alive forever.
    #[test]
    fn removed_kit_stops_binding_even_though_its_ontology_remains() {
        let root = fake_root("rm", "soul", &[], &["soul", "copia"]);
        let out = add_prefixes_at(Some(&root), "SELECT ?s WHERE { ?s a copia:Place }");
        assert!(!out.contains("PREFIX copia:"),
            "an undeclared kit must not bind just because its ontology is still on disk:\n{out}");
        assert!(out.contains("PREFIX soul:"), "the declared kit must still bind:\n{out}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Not every repo has every kit. A kit declared but not
    /// installed advertises nothing — no prefix pointing at a vocabulary that
    /// is not there to answer.
    #[test]
    fn declared_but_not_installed_binds_nothing() {
        let root = fake_root("noinst", "soul", &["pool"], &["soul"]);
        let out = add_prefixes_at(Some(&root), "SELECT ?s WHERE { ?s a pool:Thing }");
        assert!(!out.contains("PREFIX pool:"),
            "a declared kit with no installed ontology must not bind:\n{out}");
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod installed_kits_tests {
    use super::*;

    fn tmp_repo(tag: &str, repo_yml: &str, folders: &[&str]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("glx-installed-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for f in folders {
            let dir = crate::layout::kit_ontology_dir(&root, f);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("{f}.ttl")), "# vocabulary").unwrap();
            fs::write(dir.join(format!("{f}-shapes.ttl")), "# shapes").unwrap();
        }
        fs::write(crate::layout::repo_yml(&root), repo_yml).unwrap();
        root
    }

    /// #17: repo.yml decides. A folder it does not list is invisible to every
    /// reader; a kit it lists with no folder contributes nothing.
    #[test]
    fn repo_yml_is_the_only_answer() {
        let root = tmp_repo(
            "only",
            "kit: repolex-ai/git-lex-kit-soul\noptional_kits:\n  - repolex-ai/git-lex-kit-copia\n  - repolex-ai/git-lex-kit-absent\n",
            &["git-lex", "soul", "copia", "pan"],
        );
        assert_eq!(
            installed_kit_specs(&root),
            vec![BASE_KIT, "repolex-ai/git-lex-kit-soul", "repolex-ai/git-lex-kit-absent", "repolex-ai/git-lex-kit-copia"]
        );
        let names: Vec<String> = installed_ontology_dirs(&root).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["copia", "git-lex", "soul"]);

        assert!(installed_kit_ontology_dir(&root, "pan").is_none());
        assert!(installed_kit_ontology_dir(&root, "repolex-ai/git-lex-kit-pan").is_none());
        assert!(installed_kit_ontology_dir(&root, "soul").is_some());
        assert!(installed_kit_ontology_dir(&root, "git-lex").is_some());
        assert!(!is_kit_installed(&root, "pan"));

        for p in installed_ontology_files(&root) {
            assert!(!p.to_string_lossy().contains("/pan/"), "{}", p.display());
        }
        assert_eq!(installed_vocabulary_ttls(&root).len(), 3);
        assert_eq!(installed_shape_files(&root).len(), 3);

        let prefixes: Vec<String> = prefix_bindings_at(Some(&root)).into_iter().map(|(n, _)| n).collect();
        assert!(prefixes.contains(&"copia:".to_string()));
        assert!(!prefixes.contains(&"pan:".to_string()), "{prefixes:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_repo_with_no_repo_yml_still_has_the_base_kit() {
        let root = std::env::temp_dir().join(format!("glx-installed-bare-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".lex/ontology/git-lex")).unwrap();
        fs::create_dir_all(root.join(".lex/ontology/stray")).unwrap();
        let names: Vec<String> = installed_ontology_dirs(&root).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["git-lex"]);
        assert!(installed_kit_ontology_dir(&root, "subtexture").is_none());

        // The base kit's second folder is read once it is on disk, with no
        // line in repo.yml: it belongs to the base kit.
        fs::create_dir_all(root.join(".lex/ontology/subtexture")).unwrap();
        fs::write(root.join(".lex/ontology/subtexture/subtexture.ttl"), "").unwrap();
        let names: Vec<String> = installed_ontology_dirs(&root).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["git-lex", "subtexture"]);
        assert!(installed_kit_ontology_dir(&root, "subtexture").is_some());
        assert!(installed_ontology_files(&root).iter().any(|p| p.ends_with("subtexture/subtexture.ttl")));
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod registry_fold_tests {
    use super::fold_same_directory;
    use serde_json::json;

    /// One repo registered under a home path that is a symlink and again
    /// under the volume path it resolves to.
    #[test]
    fn rows_for_one_directory_fold_into_one_at_the_resolved_path() {
        let mut repos = vec![
            json!({"path": "/Users/x/repos/A", "last_used": "2026-09-22T11:00:00-07:00", "genesis": "aaaa"}),
            json!({"path": "/Volumes/v/repos/A", "last_used": "2026-09-22T13:00:00-07:00", "browser": {"pinned": true}}),
            json!({"path": "/Users/x/repos/B", "last_used": "2026-09-22T12:00:00-07:00"}),
            json!({"path": "/gone/C", "last_used": null}),
        ];
        fold_same_directory(&mut repos, |p| match p {
            "/Users/x/repos/A" | "/Volumes/v/repos/A" => "/Volumes/v/repos/A".to_string(),
            "/Users/x/repos/B" => "/Volumes/v/repos/B".to_string(),
            other => other.to_string(),
        });
        assert_eq!(repos.len(), 3, "{repos:?}");
        let a = repos.iter().find(|r| r["path"] == "/Volumes/v/repos/A").expect("A once, at the resolved path");
        assert_eq!(a["last_used"], "2026-09-22T13:00:00-07:00", "the later time wins");
        assert_eq!(a["genesis"], "aaaa", "genesis survives from the older row");
        assert_eq!(a["browser"]["pinned"], true, "a key git-lex does not own survives");
        assert!(repos.iter().any(|r| r["path"] == "/Volumes/v/repos/B"), "a lone row is re-keyed too");
        assert!(repos.iter().any(|r| r["path"] == "/gone/C"), "a dead row stays: skipped, not deleted");
    }
}

/// Let a closed pipe end the process quietly, the way every other Unix
/// command does. Rust arranges for SIGPIPE to be ignored, so a command
/// whose reader has gone away (`git lex query ... | head`) would instead
/// panic on its next print with "failed printing to stdout: Broken pipe".
/// Called first thing by the command-line binaries; never by the daemon
/// while it serves (its sockets do not raise SIGPIPE, and its stdout is
/// not a pipe anyone closes).
pub fn exit_quietly_on_closed_pipe() {
    #[cfg(unix)]
    // SAFETY: resetting a signal disposition to its default, before any
    // thread is spawned, with no handler state to race.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(test)]
mod lex_repo_check_tests {
    use super::lex_repo_check;

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("git-lex-lex-repo-check-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_repository_without_repo_yml_is_refused_and_named() {
        let dir = scratch("none");
        let e = lex_repo_check(&dir).unwrap_err();
        assert!(e.contains("repo.yml"), "{e}");
        assert!(e.contains("git lex init"), "{e}");
        assert!(!crate::layout::lex_dir(&dir).exists(), "the check must not create .lex");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #33: the refusal comes back as a value, not an exit.
    #[test]
    fn require_lex_repo_returns_the_failure() {
        let dir = scratch("failure");
        let f = crate::require_lex_repo(&dir).unwrap_err();
        assert_eq!(f.code, 1);
        assert!(f.message.starts_with("fatal: this repository is not set up for git-lex"), "{}", f.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_repository_with_repo_yml_passes() {
        let dir = scratch("some");
        std::fs::create_dir_all(crate::layout::lex_dir(&dir)).unwrap();
        std::fs::write(crate::layout::repo_yml(&dir), "name: x\n").unwrap();
        assert!(lex_repo_check(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod store_root_and_public_view_tests {
    use super::*;
    use oxigraph::io::RdfFormat;

    fn repo(tag: &str, yml: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("glx-root-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join(".lex")).unwrap();
        fs::write(layout::repo_yml(&d), yml).unwrap();
        d
    }

    #[test]
    fn a_store_with_a_squad_and_a_name_has_a_root_of_its_own() {
        let named = repo("named", "name: W4R3Z\nsquad: 7r1pl3f0rc3\nusername: w4r3z\n");
        assert_eq!(store_root_at(&named), "https://subtexture.org/7r1pl3f0rc3/w4r3z/");
        // A plain repo of markdown, and one with half a name or an unusable
        // one, keep the platform root.
        // A plain repository is stored under `default` and its folder name,
        // dashes and all; an agent's reserved words do not apply to a store.
        for (store, root) in [("repolex-development-docs", "https://subtexture.org/default/repolex-development-docs/"), ("subtexture", "https://subtexture.org/default/subtexture/")] {
            let yml = format!("name: x\nsquad: default\nusername: {store}\n");
            assert_eq!(store_root_at(&repo("folder", &yml)), root);
        }
        for yml in ["name: docs\n", "name: x\nusername: w4r3z\n", "name: x\nsquad: default\nusername: -docs\n", "name: x\nsquad: default\nusername: abc123\n", "name: x\nsquad: 7r1pl3f0rc3\nusername: W4R3Z\n", "name: x\nsquad: ontology\nusername: w4r3z\n"] {
            assert_eq!(store_root_at(&repo("plain", yml)), PLATFORM_ROOT, "{yml}");
        }
    }

    fn rows(root: Option<&std::path::Path>, store: &Store, q: &str) -> usize {
        match public_query(root, store, q).unwrap() {
            oxigraph::sparql::QueryResults::Solutions(s) => s.map(|r| r.unwrap()).count(),
            _ => panic!("not a SELECT"),
        }
    }

    /// A query with no GRAPH sees the graphs the store describes as current,
    /// plus the descriptions themselves. History is read by naming its graph,
    /// and a store that describes nothing is read whole.
    #[test]
    fn a_query_with_no_graph_sees_the_current_graphs_and_the_descriptions() {
        let store = Store::new().unwrap();
        let data = "\
<https://subtexture.org/soul/Note/a> <https://ex/title> \"now\" <https://subtexture.org/git-lex/NamedGraph/now> .\n\
<https://subtexture.org/soul/Note/a> <https://ex/title> \"then\" <https://subtexture.org/git-lex/LexHistoryGraph> .\n";
        store.load_from_slice(RdfFormat::NQuads, data.as_bytes()).unwrap();
        let titles = "SELECT ?t WHERE { ?s <https://ex/title> ?t }";
        assert_eq!(rows(None, &store, titles), 2, "nothing described: every graph");

        let described = format!(
            "<https://subtexture.org/git-lex/NamedGraph/now> <{RDF_TYPE}> <{CURRENT_GRAPH_CLASS}> .\n\
             <https://subtexture.org/git-lex/NamedGraph/now> <{RDF_TYPE}> <{NAMED_GRAPH_CLASS}> .\n\
             <https://subtexture.org/git-lex/LexHistoryGraph> <{RDF_TYPE}> <{NAMED_GRAPH_CLASS}> .\n"
        );
        store.load_from_slice(RdfFormat::NQuads, described.as_bytes()).unwrap();
        assert_eq!(rows(None, &store, titles), 1, "the current graph only");
        assert_eq!(rows(None, &store, &format!("SELECT ?g WHERE {{ ?g a <{NAMED_GRAPH_CLASS}> }}")), 2, "the descriptions are in view");
        // Named in full or short, a graph is read whatever it is.
        assert_eq!(rows(None, &store, "SELECT ?t WHERE { GRAPH <https://subtexture.org/git-lex/LexHistoryGraph> { ?s <https://ex/title> ?t } }"), 1);
        assert_eq!(rows(None, &store, "SELECT ?t WHERE { GRAPH <git-lex/LexHistoryGraph> { <soul/Note/a> <https://ex/title> ?t } }"), 1);
        assert_eq!(described_graphs(&store, CURRENT_GRAPH_CLASS).len(), 1);
    }

    /// In a store with a root of its own, an address written straight under
    /// the platform root is
    /// in no graph. The query is refused with the short form to write.
    #[test]
    fn an_address_written_the_old_way_is_refused_and_the_short_form_named() {
        let root = repo("old", "name: W4R3Z\nsquad: 7r1pl3f0rc3\nusername: w4r3z\n");
        let store = Store::new().unwrap();
        let mine = "<https://subtexture.org/7r1pl3f0rc3/w4r3z/soul/Note/a> <https://ex/title> \"now\" <https://subtexture.org/7r1pl3f0rc3/w4r3z/git-lex/NamedGraph/now> .\n";
        store.load_from_slice(RdfFormat::NQuads, mine.as_bytes()).unwrap();
        assert_eq!(rows(Some(&root), &store, "SELECT ?t WHERE { GRAPH <git-lex/NamedGraph/now> { <soul/Note/a> <https://ex/title> ?t } }"), 1);
        let Err(W3cQueryError::Parse(why)) =
            public_query(Some(&root), &store, "SELECT ?t WHERE { GRAPH <https://subtexture.org/git-lex/NamedGraph/now> { ?s ?p ?t } }")
        else {
            panic!("an old address must be refused");
        };
        assert!(why.contains("<git-lex/NamedGraph/now>") && why.contains("https://subtexture.org/7r1pl3f0rc3/w4r3z/"), "{why}");
        // Ontology names are not instance addresses and are left alone.
        assert_eq!(rows(Some(&root), &store, "SELECT ?s WHERE { ?s a <https://subtexture.org/ontology/git-lex/Thing> }"), 0);
        // The stored one-line form of a saved query keeps addresses short.
        let line = stored_query::canonical_sparql(Some(&root), "SELECT ?t WHERE {\n  GRAPH <git-lex/NamedGraph/now> { <soul/Note/a> <https://ex/title> ?t } # c\n}").unwrap();
        assert!(line.contains("GRAPH <git-lex/NamedGraph/now>") && line.contains("<soul/Note/a>") && !line.contains("7r1pl3f0rc3"), "{line}");
    }

    /// Run by hand against a store built elsewhere:
    /// GITLEX_TRIAL_ROOT=<repo> GITLEX_TRIAL_STORE=<dir> GITLEX_TRIAL_QUERY=<sparql>
    #[test]
    fn trial_query_against_a_store_named_in_the_environment() {
        let (Ok(root), Ok(dir), Ok(q)) = (std::env::var("GITLEX_TRIAL_ROOT"), std::env::var("GITLEX_TRIAL_STORE"), std::env::var("GITLEX_TRIAL_QUERY")) else {
            return;
        };
        let store = Store::open_read_only(&dir).unwrap();
        let root = PathBuf::from(root);
        match w3c_query_union_at(Some(&root), &store, &q) {
            Ok(W3cQueryOutcome::Solutions(v)) => {
                let rows = v["results"]["bindings"].as_array().cloned().unwrap_or_default();
                println!("TRIAL rows: {}", rows.len());
                for r in rows.iter().take(8) {
                    println!("TRIAL {}", r.as_object().unwrap().iter().map(|(k, v)| format!("{k}={}", v["value"].as_str().unwrap_or("?"))).collect::<Vec<_>>().join("  "));
                }
            }
            Ok(_) => println!("TRIAL other result"),
            Err(W3cQueryError::Parse(e)) | Err(W3cQueryError::Eval(e)) => println!("TRIAL refused: {e}"),
        }
    }
}

#[cfg(test)]
mod may_read_store_tests {
    use super::*;
    use oxigraph::io::RdfFormat;

    fn caller(genesis: &str, subject: &str, squad: Option<&str>) -> tessera::Caller {
        tessera::Caller {
            subject: subject.into(),
            genesis: genesis.into(),
            username: None,
            squad: squad.map(str::to_string),
            actor: None,
            scope: None,
            expires: u64::MAX,
        }
    }

    const MINE: &str = "1111111111111111111111111111111111111111";
    const THEIRS: &str = "2222222222222222222222222222222222222222";
    const NOW: &str = "https://subtexture.org/sq/me/git-lex/NamedGraph/now";
    const ME: &str = "https://subtexture.org/sq/me/soul/Soul/me";

    fn store(visibility: Option<&str>, readable_by: Option<&str>) -> Store {
        let store = Store::new().unwrap();
        let mut nq = format!(
            "<{NOW}> <{RDF_TYPE}> <{CURRENT_GRAPH_CLASS}> .\n<{NOW}> <{RDF_TYPE}> <{NAMED_GRAPH_CLASS}> .\n<{NOW}> <https://subtexture.org/ontology/git-lex/owner> <{ME}> .\n"
        );
        if let Some(v) = visibility {
            nq.push_str(&format!("<{NOW}> <https://subtexture.org/ontology/git-lex/visibility> \"{v}\" .\n"));
        }
        if let Some(r) = readable_by {
            nq.push_str(&format!("<{NOW}> <https://subtexture.org/ontology/git-lex/readableBy> <{r}> .\n"));
        }
        store.load_from_slice(RdfFormat::NQuads, nq.as_bytes()).unwrap();
        store
    }

    /// A store answers its own agent, the machine's owner, and whoever its
    /// description lets in. Nothing said means private.
    #[test]
    fn a_store_answers_its_own_agent_and_whoever_its_description_lets_in() {
        let me = caller(MINE, ME, Some("sq"));
        let other = caller(THEIRS, "https://subtexture.org/sq/them/soul/Soul/them", Some("sq"));
        let stranger = caller(THEIRS, "https://subtexture.org/elsewhere/x/soul/Soul/x", Some("elsewhere"));
        let person = tessera::Owner { owner: "https://subtexture.org/sq/person/soul/Soul/person".into(), genesis: THEIRS.into(), since: 0 };
        let status = |r: Result<(), tessera::Denial>| r.map_err(|d| d.http_status());

        for said in [None, Some("private"), Some("not-a-word")] {
            let s = store(said, None);
            assert_eq!(status(may_read_store(Some(&me), MINE, &s, None)), Ok(()), "{said:?}");
            assert_eq!(status(may_read_store(Some(&other), MINE, &s, None)), Err(403), "{said:?}");
            assert_eq!(status(may_read_store(None, MINE, &s, None)), Err(401), "{said:?}");
            // The person the machine belongs to reads every store.
            assert_eq!(status(may_read_store(Some(&other), MINE, &s, Some(&person))), Ok(()), "{said:?}");
        }
        // Its own agent is known by first commit, whatever address it carries.
        let renamed = caller(MINE, "https://subtexture.org/soul/Soul/old-address", None);
        assert_eq!(status(may_read_store(Some(&renamed), MINE, &store(None, None), None)), Ok(()));

        let shared = store(Some("shared"), Some("https://subtexture.org/sq"));
        assert_eq!(status(may_read_store(Some(&other), MINE, &shared, None)), Ok(()), "a squad it is shared with");
        assert_eq!(status(may_read_store(Some(&stranger), MINE, &shared, None)), Err(403));
        assert_eq!(status(may_read_store(None, MINE, &store(Some("public"), None), None)), Ok(()));

        // A store with no description at all: its own agent and the owner.
        let bare = Store::new().unwrap();
        assert_eq!(status(may_read_store(Some(&me), MINE, &bare, None)), Ok(()));
        assert_eq!(status(may_read_store(Some(&other), MINE, &bare, None)), Err(403));
    }
}

/// Properties whose value git-lex works out, or that only a kit sets. A new
/// document and a class template carry no line for them: a blank line
/// there reads as something to fill in.
pub const NOT_FOR_THE_WRITER: [&str; 6] =
    ["fileId", "sparql", "createdDate", "updatedDate", "substrate", "kitManaged"];

/// The commit trailer `git lex save --mechanical` writes. A commit carrying
/// it reshaped files without changing what any document says, so it does
/// not move a document's updatedDate.
pub const MECHANICAL_TRAILER: &str = "Lex-Mechanical";

#[cfg(test)]
mod legacy_kit_dir_tests {
    use super::*;

    /// Once a kit is in its subtexture-org folder, its repolex-ai copy goes;
    /// another kit's old copy and a kit outside the move stay.
    #[test]
    fn the_old_copy_of_a_moved_kit_is_removed() {
        let root = std::env::temp_dir().join(format!("git-lex-legacy-kit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let old = |repo: &str| crate::layout::kit_dir(&root, LEGACY_KIT_GITHUB_ORG, repo);
        for repo in ["git-lex-kit-soul", "git-lex-kit-copia", "other-repo"] {
            std::fs::create_dir_all(old(repo)).unwrap();
            std::fs::write(old(repo).join("kit.yml"), "name: x\n").unwrap();
        }

        remove_legacy_kit_dir(&root, KIT_GITHUB_ORG, "git-lex-kit-soul").unwrap();
        assert!(!old("git-lex-kit-soul").exists());
        assert!(old("git-lex-kit-copia").exists(), "another kit's copy stays");

        remove_legacy_kit_dir(&root, "acme", "git-lex-kit-copia").unwrap();
        assert!(old("git-lex-kit-copia").exists(), "a kit from another org is not the moved one");
        remove_legacy_kit_dir(&root, KIT_GITHUB_ORG, "other-repo").unwrap();
        assert!(old("other-repo").exists(), "only git-lex-kit-* repositories moved");

        std::fs::remove_dir_all(old("other-repo")).unwrap();
        remove_legacy_kit_dir(&root, KIT_GITHUB_ORG, "git-lex-kit-copia").unwrap();
        assert!(!old("git-lex-kit-copia").parent().unwrap().exists(), "the emptied org folder goes too");
        let _ = std::fs::remove_dir_all(&root);
    }
}
