//! gitlexd's HTTP interface. Everything is under localhost:PORT.
//!
//! | `GET`/`POST /git-lex/<squad>/<username>/sparql` | W3C SPARQL protocol over that store |
//! | `GET /git-lex/<squad>/<username>/info`          | synced-to commit, sync in flight, counts, graphs |
//! | `GET /git-lex/<squad>/<username>/query`         | the soul's stored queries: id, service, title, parameters |
//! | `POST /git-lex/<squad>/<username>/query`        | one stored query, parameters put in (`{"id":"<soul/Query/soul-kit-recent>","params":{...}}`) |
//! | `POST /git-lex/<squad>/<username>/sync`         | nudge; `?wait=1` returns when the sync is done |
//! | `GET /git-lex/stores`                           | every store held, with its state |
//! | `GET /git-lex/health`                           | up, uptime, stores open |
//! | `GET /git-lex/whoami`                           | who the caller is, from its token |
//!
//! `<squad>` and `<username>` are the two names in the repository's
//! `.lex/repo.yml`, and the only way a store is named here: the shape every
//! daemon of the stack shares (goodlux, 2026-11-20). The first-commit hash is
//! never in an address or an answer. A query for a store whose sync is in
//! flight waits for it.
//!
//! Queries see the union of every named graph unless they say GRAPH
//! themselves (`w3c_query_union_at`): the one door has no empty default
//! graph to fall into.

use super::daemon::{Daemon, Soul};
use axum::extract::{Path as AxPath, Query as AxQuery, Request, State};
use axum::middleware::{self, Next};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use std::collections::HashMap;
use std::sync::Arc;

fn err(status: StatusCode, msg: String) -> Response {
    (status, Json(serde_json::json!({ "error": msg }))).into_response()
}

/// The two names a store goes by, read from its `.lex/repo.yml` each time:
/// a repository can be given them while gitlexd runs.
fn names(s: &Soul) -> Option<(String, String)> {
    let y = crate::RepoYml::load(&s.path);
    Some((y.squad?, y.username?))
}

/// `squad/username`, or the folder for a repository that has no names yet.
fn label(s: &Soul) -> String {
    match names(s) {
        Some((squad, username)) => format!("{squad}/{username}"),
        None => s.path.display().to_string(),
    }
}

/// Every store held under these two names. More than one is a fault in the
/// repositories, said rather than settled by picking one.
fn held(d: &Arc<Daemon>, squad: &str, username: &str) -> Vec<Arc<Soul>> {
    d.souls()
        .into_iter()
        .filter(|s| names(s).is_some_and(|(q, u)| q == squad && u == username))
        .collect()
}

fn two_folders(squad: &str, username: &str, hits: &[Arc<Soul>]) -> Response {
    let folders: Vec<String> = hits.iter().map(|s| s.path.display().to_string()).collect();
    err(
        StatusCode::CONFLICT,
        format!(
            "{squad}/{username} is the name of more than one repository: {}. Give one of them a different username in its .lex/repo.yml.",
            folders.join(", ")
        ),
    )
}

/// The store a request names. A miss looks at the registry once more
/// before it is a miss: a repository initialized after gitlexd started
/// joins here, on the first request that names it.
fn find(d: &Arc<Daemon>, squad: &str, username: &str) -> Result<Arc<Soul>, Box<Response>> {
    // Look again after the re-read whatever it reports: when several
    // requests miss at once, another one's re-read may be the one that
    // takes the store in, and this one's then finds nothing new to join.
    let mut hits = held(d, squad, username);
    if hits.is_empty() {
        d.refresh();
        hits = held(d, squad, username);
    }
    match hits.as_slice() {
        [one] => Ok(Arc::clone(one)),
        [] => Err(Box::new(err(
            StatusCode::NOT_FOUND,
            format!("no store named {squad}/{username} — GET /git-lex/stores lists the ones gitlexd holds"),
        ))),
        many => Err(Box::new(two_folders(squad, username, many))),
    }
}

/// Run one query against a soul's store, waiting for a sync in flight, and
/// starting one when the soul has never been synced.
async fn run_query(d: Arc<Daemon>, (squad, username): (String, String), query: String) -> Response {
    let soul = match find(&d, &squad, &username) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let mut synced_once = false;
    loop {
        let guard = Arc::clone(&soul.store).read_owned().await;
        if guard.is_none() {
            drop(guard);
            if synced_once {
                let st = soul.status();
                let why = st
                    .open_error
                    .or(st.last_error)
                    .unwrap_or_else(|| "the store does not exist and the sync did not create it".to_string());
                return err(StatusCode::SERVICE_UNAVAILABLE, format!("{}: no store: {why}", label(&soul)));
            }
            soul.sync_and_wait().await;
            synced_once = true;
            continue;
        }
        let root = soul.path.clone();
        let q = query.clone();
        let out = tokio::task::spawn_blocking(move || {
            let store = guard.as_ref().expect("checked above");
            crate::w3c_query_union_at(Some(&root), store, &q)
        })
        .await;
        return match out {
            Ok(Ok(crate::W3cQueryOutcome::Solutions(v))) | Ok(Ok(crate::W3cQueryOutcome::Boolean(v))) => {
                ([(header::CONTENT_TYPE, "application/sparql-results+json")], v.to_string()).into_response()
            }
            Ok(Ok(crate::W3cQueryOutcome::Graph(nt))) => {
                ([(header::CONTENT_TYPE, "application/n-triples")], nt).into_response()
            }
            Ok(Err(crate::W3cQueryError::Parse(e))) => err(StatusCode::BAD_REQUEST, format!("SPARQL parse error: {e}")),
            Ok(Err(crate::W3cQueryError::Eval(e))) => {
                err(StatusCode::INTERNAL_SERVER_ERROR, format!("SPARQL evaluation error: {e}"))
            }
            Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("query task failed: {e}")),
        };
    }
}

async fn sparql_get(
    State(d): State<Arc<Daemon>>,
    AxPath(store): AxPath<(String, String)>,
    AxQuery(params): AxQuery<HashMap<String, String>>,
) -> Response {
    match params.get("query") {
        Some(q) => run_query(d, store, q.clone()).await,
        None => err(StatusCode::BAD_REQUEST, "missing ?query= parameter".to_string()),
    }
}

async fn sparql_post(
    State(d): State<Arc<Daemon>>,
    AxPath(store): AxPath<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let text = String::from_utf8_lossy(&body).to_string();
    let query = if ct.starts_with("application/sparql-query") {
        text
    } else if ct.starts_with("application/x-www-form-urlencoded") {
        match form_urlencoded::parse(body.as_ref()).find(|(k, _)| k == "query") {
            Some((_, q)) => q.to_string(),
            None => return err(StatusCode::BAD_REQUEST, "missing query= form field".to_string()),
        }
    } else if ct.starts_with("application/json") {
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(v) => match v.get("query").and_then(|q| q.as_str()) {
                Some(q) => q.to_string(),
                None => return err(StatusCode::BAD_REQUEST, "JSON body needs a \"query\" field".to_string()),
            },
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")),
        }
    } else {
        text
    };
    run_query(d, store, query).await
}

/// `GET /git-lex/<squad>/<username>/query`: the soul's stored queries, each
/// with its service, title and parameters. Read from the soul's files, the
/// same way `git lex query` reads them.
async fn stored_list(State(d): State<Arc<Daemon>>, AxPath((squad, username)): AxPath<(String, String)>) -> Response {
    let soul = match find(&d, &squad, &username) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let root = soul.path.clone();
    match tokio::task::spawn_blocking(move || crate::stored_query::list(&root)).await {
        Ok(all) => Json(serde_json::json!({ "queries": all })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("listing the stored queries failed: {e}")),
    }
}

/// `POST /git-lex/<squad>/<username>/query` with
/// `{"id": "<soul/Query/soul-kit-recent>", "params": {...}}`: one stored query with its
/// parameters put in, for any service to run (goodlux, 2026-11-27). The id
/// goes in the body because `<` cannot go in an address. gitlexd hands the
/// query out; it does not run it.
async fn stored_one(
    State(d): State<Arc<Daemon>>,
    AxPath((squad, username)): AxPath<(String, String)>,
    body: axum::body::Bytes,
) -> Response {
    let soul = match find(&d, &squad, &username) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let v = match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("the body is not JSON: {e}. Send {{\"id\": \"<soul/Query/soul-kit-recent>\", \"params\": {{...}}}}")),
    };
    let Some(id) = v.get("id").and_then(|i| i.as_str()).map(str::to_string) else {
        return err(StatusCode::BAD_REQUEST, "the body needs \"id\": the stored query's id, such as \"<soul/Query/soul-kit-recent>\"".to_string());
    };
    let given: Vec<(String, String)> = match v.get("params") {
                None | Some(serde_json::Value::Null) => Vec::new(),
                Some(serde_json::Value::Object(m)) => {
                    let mut out = Vec::new();
                    for (k, v) in m {
                        let text = match v {
                            serde_json::Value::String(s) => s.clone(),
                            serde_json::Value::Number(_) | serde_json::Value::Bool(_) => v.to_string(),
                            other => return err(StatusCode::BAD_REQUEST, format!("the parameter '{k}' is {other}; give each value as text")),
                        };
                        out.push((k.clone(), text));
                    }
                    out
                }
                Some(other) => return err(StatusCode::BAD_REQUEST, format!("\"params\" is {other}; send an object of name: value")),
    };
    let root = soul.path.clone();
    match tokio::task::spawn_blocking(move || crate::stored_query::resolve(&root, &id, &given)).await {
        Ok(Ok(found)) => Json(found).into_response(),
        Ok(Err(why)) => err(StatusCode::BAD_REQUEST, why),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("reading the stored query failed: {e}")),
    }
}

/// The machine's key list, grants, owner and limits, as git-lex writes them
/// under `~/.lex/identity/` and as tessera, the stack's shared checker,
/// reads them. Off when there is no key list: nobody has an identity on
/// this machine, so nobody can be asked for one.
fn keyring() -> &'static tessera::Keyring {
    static KEYS: std::sync::OnceLock<tessera::Keyring> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| match crate::identity::host_dir() {
        Some(host) if crate::identity::jwks_path(&host).is_file() => tessera::Keyring::subtexture_at(crate::identity::jwks_path(&host)),
        _ => tessera::Keyring::Off,
    })
}

/// `GET /git-lex/whoami`: who gitlexd takes the caller to be, from the
/// `Authorization: Bearer` token it sent. The same answer every daemon of
/// the stack gives, so a caller can see its identity arrive.
///
/// Whether that decides what the caller may do depends on the mode in
/// force, which `enforcing` reports.
async fn whoami(headers: HeaderMap) -> Json<serde_json::Value> {
    let authorization = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    let keys = keyring();
    let out = match keys.identify(authorization, crate::identity::now_secs()) {
        Ok(Some(c)) => serde_json::json!({
            "known": true,
            "subject": c.subject,
            "squad": c.squad,
            "username": c.username,
            "actor": c.actor,
            "scope": c.scope,
            "expires": c.expires,
        }),
        Ok(None) => serde_json::json!({ "known": false, "why": "no token was sent" }),
        Err(why) => serde_json::json!({ "known": false, "why": why.0 }),
    };
    let mut out = out;
    out["provider"] = serde_json::json!(keys.provider_name());
    out["enforcing"] = serde_json::json!(super::access::auth_mode().is_enforced());
    Json(out)
}

fn soul_json(s: &Soul) -> serde_json::Value {
    let st = s.status();
    let y = crate::RepoYml::load(&s.path);
    serde_json::json!({
        // The five fields every daemon of the stack gives for a store.
        // `squad` and `username` are absent for a repository that has not
        // been given them; it cannot be addressed until it has.
        "squad": y.squad,
        "username": y.username,
        // The address every instance and graph of this store sits under,
        // and the BASE its queries are read against.
        "base": crate::store_root_at(&s.path),
        "folder": s.path.display().to_string(),
        "as_of": { "commit": st.synced_to, "syncing": st.syncing },
        "name": s.name,
        "synced_to": st.synced_to,
        "syncing": st.syncing,
        "last_error": st.last_error,
        "open_error": st.open_error,
        "last_sync_ms": st.last_sync_ms,
        "syncs": st.syncs,
    })
}

async fn info(State(d): State<Arc<Daemon>>, AxPath(store): AxPath<(String, String)>) -> Response {
    let soul = match find(&d, &store.0, &store.1) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let mut out = soul_json(&soul);
    let repo_yml = crate::layout::repo_yml(&soul.path);
    let y = crate::RepoYml::load(&soul.path);
    out["kit"] = serde_json::json!(y.kit);
    out["optional_kits"] = serde_json::json!(crate::read_repo_yml_optional_kits(&repo_yml));
    out["version"] = serde_json::json!(env!("CARGO_PKG_VERSION"));
    let guard = Arc::clone(&soul.store).read_owned().await;
    if guard.is_some() {
        let counts = tokio::task::spawn_blocking(move || {
            let store = guard.as_ref().expect("checked above");
            let quads = store.len().ok();
            let q = "SELECT ?g (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } } GROUP BY ?g ORDER BY DESC(?n)";
            let graphs = match crate::w3c_query(store, q) {
                Ok(crate::W3cQueryOutcome::Solutions(v)) => v,
                _ => serde_json::Value::Null,
            };
            (quads, graphs)
        })
        .await;
        if let Ok((quads, graphs)) = counts {
            out["quads"] = serde_json::json!(quads);
            out["graphs"] = graphs;
        }
    }
    Json(out).into_response()
}

async fn sync(
    State(d): State<Arc<Daemon>>,
    AxPath(store): AxPath<(String, String)>,
    AxQuery(params): AxQuery<HashMap<String, String>>,
) -> Response {
    let soul = match find(&d, &store.0, &store.1) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let ticket = soul.request_sync();
    let wait = matches!(params.get("wait").map(|s| s.as_str()), Some("1") | Some("true"));
    if !wait {
        return (StatusCode::ACCEPTED, Json(serde_json::json!({ "accepted": true, "squad": store.0, "username": store.1 }))).into_response();
    }
    soul.wait_for(ticket).await;
    let st = soul.status();
    let status = if st.last_error.is_some() || st.open_error.is_some() {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::OK
    };
    (status, Json(soul_json(&soul))).into_response()
}

/// `DELETE /git-lex/{squad}/{username}`: drop the store. `git lex nuke` sends this
/// before it deletes `.lex/`, so the daemon closes the store first and
/// never syncs the repository again.
async fn forget(State(d): State<Arc<Daemon>>, AxPath(store): AxPath<(String, String)>) -> Response {
    let hits = held(&d, &store.0, &store.1);
    let soul = match hits.as_slice() {
        [one] => Arc::clone(one),
        [] => return (StatusCode::OK, Json(serde_json::json!({ "forgotten": false, "reason": "not held" }))).into_response(),
        many => return two_folders(&store.0, &store.1, many),
    };
    d.forget(&soul.genesis).await;
    (StatusCode::OK, Json(serde_json::json!({ "forgotten": true, "squad": store.0, "username": store.1 }))).into_response()
}

/// A refusal as an answer: the status and reason tessera gives, and the
/// `WWW-Authenticate` header where one applies.
fn refused(denial: &tessera::Denial) -> Response {
    let status = StatusCode::from_u16(denial.http_status()).unwrap_or(StatusCode::FORBIDDEN);
    let mut r = err(status, denial.reason().to_string());
    if let Some(v) = denial.www_authenticate().and_then(|v| HeaderValue::from_str(&v).ok()) {
        r.headers_mut().insert(header::WWW_AUTHENTICATE, v);
    }
    r
}

/// Who sent the request, from its token. A token that was sent and is not
/// good is refused in either mode: only its absence is ever overlooked.
fn caller_of(headers: &HeaderMap) -> Result<Option<tessera::Caller>, Box<Response>> {
    let authorization = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    keyring().identify(authorization, crate::identity::now_secs()).map_err(|why| {
        Box::new(refused(&tessera::Denial::Unauthenticated(format!("the token was not accepted: {}", why.0))))
    })
}

/// Every request that names a store passes here before its handler: the
/// caller must be allowed what the route does to that store. One place, so
/// a route added later is covered without being remembered.
async fn permitted(State(d): State<Arc<Daemon>>, req: Request, next: Next) -> Response {
    use super::access::{auth_mode, need_of, Described};
    let Some((org, store, need)) = need_of(req.method(), req.uri().path()) else {
        return next.run(req).await;
    };
    let caller = match caller_of(req.headers()) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let mode = auth_mode();
    // A name that is no store, or two, is the handler's to answer, once
    // the caller is known to be someone: an enforced machine tells a
    // stranger nothing about which stores exist.
    let hits = held(&d, &org, &store);
    let [soul] = hits.as_slice() else {
        if mode.is_enforced() && caller.is_none() {
            return refused(&tessera::Denial::Unauthenticated(format!(
                "{org}/{store} requires Authorization: Bearer <token>"
            )));
        }
        return next.run(req).await;
    };
    let Some(described) = Described::of(soul) else {
        return next.run(req).await;
    };
    let owner = keyring().owner().ok().flatten();
    match described.permits(mode, caller.as_ref(), need, owner.as_ref()) {
        Ok(()) => next.run(req).await,
        Err(denial) => refused(&denial),
    }
}

/// `GET /git-lex/stores`: every named store, for any caller, each with the
/// description of its graph. The list is the directory: a service that
/// routes queries for others reads it with no token of its own, to learn
/// which stores exist and who may read each, so a store is never left out
/// of it. What is withheld from a caller who may not read a store, or who
/// is not one of its owners once the machine is enforced, is where on disk
/// it is and what its last errors said.
async fn stores(State(d): State<Arc<Daemon>>, headers: HeaderMap) -> Response {
    use super::access::{auth_mode, Described, Need};
    let caller = match caller_of(&headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let mode = auth_mode();
    let owner = keyring().owner().ok().flatten();
    let mut rows = Vec::new();
    for s in d.souls() {
        let mut row = soul_json(&s);
        match Described::of(&s) {
            Some(described) => {
                let may_read = described.permits(mode, caller.as_ref(), Need::Read, owner.as_ref()).is_ok();
                row["org"] = serde_json::json!(described.org);
                row["store"] = serde_json::json!(described.store);
                row["graphs"] = serde_json::json!(described
                    .graphs
                    .iter()
                    .map(|g| serde_json::json!({
                        "graph": g.graph,
                        "kind": g.kind,
                        "owner": g.owner,
                        "visibility": g.visibility.as_str(),
                        "readableBy": g.readable_by,
                    }))
                    .collect::<Vec<_>>());
                if !may_read || (mode.is_enforced() && !described.is_owners(caller.as_ref(), owner.as_ref())) {
                    if let Some(o) = row.as_object_mut() {
                        // The errors can name files and folders.
                        for key in ["folder", "last_error", "open_error"] {
                            o.remove(key);
                        }
                    }
                }
            }
            // A repository with no names yet cannot be asked anything; it
            // is listed, for the machine's owner to see, only while open.
            None if mode.is_enforced() => continue,
            None => row["graphs"] = serde_json::json!([]),
        }
        rows.push(row);
    }
    Json(serde_json::json!({ "stores": rows })).into_response()
}

async fn health(State(d): State<Arc<Daemon>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "authMode": super::access::auth_mode().as_str(),
        "pid": std::process::id(),
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": d.started.elapsed().as_secs(),
        "port": super::PORT,
        "stores": d.souls().len(),
        "syncing": d.souls().iter().filter(|s| s.status().syncing).count(),
    }))
}

/// A store's commit to answer git questions at: the one it is synced to,
/// so the answer agrees with what its graph holds.
fn synced_commit(soul: &Soul) -> Result<String, Box<Response>> {
    soul.status().synced_to.ok_or_else(|| {
        Box::new(err(StatusCode::CONFLICT, "this store has not been synced yet — POST its /sync first".to_string()))
    })
}

/// An answer read from git, with the commit it was read at in the
/// `X-Git-Lex-Head` header, so a client can keep what it built from it.
fn at_commit(head: &str, body: impl IntoResponse) -> Response {
    let mut r = body.into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(head) {
        r.headers_mut().insert("x-git-lex-head", v);
    }
    r
}

/// `GET /git-lex/{org}/{store}/commits`: the commits up to the synced one,
/// oldest first, each with its ordinal and its author's date.
async fn commits(State(d): State<Arc<Daemon>>, AxPath(store): AxPath<(String, String)>) -> Response {
    let soul = match find(&d, &store.0, &store.1) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let head = match synced_commit(&soul) {
        Ok(h) => h,
        Err(r) => return *r,
    };
    let (path, at) = (soul.path.clone(), head.clone());
    match tokio::task::spawn_blocking(move || super::gitroutes::commits(&path, &at)).await {
        Ok(Ok(rows)) => at_commit(&head, Json(rows)),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `GET /git-lex/{org}/{store}/paths`: every file at the synced commit, with
/// the ordinal of the commit it first appeared in and how many touched it.
async fn paths(State(d): State<Arc<Daemon>>, AxPath(store): AxPath<(String, String)>) -> Response {
    let soul = match find(&d, &store.0, &store.1) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let head = match synced_commit(&soul) {
        Ok(h) => h,
        Err(r) => return *r,
    };
    let (path, at) = (soul.path.clone(), head.clone());
    match tokio::task::spawn_blocking(move || super::gitroutes::paths(&path, &at)).await {
        Ok(Ok(rows)) => at_commit(&head, Json(rows)),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// A link-birthday build per repository folder: running, or how the last
/// one failed. A failure is told once and then forgotten, so the next ask
/// tries again.
enum Birthdays {
    Building,
    Failed(String),
}

static BIRTHDAYS: std::sync::Mutex<Option<std::collections::HashMap<std::path::PathBuf, Birthdays>>> =
    std::sync::Mutex::new(None);

/// `GET /git-lex/{org}/{store}/link-birthdays`: every link between two
/// things the repository has held, with the ordinal of the commit it first
/// appeared in. It is read from the history graph, which is built the first
/// time this is asked and brought up to date after that; while that runs
/// the answer is `202 {"building": true}`.
async fn link_birthdays(State(d): State<Arc<Daemon>>, AxPath(store): AxPath<(String, String)>) -> Response {
    let soul = match find(&d, &store.0, &store.1) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let head = match synced_commit(&soul) {
        Ok(h) => h,
        Err(r) => return *r,
    };
    if let Some(links) = crate::history_graph::kept_link_birthdays(&soul.path, &head) {
        return at_commit(&head, Json(links));
    }
    let path = soul.path.clone();
    {
        let mut all = BIRTHDAYS.lock().unwrap();
        let all = all.get_or_insert_with(Default::default);
        match all.remove(&path) {
            Some(Birthdays::Failed(why)) => return err(StatusCode::INTERNAL_SERVER_ERROR, why),
            Some(Birthdays::Building) => {
                all.insert(path, Birthdays::Building);
                return at_commit(&head, (StatusCode::ACCEPTED, Json(serde_json::json!({ "building": true }))));
            }
            None => {
                all.insert(path.clone(), Birthdays::Building);
            }
        }
    }
    // Built at the commit the store is synced to, which is the one this
    // route answers at; HEAD may be ahead of it.
    let at = head.clone();
    tokio::task::spawn_blocking(move || {
        let out = std::env::current_exe().and_then(|exe| {
            std::process::Command::new(exe).arg("link-birthdays").arg(&path).arg(&at).current_dir(&path).output()
        });
        let failed = match out {
            Ok(o) if o.status.success() => None,
            Ok(o) => Some(
                String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("the history build exited with {}", o.status)),
            ),
            Err(e) => Some(format!("could not start the history build: {e}")),
        };
        let mut all = BIRTHDAYS.lock().unwrap();
        let all = all.get_or_insert_with(Default::default);
        match failed {
            Some(why) => all.insert(path, Birthdays::Failed(why)),
            None => all.remove(&path),
        };
    });
    at_commit(&head, (StatusCode::ACCEPTED, Json(serde_json::json!({ "building": true }))))
}

pub fn router(d: Arc<Daemon>) -> Router {
    Router::new()
        .route("/git-lex/{squad}/{username}/sparql", get(sparql_get).post(sparql_post))
        .route("/git-lex/{squad}/{username}/info", get(info))
        .route("/git-lex/{squad}/{username}/query", get(stored_list).post(stored_one))
        .route("/git-lex/{squad}/{username}/sync", post(sync))
        .route("/git-lex/{squad}/{username}/commits", get(commits))
        .route("/git-lex/{squad}/{username}/paths", get(paths))
        .route("/git-lex/{squad}/{username}/link-birthdays", get(link_birthdays))
        .route("/git-lex/{squad}/{username}", delete(forget))
        .route("/git-lex/stores", get(stores))
        .route("/git-lex/health", get(health))
        .route("/git-lex/whoami", get(whoami))
        .layer(middleware::from_fn_with_state(Arc::clone(&d), permitted))
        .with_state(d)
        .layer(middleware::from_fn(local_only))
}

/// The Host values gitlexd answers to: its own address, by any of the three
/// names this machine gives itself. Anything else is refused, which stops
/// DNS rebinding: an outside website that points its own domain name at
/// 127.0.0.1 still sends its own name as the Host, and gets nothing.
fn is_local_host(host: &str) -> bool {
    let port = super::PORT;
    [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")]
        .iter()
        .any(|h| h == host)
}

/// A web page served from this machine: `http` or `https`, host `localhost`,
/// `127.0.0.1` or `[::1]`, any port or none. `null` (a page opened straight
/// from disk, or a sandboxed frame on any site) is not local.
fn is_local_origin(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")) else {
        return false;
    };
    let (host, port) = match rest.strip_prefix("[::1]") {
        Some(after) => ("[::1]", after),
        None => match rest.split_once(':') {
            Some((h, p)) => (h, &rest[h.len()..][..1 + p.len()]),
            None => (rest, ""),
        },
    };
    let port_ok = port.is_empty()
        || (port.len() > 1 && port.starts_with(':') && port[1..].bytes().all(|b| b.is_ascii_digit()));
    port_ok && matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// In front of every route: gitlexd serves this machine and nothing else.
///
/// - A request must be addressed to gitlexd itself (see `is_local_host`).
/// - A request with no `Origin` (curl, `git lex query`, another program such
///   as git-lex-ui's server) passes as before.
/// - A web page served from localhost on any port may read the answers: the
///   reply carries `Access-Control-Allow-Origin` for it, and the browser's
///   preflight (`OPTIONS`) is answered here. This is what lets one shared UI
///   layer (git-lex-ui, Pan's and Ravel's views) query gitlexd straight from
///   the browser (goodlux, 2026-10-03).
/// - Any other website is refused outright, before any route runs, so a page
///   on the internet cannot even trigger a sync through the user's browser.
async fn local_only(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !is_local_host(&host) {
        let port = super::PORT;
        return (
            StatusCode::FORBIDDEN,
            format!(
                "gitlexd answers only requests addressed to 127.0.0.1:{port} or localhost:{port}; \
                 this one was addressed to {host:?}. Use http://127.0.0.1:{port}/ as the address.\n"
            ),
        )
            .into_response();
    }
    let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_string)
    else {
        return next.run(req).await;
    };
    if !is_local_origin(&origin) {
        return (
            StatusCode::FORBIDDEN,
            format!(
                "gitlexd answers web pages served from this machine only. This page's origin is {origin:?}. \
                 Serve the page from http://localhost:<port> (for example `python3 -m http.server`) \
                 and load it from there.\n"
            ),
        )
            .into_response();
    }
    let allow = HeaderValue::from_str(&origin).unwrap_or_else(|_| HeaderValue::from_static("null"));
    let mut resp = if req.method() == Method::OPTIONS {
        let mut r = StatusCode::NO_CONTENT.into_response();
        let h = r.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST"));
        h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Content-Type, Accept, Authorization"));
        h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
        r
    } else {
        next.run(req).await
    };
    let h = resp.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, allow);
    h.insert(header::VARY, HeaderValue::from_static("Origin"));
    resp
}

/// Bind and serve until Ctrl-C or SIGTERM.
/// Serve on a port already bound by the caller. The bind happens in the
/// binary before any store is opened, because the port is the machine-wide
/// lock: only one process can listen on it, so binding first is what keeps
/// two gitlexd from ever holding stores at once (goodlux, 2026-09-22).
pub async fn serve(d: Arc<Daemon>, listener: std::net::TcpListener) -> Result<(), String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("cannot make the listener non-blocking: {e}"))?;
    let listener = tokio::net::TcpListener::from_std(listener)
        .map_err(|e| format!("cannot hand the listener to the runtime: {e}"))?;
    d.log(&format!("gitlexd listening on {} with {} soul(s)", super::base_url(), d.souls().len()));
    d.spawn_loops();
    let app = router(Arc::clone(&d));
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| format!("server error: {e}"))?;
    d.log("gitlexd stopped");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}


#[cfg(test)]
mod local_only_tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route("/git-lex/health", get(|| async { "ok" }))
            .route("/git-lex/{q}/{u}/sparql", get(|| async { "rows" }).post(|| async { "rows" }))
            .layer(middleware::from_fn(local_only))
    }

    async fn send(method: &str, path: &str, host: Option<&str>, origin: Option<&str>) -> Response {
        let mut b = axum::http::Request::builder().method(method).uri(path);
        if let Some(h) = host {
            b = b.header(header::HOST, h);
        }
        if let Some(o) = origin {
            b = b.header(header::ORIGIN, o);
        }
        app().oneshot(b.body(Body::empty()).unwrap()).await.unwrap()
    }

    fn acao(r: &Response) -> Option<&str> {
        r.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok())
    }

    #[test]
    fn local_origins_and_hosts() {
        for o in ["http://localhost:5173", "http://127.0.0.1:8080", "https://localhost", "http://[::1]:3000", "http://localhost"] {
            assert!(is_local_origin(o), "{o} should be local");
        }
        for o in ["null", "http://evil.com", "http://localhost.evil.com", "http://127.0.0.1.nip.io:80", "http://localhost:", "http://localhost:80x", "file://", "http://[::1]x", "ftp://localhost"] {
            assert!(!is_local_origin(o), "{o} should not be local");
        }
        assert!(is_local_host("127.0.0.1:7880") && is_local_host("localhost:7880") && is_local_host("[::1]:7880"));
        assert!(!is_local_host("evil.com:7880") && !is_local_host("127.0.0.1") && !is_local_host(""));
    }

    #[tokio::test]
    async fn programs_without_an_origin_pass_unchanged() {
        let r = send("GET", "/git-lex/health", Some("127.0.0.1:7880"), None).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(acao(&r).is_none());
    }

    #[tokio::test]
    async fn a_localhost_page_may_read() {
        let r = send("GET", "/git-lex/health", Some("127.0.0.1:7880"), Some("http://localhost:5173")).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(acao(&r), Some("http://localhost:5173"));
    }

    #[tokio::test]
    async fn the_browser_preflight_is_answered() {
        let r = send("OPTIONS", "/git-lex/sq/abc/sparql", Some("localhost:7880"), Some("http://127.0.0.1:8000")).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert_eq!(acao(&r), Some("http://127.0.0.1:8000"));
        assert_eq!(r.headers().get(header::ACCESS_CONTROL_ALLOW_METHODS).unwrap(), "GET, POST");
    }

    #[tokio::test]
    async fn other_websites_are_refused_before_any_route_runs() {
        for o in ["http://evil.com", "null"] {
            let r = send("POST", "/git-lex/sq/abc/sparql", Some("127.0.0.1:7880"), Some(o)).await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{o}");
            assert!(acao(&r).is_none());
        }
    }

    #[tokio::test]
    async fn a_request_addressed_elsewhere_is_refused() {
        // DNS rebinding: an outside domain pointed at 127.0.0.1 keeps its own Host.
        let r = send("GET", "/git-lex/health", Some("rebind.evil.com:7880"), Some("http://rebind.evil.com:7880")).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = send("GET", "/git-lex/health", None, None).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }
}
