//! Who may do what to a store.
//!
//! gitlexd runs in one of two modes, read from the shared Subtexture
//! configuration (`auth_mode` in `config.toml`, or `SUBTEXTURE_AUTH_MODE`):
//!
//! - **permissive**, the default: a caller that sends no token may read and
//!   sync any store, as on a machine one person owns. A token that is sent
//!   must still be good, and a write made with one must be to the caller's
//!   own store.
//! - **enforced**: every read and write needs a token. A store is written
//!   only by its owner or the machine's owner, and read only by them or by
//!   those its graph is shared with.
//!
//! The rules themselves are tessera's, the same in every daemon of the
//! stack. This module supplies what they are asked about: the store, and
//! the description of its graph, which comes from the store's own
//! `.lex/repo.yml` (`visibility`, and `readable_by` when it is shared).
//!
//! With no Subtexture configuration on the machine the mode is permissive
//! and nothing here refuses anything.

use super::daemon::Soul;
use std::time::{Duration, Instant};
use tessera::{AuthMode, Caller, Denial, GraphDescriptor, StoreIdentity};

/// What a route does to the store it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// See what the store holds.
    Read,
    /// Change what the store holds, or drop it.
    Write,
}

/// The scope a service's token must carry for each need.
pub const READ_SCOPE: &str = "git-lex:read";
pub const WRITE_SCOPE: &str = "git-lex:write";

/// How long a mode read from disk is trusted before it is read again, so a
/// change of mode takes hold within moments and a request never waits on it.
const MODE_FRESH_FOR: Duration = Duration::from_secs(2);

/// The mode in force. A setting that cannot be read is treated as enforced:
/// a mistyped mode must never open a machine up.
pub fn auth_mode() -> AuthMode {
    static HELD: std::sync::Mutex<Option<(Instant, AuthMode)>> = std::sync::Mutex::new(None);
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, mode)) = *held
        && at.elapsed() < MODE_FRESH_FOR
    {
        return mode;
    }
    let mode = match tessera::SubtexturePaths::from_env().and_then(|p| p.auth_mode()) {
        Ok(mode) => mode,
        Err(e) => {
            eprintln!("warning: the auth mode could not be read ({}); running enforced until it can", e.0);
            AuthMode::Enforced
        }
    };
    *held = Some((Instant::now(), mode));
    mode
}

/// A store as the rules need it: its two names, its first commit, and the
/// description of its graph. Read from `.lex/repo.yml` each time, so a
/// change to who may read takes hold at the next request.
pub struct Described {
    pub org: String,
    pub store: String,
    pub genesis: String,
    pub graphs: Vec<GraphDescriptor>,
}

impl Described {
    /// None for a repository that has not been given both names: it cannot
    /// be addressed, so there is nothing to permit.
    pub fn of(soul: &Soul) -> Option<Described> {
        let y = crate::RepoYml::load(&soul.path);
        let (org, store) = (y.squad.clone()?, y.username.clone()?);
        let base = crate::store_root_at(&soul.path);
        // A soul's store belongs to the soul; any other store has no owner
        // to name and is the machine owner's.
        let owner = crate::soul_md::soul_kit_installed(&soul.path)
            .then(|| format!("{base}soul/Soul/{store}"));
        let graphs = vec![GraphDescriptor {
            graph: format!("{base}git-lex/NamedGraph/now"),
            kind: Some("now".to_string()),
            owner,
            // A word that is not one of the three is read as the strictest.
            visibility: tessera::Visibility::parse(y.visibility.as_deref()).unwrap_or(tessera::Visibility::Private),
            readable_by: y.readable_by.clone(),
        }];
        Some(Described { org, store, genesis: soul.genesis.clone(), graphs })
    }

    fn identity(&self) -> StoreIdentity<'_> {
        StoreIdentity::new(&self.org, &self.store).with_genesis(Some(&self.genesis))
    }

    /// Whether `caller` may do `need` to this store under `mode`.
    pub fn permits(
        &self,
        mode: AuthMode,
        caller: Option<&Caller>,
        need: Need,
        machine_owner: Option<&tessera::Owner>,
    ) -> Result<(), Denial> {
        match need {
            Need::Read => tessera::check_store_read(mode, caller, &self.identity(), &self.graphs, READ_SCOPE, machine_owner),
            Need::Write => tessera::check_store_write(mode, caller, &self.identity(), WRITE_SCOPE, machine_owner),
        }
    }

    /// Whether `caller` is this store's owner or the machine's: the two who
    /// are told where on disk the store is.
    pub fn is_owners(&self, caller: Option<&Caller>, machine_owner: Option<&tessera::Owner>) -> bool {
        caller.is_some_and(|c| machine_owner.is_some_and(|mo| mo.matches(c)) || self.identity().matches_caller(c))
    }
}

/// What a request to `method path` needs of the store it names: the two
/// names and the need. None for a path that names no store.
pub fn need_of(method: &axum::http::Method, path: &str) -> Option<(String, String, Need)> {
    let mut parts = path.trim_matches('/').split('/');
    if parts.next() != Some("git-lex") {
        return None;
    }
    let (org, store) = (parts.next()?, parts.next()?);
    let rest: Vec<&str> = parts.collect();
    let writes = *method == axum::http::Method::DELETE
        || (*method == axum::http::Method::POST && rest.last() == Some(&"sync"))
        || !matches!(*method, axum::http::Method::GET | axum::http::Method::POST | axum::http::Method::HEAD | axum::http::Method::OPTIONS);
    Some((org.to_string(), store.to_string(), if writes { Need::Write } else { Need::Read }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    #[test]
    fn a_route_reads_unless_it_syncs_or_deletes() {
        let need = |m: Method, p: &str| need_of(&m, p).map(|(o, s, n)| (o, s, n));
        let on = |n| Some(("sq".to_string(), "ann".to_string(), n));
        assert_eq!(need(Method::GET, "/git-lex/sq/ann/sparql"), on(Need::Read));
        assert_eq!(need(Method::POST, "/git-lex/sq/ann/sparql"), on(Need::Read));
        assert_eq!(need(Method::POST, "/git-lex/sq/ann/query"), on(Need::Read));
        assert_eq!(need(Method::GET, "/git-lex/sq/ann/link-birthdays"), on(Need::Read));
        assert_eq!(need(Method::POST, "/git-lex/sq/ann/sync"), on(Need::Write));
        assert_eq!(need(Method::DELETE, "/git-lex/sq/ann"), on(Need::Write));
        // A method no route takes is judged as the stricter need.
        assert_eq!(need(Method::PUT, "/git-lex/sq/ann/sparql"), on(Need::Write));
        // The machine's own routes name no store.
        for p in ["/git-lex/health", "/git-lex/stores", "/git-lex/whoami", "/other/sq/ann"] {
            assert_eq!(need(Method::GET, p), None, "{p}");
        }
    }

    fn described(visibility: tessera::Visibility, readable_by: &[&str]) -> Described {
        Described {
            org: "sq".into(),
            store: "ann".into(),
            genesis: "a".repeat(40),
            graphs: vec![GraphDescriptor {
                graph: "https://subtexture.org/sq/ann/git-lex/NamedGraph/now".into(),
                kind: Some("now".into()),
                owner: Some("https://subtexture.org/sq/ann/soul/Soul/ann".into()),
                visibility,
                readable_by: readable_by.iter().map(|s| s.to_string()).collect(),
            }],
        }
    }

    #[test]
    fn with_no_token_everything_is_allowed_only_while_permissive() {
        let d = described(tessera::Visibility::Private, &[]);
        for need in [Need::Read, Need::Write] {
            assert!(d.permits(AuthMode::Permissive, None, need, None).is_ok());
            let refused = d.permits(AuthMode::Enforced, None, need, None).unwrap_err();
            assert_eq!(refused.http_status(), 401);
        }
        // Even a public store is not written without a token once enforced.
        let public = described(tessera::Visibility::Public, &[]);
        assert!(public.permits(AuthMode::Enforced, None, Need::Write, None).is_err());
        assert!(!d.is_owners(None, None));
    }
}
