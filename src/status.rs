//! `git lex status`: is this repository set up, and is anything wrong.
//!
//! It reads; it never changes anything and never starts gitlexd. Every
//! problem it finds comes with one line saying what to do. It exits 1 when
//! there is a problem, so a script can rely on the exit code alone.

use std::path::{Path, PathBuf};

use git_lex::{find_git_root, gitlexd, resolve_kit_spec, Failure, Outcome, RepoYml};

use crate::hooks;

/// What gitlexd says about this repository's store.
struct Daemon {
    running: bool,
    holds_store: bool,
    synced_to: Option<String>,
    error: Option<String>,
}

struct Status {
    path: PathBuf,
    org: Option<String>,
    store: Option<String>,
    address: Option<String>,
    kit: String,
    kits: Vec<String>,
    is_soul: bool,
    hook: bool,
    registered: bool,
    daemon: Daemon,
    problems: Vec<String>,
}

pub(crate) fn cmd_status(json: bool) -> Outcome {
    let status = match gather() {
        Ok(s) => s,
        Err(message) => {
            if json {
                println!("{}", serde_json::json!({"ok": false, "message": message}));
                return Err(Failure::new(""));
            }
            return Err(Failure::new(message));
        }
    };
    if json {
        println!("{}", to_json(&status));
    } else {
        print!("{}", to_text(&status));
    }
    if status.problems.is_empty() { Ok(()) } else { Err(Failure::new("")) }
}

fn gather() -> Result<Status, String> {
    let root = find_git_root().ok_or_else(|| {
        String::from("fatal: this folder is not in a git repository.\nWhat to do: run `git lex init` here to make it a store.")
    })?;
    if !git_lex::layout::lex_dir(&root).is_dir() {
        return Err(format!(
            "fatal: {} is a git repository but not a git-lex store (it has no .lex/ folder).\n\
             What to do: run `git lex init` there.",
            root.display()
        ));
    }

    let yml = RepoYml::load(&root);
    let address = git_lex::store_root_at(&root);
    let named = address != git_lex::PLATFORM_ROOT;
    let kit = yml.domain_kit().map(|spec| resolve_kit_spec(&spec).2).unwrap_or_else(|| String::from("base"));
    let kits = git_lex::installed_kit_specs(&root).iter().map(|spec| resolve_kit_spec(spec).2).collect();
    let hook = hooks::hook_installed();
    let registered = in_registry(&root);
    let daemon = ask_gitlexd(&root);

    let mut problems = Vec::new();
    if !named {
        problems.push(String::from(
            "The store has no usable org and store name in .lex/repo.yml, so it has no address. \
             Run `git lex init --org <org> --store <name>` here to give it them.",
        ));
    }
    if !hook {
        problems.push(String::from(
            "The pre-commit hook is missing or damaged, so commits are not checked. \
             `git lex save` puts it back.",
        ));
    }
    if !registered {
        problems.push(String::from(
            "This repository is not in ~/.lex/repos.json, so gitlexd cannot find it. \
             Check that ~/.lex can be written to, then run any git-lex command here.",
        ));
    }
    if let Some(error) = &daemon.error {
        problems.push(format!("gitlexd holds this store but reports an error: {error}"));
    }

    Ok(Status {
        org: if named { yml.squad } else { None },
        store: if named { yml.username } else { None },
        address: named.then_some(address),
        is_soul: git_lex::soul_md::soul_kit_installed(&root),
        path: root,
        kit,
        kits,
        hook,
        registered,
        daemon,
        problems,
    })
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn in_registry(root: &Path) -> bool {
    let here = canonical(root);
    git_lex::registry_repos().iter().any(|p| canonical(p) == here)
}

/// Ask a running gitlexd about this store. A gitlexd that is not running is
/// not a problem: `git lex query`, `sync` and `save` start one when needed.
fn ask_gitlexd(root: &Path) -> Daemon {
    let mut daemon = Daemon { running: false, holds_store: false, synced_to: None, error: None };
    if !gitlexd::client::running() {
        return daemon;
    }
    daemon.running = true;
    let Ok(list) = gitlexd::client::stores() else { return daemon };
    let here = canonical(root);
    let entry = list.get("stores").and_then(|s| s.as_array()).and_then(|stores| {
        stores.iter().find(|s| {
            s.get("folder").and_then(|f| f.as_str()).is_some_and(|f| canonical(Path::new(f)) == here)
        })
    });
    if let Some(entry) = entry {
        let text = |key: &str| entry.get(key).and_then(|v| v.as_str()).map(String::from);
        daemon.holds_store = true;
        daemon.synced_to = text("synced_to");
        daemon.error = text("open_error").or_else(|| text("last_error"));
    }
    daemon
}

fn to_json(s: &Status) -> serde_json::Value {
    serde_json::json!({
        "ok": s.problems.is_empty(),
        "path": s.path.display().to_string(),
        "org": s.org,
        "store": s.store,
        "address": s.address,
        "kit": s.kit,
        "kits": s.kits,
        "isSoul": s.is_soul,
        "hook": s.hook,
        "registered": s.registered,
        "gitlexd": {
            "running": s.daemon.running,
            "holdsStore": s.daemon.holds_store,
            "syncedTo": s.daemon.synced_to,
        },
        "problems": s.problems,
    })
}

fn to_text(s: &Status) -> String {
    let mut out = String::new();
    let mut line = |label: &str, value: &str| out.push_str(&format!("{label:<10}{value}\n"));
    match (&s.org, &s.store) {
        (Some(org), Some(store)) => line("Store:", &format!("{org}/{store}")),
        _ => line("Store:", "no name yet"),
    }
    line("Address:", s.address.as_deref().unwrap_or("none"));
    line("Folder:", &s.path.display().to_string());
    let others: Vec<&str> = s.kits.iter().map(String::as_str).filter(|k| *k != s.kit).collect();
    if others.is_empty() {
        line("Kit:", &s.kit);
    } else {
        line("Kit:", &format!("{} (with {})", s.kit, others.join(", ")));
    }
    line("Soul:", if s.is_soul { "yes" } else { "no" });
    line("Hook:", if s.hook { "installed" } else { "MISSING" });
    line("Registry:", if s.registered { "listed in ~/.lex/repos.json" } else { "NOT LISTED" });
    let daemon = match (&s.daemon, s.daemon.running) {
        (_, false) => String::from("not running (starts by itself on the next query, sync or save)"),
        (d, true) if !d.holds_store => {
            String::from("running; does not hold this store yet (it joins on the next query, sync or save)")
        }
        (d, true) => match &d.synced_to {
            Some(sha) => format!("running, holds this store, synced to {}", &sha[..sha.len().min(7)]),
            None => String::from("running, holds this store, not synced yet"),
        },
    };
    line("gitlexd:", &daemon);
    if s.problems.is_empty() {
        out.push_str("\nAll good.\n");
    } else {
        out.push_str("\nProblems:\n");
        for p in &s.problems {
            out.push_str(&format!("  - {p}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(problems: Vec<String>) -> Status {
        Status {
            path: PathBuf::from("/tmp/notes"),
            org: Some("local".into()),
            store: Some("notes".into()),
            address: Some("https://repolex.ai/local/notes/".into()),
            kit: "soul".into(),
            kits: vec!["base".into(), "soul".into()],
            is_soul: true,
            hook: true,
            registered: true,
            daemon: Daemon { running: false, holds_store: false, synced_to: None, error: None },
            problems,
        }
    }

    #[test]
    fn a_good_store_says_all_good_and_json_is_ok() {
        let s = sample(vec![]);
        let text = to_text(&s);
        assert!(text.contains("Store:    local/notes"), "{text}");
        assert!(text.contains("Kit:      soul (with base)"), "{text}");
        assert!(text.ends_with("All good.\n"), "{text}");
        assert_eq!(to_json(&s)["ok"], true);
    }

    #[test]
    fn each_problem_is_listed_and_json_is_not_ok() {
        let s = sample(vec!["first thing".into(), "second thing".into()]);
        let text = to_text(&s);
        assert!(text.contains("Problems:\n  - first thing\n  - second thing\n"), "{text}");
        let json = to_json(&s);
        assert_eq!(json["ok"], false);
        assert_eq!(json["problems"].as_array().unwrap().len(), 2);
    }
}
