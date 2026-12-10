//! What the git-lex command line uses to reach a running gitlexd. Blocking,
//! localhost, short timeouts: a daemon that is not there must cost the
//! caller milliseconds, not seconds.

use std::path::Path;
use std::time::Duration;

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build()
        .into()
}

fn read(mut resp: ureq::http::Response<ureq::Body>) -> (u16, String, String) {
    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    (status, ct, body)
}

/// The error text a body carries, or the body itself.
fn error_text(status: u16, body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from))
        .unwrap_or_else(|| format!("HTTP {status}: {body}"))
}

/// Is a gitlexd answering on its port?
pub fn running() -> bool {
    health().is_some()
}

/// Make sure a gitlexd is answering, starting one if nothing is. The
/// daemon is started detached (its own process group, no terminal, no
/// output but its own log), so it outlives the git-lex command that started it and
/// belongs to no terminal; `gitlexd stop` ends it. Two commands starting
/// one at the same moment cannot produce two daemons: gitlexd binds its
/// port before it does anything else, and the copy that loses the bind
/// exits. Both callers then wait here for the one that won
/// (goodlux, 2026-09-22: `git lex query` starts gitlexd when it must, and
/// there is never more than one).
pub fn ensure_running() -> Result<(), String> {
    if running() {
        return Ok(());
    }
    let exe = gitlexd_exe().ok_or_else(|| {
        "gitlexd is not running and no gitlexd binary was found next to git-lex or on PATH. \
         Install git-lex again (`cargo install --path . --force --locked` from its repo)."
            .to_string()
    })?;
    let log = super::log_path();
    // The daemon writes its own log; giving it this log as stderr too would
    // write every line twice (it did, on the first install). Its stderr is
    // dropped: a copy that lost the port says so to nobody, and that is fine.
    let mut cmd = std::process::Command::new(&exe);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.spawn().map_err(|e| format!("could not start {}: {e}", exe.display()))?;
    // The child is not waited on. If it lost the port to another copy it
    // exits at once; the daemon that holds the port answers below.
    drop(child);
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        if running() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(format!(
        "started {} but nothing answered on {} within 60 s; its log is {}",
        exe.display(),
        super::base_url(),
        log.map(|p| p.display().to_string()).unwrap_or_else(|| "~/.lex/logs/gitlexd.log".into())
    ))
}

/// The gitlexd binary: the one installed next to this git-lex (cargo
/// install puts both in the same directory, and so does a build tree),
/// else whatever PATH has.
fn gitlexd_exe() -> Option<std::path::PathBuf> {
    let name = if cfg!(windows) { "gitlexd.exe" } else { "gitlexd" };
    if let Some(sibling) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(name)))
        && sibling.is_file() {
            return Some(sibling);
        }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

/// Where gitlexd serves the store of the repository at `root`:
/// `/git-lex/{squad}/{username}`, the two names in its `.lex/repo.yml`.
/// A repository without them has no address, and is told how to get one.
fn store_url(root: &Path) -> Result<String, String> {
    let y = crate::RepoYml::load(root);
    match (y.squad, y.username) {
        (Some(squad), Some(username)) => Ok(format!("{}/git-lex/{squad}/{username}", super::base_url())),
        _ => Err(format!(
            "{} has no squad and username in .lex/repo.yml, so gitlexd cannot serve it.\n\
             What to do: add two lines to .lex/repo.yml, `squad: <name>` and `username: <name>`, then run `git lex sync`.",
            root.display()
        )),
    }
}

pub fn health() -> Option<serde_json::Value> {
    let resp = agent(Duration::from_millis(800))
        .get(format!("{}/git-lex/health", super::base_url()))
        .call()
        .ok()?;
    let (status, _, body) = read(resp);
    (status == 200).then(|| serde_json::from_str(&body).ok()).flatten()
}

/// Tell gitlexd this soul's HEAD moved. Fire and forget: the caller does not
/// wait, and a gitlexd that is not running is not an error here.
pub fn nudge(root: &Path) {
    let Ok(store) = store_url(root) else { return };
    let _ = with_token(agent(Duration::from_millis(800)).post(format!("{store}/sync")), write_token(root)).send_empty();
}

/// Tell gitlexd to drop this soul: close its store and stop watching the
/// repository. Waits (briefly) for the answer, because the caller is about
/// to delete the store's directory. A gitlexd that is not running is fine.
pub fn forget(root: &Path) {
    let Ok(store) = store_url(root) else { return };
    let _ = with_token(agent(Duration::from_secs(10)).delete(store), write_token(root)).call();
}

/// Why `sync_and_wait` did not sync.
#[derive(Debug, PartialEq)]
pub enum SyncError {
    /// gitlexd does not hold this repository: it has no squad and username
    /// to be addressed by, or gitlexd answered 404 for its store. The caller
    /// can sync in-process instead.
    NotHeld(String),
    /// gitlexd holds the repository, or could not be asked, and the sync
    /// failed. Not something a sync in another process would fix.
    Failed(String),
}

/// Ask gitlexd to sync this soul and wait until it has. Returns the soul's
/// state as gitlexd reports it.
pub fn sync_and_wait(root: &Path) -> Result<serde_json::Value, SyncError> {
    let url = store_url(root).map_err(SyncError::NotHeld)?;
    let resp = with_token(agent(Duration::from_secs(3600)).post(format!("{url}/sync?wait=1")), write_token(root))
        .send_empty()
        .map_err(|e| SyncError::Failed(format!("gitlexd did not answer: {e}")))?;
    let (status, _, body) = read(resp);
    sync_outcome(status, &body)
}

/// Sort gitlexd's answer to a sync: 200 is the soul's state, 404 is a store
/// gitlexd does not hold (the only 404 its sync route sends), anything else
/// is a failed sync.
fn sync_outcome(status: u16, body: &str) -> Result<serde_json::Value, SyncError> {
    if status == 404 {
        return Err(SyncError::NotHeld(error_text(status, body)));
    }
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| SyncError::Failed(format!("gitlexd answered with something that is not JSON: {e}")))?;
    if status == 200 {
        Ok(v)
    } else {
        Err(SyncError::Failed(error_text(status, body)))
    }
}

/// The result of one query as gitlexd sent it: the content type and the
/// body (`application/sparql-results+json` or `application/n-triples`).
pub struct QueryResponse {
    pub content_type: String,
    pub body: String,
}

/// The token of whoever is at this command: the session's agent, or, from a
/// plain terminal, the person this machine belongs to. None when neither
/// has a key, and the query is then sent as a caller nobody knows.
fn caller_token() -> Option<String> {
    token_for(None)
}

/// The token to send with a request that changes the store at `root`.
///
/// The person this machine belongs to may change any store, so theirs is
/// always sent. An agent's is sent only for its own store: sent for another
/// one it would be refused, where a request with no token is let through on
/// a machine that is not enforced, and an agent saving in a repository that
/// is not its soul must still be able to have it synced there.
fn write_token(root: &Path) -> Option<String> {
    token_for(Some(root))
}

fn token_for(written: Option<&Path>) -> Option<String> {
    use crate::identity;
    let host = identity::host_dir()?;
    let session = super::session::session_soul().ok()?;
    let persons = (!session.from_harness())
        .then(|| identity::load_owner(&host).ok().flatten())
        .flatten()
        .and_then(|owner| crate::registry_entries().into_iter().find(|e| e.genesis.as_deref() == Some(owner.genesis.as_str())))
        .map(|e| std::path::PathBuf::from(e.path))
        .filter(|p| identity::has_key(p));
    let root = match (persons, written) {
        (Some(person), _) => person,
        (None, Some(written)) if !same_folder(written, &session.root) => return None,
        (None, _) => session.root,
    };
    identity::has_key(&root).then(|| identity::token(&root, &host, identity::now_secs()).ok()).flatten()
}

fn same_folder(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    real(a) == real(b)
}

/// `request` with the token, when there is one to send.
fn with_token<B>(request: ureq::RequestBuilder<B>, token: Option<String>) -> ureq::RequestBuilder<B> {
    match token {
        Some(token) => request.header("authorization", format!("Bearer {token}")),
        None => request,
    }
}

pub fn query(root: &Path, sparql: &str) -> Result<QueryResponse, String> {
    // Every query says who is asking.
    let mut request = agent(Duration::from_secs(3600))
        .post(format!("{}/sparql", store_url(root)?))
        .header("content-type", "application/sparql-query");
    if let Some(token) = caller_token() {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let resp = request
        .send(sparql)
        .map_err(|e| format!("gitlexd did not answer: {e}"))?;
    let (status, content_type, body) = read(resp);
    if status == 200 {
        Ok(QueryResponse { content_type, body })
    } else {
        Err(error_text(status, &body))
    }
}

/// The stores gitlexd holds, one row each. gitlexd answers with a plain
/// list, as every daemon of the stack does; one built before that wrapped
/// the list in an object, and its answer is read too, so a new command
/// line still works beside a gitlexd that has not been restarted yet.
pub fn stores() -> Result<Vec<serde_json::Value>, String> {
    let resp = with_token(agent(Duration::from_secs(5)).get(format!("{}/git-lex/stores", super::base_url())), caller_token())
        .call()
        .map_err(|e| format!("gitlexd did not answer: {e}"))?;
    let (status, _, body) = read(resp);
    if status == 200 {
        store_rows(&body)
    } else {
        Err(error_text(status, &body))
    }
}

fn store_rows(body: &str) -> Result<Vec<serde_json::Value>, String> {
    match serde_json::from_str(body).map_err(|e| e.to_string())? {
        serde_json::Value::Array(rows) => Ok(rows),
        serde_json::Value::Object(mut wrapped) => match wrapped.remove("stores") {
            Some(serde_json::Value::Array(rows)) => Ok(rows),
            _ => Err("gitlexd's list of stores was not a list".to_string()),
        },
        _ => Err("gitlexd's list of stores was not a list".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_outcome_sorts_not_held_from_failures() {
        let ok = sync_outcome(200, r#"{"synced_to":"abc"}"#).unwrap();
        assert_eq!(ok["synced_to"], "abc");
        assert!(matches!(
            sync_outcome(404, r#"{"error":"no store named s/u"}"#),
            Err(SyncError::NotHeld(e)) if e == "no store named s/u"
        ));
        // A 404 without a JSON body still means the store is not held.
        assert!(matches!(sync_outcome(404, ""), Err(SyncError::NotHeld(_))));
        assert!(matches!(sync_outcome(409, r#"{"error":"two folders"}"#), Err(SyncError::Failed(_))));
        assert!(matches!(sync_outcome(500, r#"{"error":"boom"}"#), Err(SyncError::Failed(_))));
        assert!(matches!(sync_outcome(200, "not json"), Err(SyncError::Failed(_))));
    }

    #[test]
    fn the_list_of_stores_is_read_plain_or_wrapped() {
        let plain = store_rows(r#"[{"store":"a"},{"store":"b"}]"#).unwrap();
        let wrapped = store_rows(r#"{"stores":[{"store":"a"},{"store":"b"}]}"#).unwrap();
        assert_eq!(plain, wrapped);
        assert_eq!(plain.len(), 2);
        assert!(store_rows(r#"{"error":"no"}"#).is_err());
        assert!(store_rows("3").is_err());
    }

    #[test]
    fn repo_without_names_is_not_held() {
        let dir = std::env::temp_dir().join(format!("gitlex-client-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let got = sync_and_wait(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(got, Err(SyncError::NotHeld(_))));
    }
}
