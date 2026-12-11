//! Kit configuration, TTL-loading, and install pipeline.
//!
//! Four concerns:
//!
//! 1. **Config readers** — `kit_config_init_prompts`, `kit_config_bool`,
//!    `kit_config_str`, `read_repo_yml_fields`: read-only access to
//!    `.lex/kit/**/kit.yml` and repo.yml.
//! 2. **TTL loader** — `find_kit_ttl`, `load_kit_into_store`: find and
//!    parse the kit's primary Turtle file into an ephemeral oxigraph
//!    store (used by SHACL-shape generation).
//! 3. **Install pipeline** — `fetch_kit_from_github`,
//!    `collect_init_variables`, `install_scaffold_files_from`,
//!    `install_scaffold_files_from_skip_existing`: everything that turns
//!    a kit spec into on-disk scaffolded files.
//! 4. **Kit lifecycle** — fetch/validate/install/remove optional kits
//!    (`fetch_and_validate_optional_kit`, `remove_kit_install_dir`, and the
//!    `cmd_kit_add`/`cmd_kit_remove` handlers in `main.rs`).

use oxigraph::io::RdfFormat;
use oxigraph::store::Store;
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(test)]
use std::time::SystemTime;

use crate::{
    canonical_kit_ontology_path, find_git_root, kit_install_dir_for_spec,
    resolve_kit_spec,
};

/// Scalar key:value fields of a repo.yml, via the ONE reader.
pub fn read_repo_yml_fields(path: &std::path::Path) -> HashMap<String, String> {
    crate::RepoYml::load_path(path).scalar_fields()
}

/// Current entries of one of repo.yml's two lists, via the ONE reader.
fn read_repo_yml_list(path: &std::path::Path, key: &str) -> Vec<String> {
    let y = crate::RepoYml::load_path(path);
    match key {
        "optional_kits" => y.optional_kits,
        "substrates" => y.substrates,
        other => unreachable!("unknown repo.yml list key: {other}"),
    }
}

/// Append an item to a flat YAML list in repo.yml. Creates the list if
/// missing. Idempotent — no duplicate entries. Preserves all other fields
/// and existing list entries.
fn append_repo_yml_list_item(
    path: &std::path::Path,
    key: &str,
    item: &str,
) -> std::io::Result<()> {
    let existing = fs::read_to_string(path).unwrap_or_default();
    let current = read_repo_yml_list(path, key);
    if current.iter().any(|s| s == item) {
        return Ok(());
    }
    let key_prefix = format!("{}:", key);
    let mut lines: Vec<String> = existing.lines().map(|s| s.to_string()).collect();
    let mut idx_of_key: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if line.trim().starts_with(&key_prefix) {
            idx_of_key = Some(i);
            break;
        }
    }
    match idx_of_key {
        Some(idx) => {
            let mut insert_at = idx + 1;
            for (i, line) in lines.iter().enumerate().skip(idx + 1) {
                let t = line.trim();
                if t.starts_with('-') {
                    insert_at = i + 1;
                } else if t.is_empty() {
                    continue;
                } else {
                    break;
                }
            }
            lines.insert(insert_at, format!("  - {}", item));
        }
        None => {
            if !lines.last().map(|l| l.is_empty()).unwrap_or(true) {
                lines.push(String::new());
            }
            lines.push(format!("{}:", key));
            lines.push(format!("  - {}", item));
        }
    }
    let mut content = lines.join("\n");
    if !content.ends_with('\n') { content.push('\n'); }
    fs::write(path, content)
}

/// Remove an item from a flat YAML list in repo.yml. If the list becomes
/// empty, also removes the key. Idempotent: removing an item that isn't
/// there is a no-op success.
fn remove_repo_yml_list_item(
    path: &std::path::Path,
    key: &str,
    item: &str,
) -> std::io::Result<()> {
    let existing = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };
    let key_prefix = format!("{}:", key);
    let lines: Vec<&str> = existing.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_list = false;
    let mut list_items_remaining = 0usize;
    let mut pending_key_line: Option<String> = None;
    for line in &lines {
        let t = line.trim();
        if t.starts_with(&key_prefix) {
            in_list = true;
            pending_key_line = Some(line.to_string());
            list_items_remaining = 0;
            continue;
        }
        if in_list {
            if let Some(rest) = t.strip_prefix('-') {
                let parsed_item = rest.trim().trim_matches('"').trim_matches('\'').to_string();
                if parsed_item == item {
                    continue;
                } else {
                    if let Some(key_line) = pending_key_line.take() {
                        out.push(key_line);
                    }
                    out.push(line.to_string());
                    list_items_remaining += 1;
                    continue;
                }
            } else if t.is_empty() {
                if pending_key_line.is_none() {
                    out.push(line.to_string());
                }
                continue;
            } else {
                in_list = false;
                if let Some(_dropped) = pending_key_line.take()
                    && matches!(out.last().map(|s| s.trim().is_empty()), Some(true)) {
                        out.pop();
                    }
                out.push(line.to_string());
                continue;
            }
        }
        out.push(line.to_string());
    }
    if in_list && pending_key_line.is_some() && list_items_remaining == 0
        && matches!(out.last().map(|s| s.trim().is_empty()), Some(true)) {
            out.pop();
        }
    let mut content = out.join("\n");
    if !content.ends_with('\n') { content.push('\n'); }
    fs::write(path, content)
}

/// Read the `optional_kits:` list from a repo.yml. Returns the kit specs
/// (e.g. `["repolex-ai/git-lex-kit-copia"]`). Empty if missing or absent.
///
/// Format:
/// ```yaml
/// optional_kits:
///   - repolex-ai/git-lex-kit-copia
///   - repolex-ai/git-lex-kit-ravel
/// ```
pub use crate::read_repo_yml_optional_kits;

/// The `substrates:` list, via the ONE reader.
pub fn read_repo_yml_substrates(path: &std::path::Path) -> Vec<String> {
    crate::RepoYml::load_path(path).substrates
}

/// Append a kit spec to `optional_kits:` in repo.yml. Creates the list if
/// missing. Idempotent — no duplicate entries. Preserves all other fields
/// and existing list entries.
pub fn append_optional_kit(path: &std::path::Path, spec: &str) -> std::io::Result<()> {
    append_repo_yml_list_item(path, "optional_kits", spec)
}

/// Remove a kit from `optional_kits:` in repo.yml, whatever ref its entry
/// carries and whether it is written short or as `org/repo`. If the list
/// becomes empty, also removes the `optional_kits:` key. Idempotent:
/// removing a kit that isn't there is a no-op success.
pub fn remove_optional_kit(path: &std::path::Path, spec: &str) -> std::io::Result<()> {
    let (org, repo, _) = resolve_kit_spec(spec);
    for listed in read_repo_yml_optional_kits(path) {
        let (o, r, _) = resolve_kit_spec(&listed);
        if o == org && r == repo {
            remove_repo_yml_list_item(path, "optional_kits", &listed)?;
        }
    }
    Ok(())
}

/// Write the base kit into repo.yml as `base_kit: <spec>`: in place of the
/// file's `base_kit:` line, whatever it holds, or as a new last line. No
/// other line is touched, so a `kit:` line that names the base kit (a
/// repository with no other kit) stays as it is and the file never holds
/// two `base_kit:` keys.
pub fn set_base_kit(path: &std::path::Path, spec: &str) -> std::io::Result<()> {
    let content = fs::read_to_string(path)?;
    let mut done = false;
    let mut out: Vec<String> = Vec::new();
    for line in content.lines() {
        if line.starts_with("base_kit:") {
            if !done {
                // A comment after the value stays, with the space before it.
                let tail = line.find(" #").map(|i| &line[line[..i].trim_end().len()..]).unwrap_or("");
                out.push(format!("base_kit: {spec}{tail}"));
                done = true;
            }
            continue;
        }
        out.push(line.to_string());
    }
    if !done {
        out.push(format!("base_kit: {spec}"));
    }
    fs::write(path, out.join("\n") + "\n")
}

/// Set the ref a kit is held at, in repo.yml: its `kit:` line or its entry
/// under `optional_kits:` becomes `<kit>@<at>`. The base kit has its own
/// line and its own writer, `set_base_kit`. Only that one value is
/// rewritten; every other line, comment and the value's own spelling of the
/// kit (short or `org/repo`) stay as they were. Returns whether the kit was
/// found in the file.
pub fn set_kit_ref(path: &std::path::Path, kit: &str, at: &str) -> std::io::Result<bool> {
    let content = fs::read_to_string(path)?;
    let (want_org, want_repo, _) = resolve_kit_spec(kit);
    let mut found = false;
    let mut in_optional = false;
    let mut out: Vec<String> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        // Where the value starts, if this line can hold a kit.
        let lead = if indent.is_empty() && trimmed.starts_with("kit:") {
            in_optional = false;
            Some("kit:")

        } else if indent.is_empty() && !trimmed.is_empty() && !trimmed.starts_with('#') {
            in_optional = trimmed.starts_with("optional_kits:");
            None
        } else if in_optional && trimmed.starts_with("- ") {
            Some("-")
        } else {
            None
        };
        if let Some(lead) = lead {
            let rest = &trimmed[lead.len()..];
            let value_at = rest.len() - rest.trim_start().len();
            let (gap, rest) = rest.split_at(value_at);
            // The value ends at a comment or the end of the line.
            let value = match rest.find(" #") {
                Some(i) => &rest[..i],
                None => rest,
            }
            .trim_end();
            let tail = &rest[value.len()..];
            let quote = value.chars().next().filter(|c| (*c == '"' || *c == '\'') && value.len() > 1 && value.ends_with(*c));
            let bare = match quote {
                Some(_) => &value[1..value.len() - 1],
                None => value,
            };
            let (org, repo, _) = resolve_kit_spec(bare);
            if !bare.is_empty() && org == want_org && repo == want_repo {
                let q = quote.map(String::from).unwrap_or_default();
                out.push(format!("{indent}{lead}{gap}{q}{}@{at}{q}{tail}", crate::split_kit_ref(bare).0));
                found = true;
                continue;
            }
        }
        out.push(line.to_string());
    }
    if found {
        let mut text = out.join("\n");
        if content.ends_with('\n') {
            text.push('\n');
        }
        fs::write(path, text)?;
    }
    Ok(found)
}

/// The kits a kit needs, from `requires:` in the kit.yml text. `extends:`
/// is read the same way: kits declared what they build on under that key
/// before `requires:` existed. A value is one name, a list in brackets, or
/// a list of `- name` lines; each name is a kit's short name or `org/repo`.
pub fn parse_kit_requires(kit_yml: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut in_list = false;
    let mut take = |value: &str| {
        let value = value.split(" #").next().unwrap_or("").trim().trim_matches(|c| c == '"' || c == '\'');
        if !value.is_empty() && !out.iter().any(|v| v == value) {
            out.push(value.to_string());
        }
    };
    for line in kit_yml.lines() {
        let at_margin = !line.starts_with([' ', '\t']);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if at_margin {
            in_list = false;
            let Some(value) = trimmed.strip_prefix("requires:").or_else(|| trimmed.strip_prefix("extends:")) else {
                continue;
            };
            let value = value.split(" #").next().unwrap_or("").trim();
            match value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
                Some(items) => items.split(',').for_each(&mut take),
                None if value.is_empty() => in_list = true,
                None => take(value),
            }
        } else if in_list {
            if let Some(item) = trimmed.strip_prefix("- ") {
                take(item);
            }
        }
    }
    out
}

/// The kits the kit installed at `kit_dir` needs that the repository at
/// `root` does not list, by the name the kit gave them. A need is met by
/// an installed kit with that short name, or that `org/repo`.
pub fn missing_requirements(root: &std::path::Path, kit_dir: &std::path::Path) -> Vec<String> {
    let installed: Vec<(String, String, String)> = crate::installed_kit_specs(root).iter().map(|s| resolve_kit_spec(s)).collect();
    parse_kit_requires(&fs::read_to_string(kit_dir.join("kit.yml")).unwrap_or_default())
        .into_iter()
        .filter(|need| {
            let need = crate::split_kit_ref(need).0;
            !match need.split_once('/') {
                Some((org, repo)) => installed.iter().any(|(o, r, _)| o == org && r == repo),
                None => installed.iter().any(|(_, _, short)| short == need),
            }
        })
        .collect()
}

/// The installed kits of the repository at `root` that need the kit with
/// short name `short` (and repository `org/repo`), as written in repo.yml.
pub fn kits_requiring(root: &std::path::Path, org: &str, repo: &str, short: &str) -> Vec<String> {
    crate::installed_kit_specs(root)
        .into_iter()
        .filter(|spec| {
            let (o, r, _) = resolve_kit_spec(spec);
            if o == org && r == repo {
                return false;
            }
            let text = fs::read_to_string(crate::existing_kit_dir(root, &o, &r).join("kit.yml")).unwrap_or_default();
            parse_kit_requires(&text).iter().any(|need| {
                let need = crate::split_kit_ref(need).0;
                need == short || need == format!("{org}/{repo}")
            })
        })
        .collect()
}

/// Kit scope as declared by `scope:` in the kit's kit.yml.
///
/// - `Base`: ships system ontologies/UI for every repo. Implicit; always
///   installed first by init. Only one base kit per repo.
/// - `Domain`: the repo's primary kit (soul, squad, lab, etc.). Recorded
///   in `repo.yml`'s `kit:` field. Exactly one per repo.
/// - `Optional`: add-on kits (copia, ravel and others). Tracked in
///   `repo.yml`'s `optional_kits:` list. Zero or more per repo.
///
/// If a kit's kit.yml omits `scope:`, default is `Domain` (back-compat —
/// every pre-scope kit was a domain kit).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KitScope {
    Base,
    Domain,
    Optional,
}

impl KitScope {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "base" => Some(KitScope::Base),
            "domain" => Some(KitScope::Domain),
            "optional" => Some(KitScope::Optional),
            _ => None,
        }
    }
}

/// Read the `scope:` field from a kit's kit.yml. Returns `KitScope::Domain`
/// if the field is missing (back-compat).
///
/// The kit_dir is the on-disk install location of the kit (e.g.
/// `.lex/kit/repolex-ai/git-lex-kit-copia/`).
pub fn read_kit_scope(kit_dir: &std::path::Path) -> KitScope {
    let path = kit_dir.join("kit.yml");
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return KitScope::Domain,
    };
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') { continue; }
        if let Some(val) = line.strip_prefix("scope:")
            && let Some(s) = KitScope::parse(val) {
                return s;
            }
    }
    KitScope::Domain
}

/// Read the `init_prompts:` list from a kit's kit.yml. Returns the variable
/// names the kit wants init to prompt for. Empty list if missing or absent.
pub fn kit_config_init_prompts(kit_name: &str) -> Vec<String> {
    let root = match find_git_root() {
        Some(r) => r,
        None => return Vec::new(),
    };
    let config_path = kit_install_dir_for_spec(&root, kit_name).join("kit.yml");
    let content = match fs::read_to_string(&config_path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let parsed: serde_yaml::Value = match serde_yaml::from_str(&content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    parsed
        .get("init_prompts")
        .and_then(|v| v.as_sequence())
        .map(|seq| {
            seq.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Read a boolean config value from the kit's kit.yml. Recognizes `true`
/// and `yes` as true; everything else (including missing) returns `default`.
pub fn kit_config_bool(kit: &str, key: &str, default: bool) -> bool {
    let root = match find_git_root() {
        Some(r) => r,
        None => return default,
    };
    let config_path = kit_install_dir_for_spec(&root, kit).join("kit.yml");
    let content = match fs::read_to_string(&config_path) {
        Ok(c) => c,
        Err(_) => return default,
    };
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') { continue; }
        if let Some(val) = line.strip_prefix(&format!("{}:", key)) {
            let val = val.trim();
            return val == "true" || val == "yes";
        }
    }
    default
}

/// Read a string config value from the kit's kit.yml file.
pub fn kit_config_str(kit: &str, key: &str) -> Option<String> {
    let root = find_git_root()?;
    let config_path = kit_install_dir_for_spec(&root, kit).join("kit.yml");
    let content = fs::read_to_string(&config_path).ok()?;
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') { continue; }
        if let Some(val) = line.strip_prefix(&format!("{}:", key)) {
            let val = val.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Find the kit TTL file path. Tries {kit}.ttl first, then any .ttl in the kit dir.
///
/// Lookup order:
///   1. `.lex/ontology/{short}/{short}.ttl`        — canonical
///   2. any non-shapes `.ttl` in `.lex/ontology/{short}/` — fallback
///   3. `.lex/kit/{org}/{repo}/{short}.ttl`        — legacy
pub fn find_kit_ttl(kit: &str) -> Option<PathBuf> {
    let root = find_git_root()?;
    // repo.yml decides what is installed (#17); a folder on disk does not.
    if !crate::is_kit_installed(&root, kit) {
        return None;
    }
    let (_, _, short_name) = resolve_kit_spec(kit);

    let try_dir = |dir: &PathBuf| -> Option<PathBuf> {
        let primary = dir.join(format!("{}.ttl", short_name));
        if primary.exists() {
            return Some(primary);
        }
        if dir.exists() {
            return fs::read_dir(dir).ok()
                .and_then(|entries| entries.filter_map(|e| e.ok())
                    .find(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        name.ends_with(".ttl") && !name.contains("shapes")
                    })
                    .map(|e| e.path()));
        }
        None
    };

    // Static kit: THE canonical path first (the contract — see
    // `canonical_kit_ontology_path`). Consumers may rely on this path alone.
    let canonical = canonical_kit_ontology_path(&root, kit);
    if canonical.exists() { return Some(canonical); }

    // Resilience tier: any non-shapes .ttl already in the canonical kit dir
    // (covers a kit that ships its TTL under a different filename — rare).
    let static_dir = crate::layout::kit_ontology_dir(&root, &short_name);
    if let Some(p) = try_dir(&static_dir) { return Some(p); }

    // Legacy fallback: .lex/kit/{org}/{repo}/{short}.ttl
    let kit_dir = kit_install_dir_for_spec(&root, kit);
    let legacy = kit_dir.join(format!("{}.ttl", short_name));
    if legacy.exists() {
        return Some(legacy);
    }
    None
}

/// Load a kit's ontology into an in-memory oxigraph store for SPARQL
/// querying, together with EVERY other installed kit's vocabulary — the view
/// shape generation needs to resolve a parent class living in another kit
/// (#104).
///
/// `Ok(None)` = the kit ships no ontology TTL (legitimate — nothing to load).
/// `Err` = the target kit's TTL exists but could not be read or PARSED, and
/// that must be loud: a silently-skipped broken ontology means no SHACL
/// shapes, validation "skipped", and object properties emitted as string
/// literals (the ontology is the trust boundary).
///
/// There is no single-kit loader: a vocabulary read in isolation cannot
/// answer what its classes inherit.
///
/// A class declares `rdfs:subClassOf git-lex:Thing`, and Thing's properties are
/// declared in the BASE kit. Reading one kit's TTL into an empty store means
/// the parent is simply not present, so the
/// chain cannot be walked and every inherited property reaches no shape. Same
/// file walk `load_ontology_graph` already performs: the `.lex/ontology/`
/// mirror is the one source of truth for installed vocabulary, and this is a
/// second READER of it, not a second copy.
///
/// Deliberately a fresh in-memory store rather than a query against the
/// persistent ontology graph. Shape generation touches no database, and
/// `kit-update` regenerates shapes at a moment when the stored graph has not
/// necessarily been reloaded — pointing the generator at the database would
/// create an ordering dependency between two steps of one command, which is
/// the shape of #102.
///
/// Failure policy is split on purpose. The TARGET kit's TTL stays strict —
/// `Err`, because a broken ontology must never silently
/// yield empty shapes. Every OTHER kit is best-effort with a LOUD warning that
/// names the consequence: one unrelated broken vocabulary should not block this
/// kit's shapes, but it must not quietly delete inherited properties either.
pub fn load_all_kit_ontologies_into_store(kit: &str) -> Result<Option<Store>, String> {
    let Some(target_ttl) = find_kit_ttl(kit) else { return Ok(None) };
    let target_content = fs::read_to_string(&target_ttl)
        .map_err(|e| format!("cannot read {}: {}", target_ttl.display(), e))?;
    let store = load_ttl_str(&target_content, &target_ttl.display().to_string())?;

    let Some(root) = find_git_root() else { return Ok(Some(store)) };
    let others = crate::installed_vocabulary_ttls(&root);

    for path in others {
        if path == target_ttl {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        if let Err(e) = store.load_from_reader(RdfFormat::Turtle, Cursor::new(bytes)) {
            let rel = path.strip_prefix(&root).unwrap_or(&path);
            eprintln!(
                "warning: could not load {} while generating shapes for '{}' ({e}) — any \
property '{}' inherits from a class declared there will be MISSING from these \
shapes. Fix that TTL and re-run `git lex kit-update`.",
                rel.display(), kit, kit
            );
        }
    }
    Ok(Some(store))
}

/// Load Turtle TEXT into a fresh in-memory store — the ONE way git-lex reads
/// TTL content (a real parse queried with SPARQL; never line scanning).
/// `label` names the source in the error message.
pub fn load_ttl_str(content: &str, label: &str) -> Result<Store, String> {
    let store = Store::new().map_err(|e| format!("store init failed: {}", e))?;
    store
        .load_from_reader(RdfFormat::Turtle, Cursor::new(content.as_bytes()))
        .map_err(|e| format!("TTL parse error in {}: {}", label, e))?;
    Ok(store)
}

// ─── install pipeline ──────────────────────────────────────────

/// The `name:` a kit declares in its own kit.yml — the kit's statement of what
/// it is, independent of the directory it happens to be sitting in.
///
/// Deliberately reads only a top-level `name:` line: a nested `name:` under
/// some other key is not the kit's identity, and treating it as such would
/// make the identity check itself a source of false refusals.
pub fn declared_kit_name(yml: &str) -> Option<String> {
    yml.lines()
        .find(|l| !l.starts_with(char::is_whitespace) && l.trim_start().starts_with("name:"))
        .and_then(|l| l.trim().strip_prefix("name:"))
        .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|v| !v.is_empty())
}

/// Display form for a commit id — first 8 chars, or the whole thing if it is
/// somehow shorter. Display only: the full sha is what gets recorded, because
/// a truncated id is an identity you cannot compare later.
pub fn short_sha(sha: &str) -> &str {
    &sha[..8.min(sha.len())]
}

/// The file inside an installed kit that records WHICH commit was fetched.
///
/// Lives at `.lex/kit/<org>/<repo>/.kit-sha`, inside the kit's own directory,
/// because it describes THIS install and nothing else. `fetch_kit_for_update`
/// wipes that directory before every fetch, so the marker cannot outlive the
/// bytes it describes — a stale marker is not possible by construction.
pub const KIT_SHA_FILE: &str = ".kit-sha";

/// The commit currently installed for a kit, if it was recorded.
///
/// `None` means "installed before this marker existed, or fetched while the
/// remote was unreachable" — NOT "up to date". Callers must report unknown as
/// unknown; an absent receipt is a gap in the record, never a clean bill.
pub fn installed_kit_sha(kit_dir: &std::path::Path) -> Option<String> {
    let s = fs::read_to_string(kit_dir.join(KIT_SHA_FILE)).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Write the fetched commit into the kit's install directory.
///
/// Best-effort: a kit whose bytes landed but whose receipt could not be
/// written is still a working kit, so this never fails the update. It does
/// warn, because silently having no receipt is the condition this
/// mechanism exists to prevent.
pub fn record_kit_sha(kit_dir: &std::path::Path, sha: &str) {
    if let Err(e) = fs::write(kit_dir.join(KIT_SHA_FILE), format!("{}\n", sha)) {
        eprintln!("warning: kit fetched but its version receipt could not be written to {}: {}",
            kit_dir.join(KIT_SHA_FILE).display(), e);
        eprintln!("         the kit works; `git lex kit-update` just will not be able to tell you what changed next time.");
    }
}

/// Resolve a kit's remote `main` tip WITHOUT cloning or fetching it.
///
/// `git ls-remote` over https needs no auth, no API token, and hits no rate
/// limit, and git is already a hard dependency — so this costs one round trip
/// and gives the one fact the tarball fetch cannot carry. The tarball is an
/// archive of `refs/heads/main` with no commit id inside it, so without this
/// kit-update could report success without being able to say what it had
/// actually landed.
///
/// Returns `None` on any failure. The caller reports that as unknown rather
/// than guessing — a wrong version claim is worse than no version claim.
pub fn remote_kit_sha(kit_spec: &str) -> Option<String> {
    let (org, repo, _) = resolve_kit_spec(kit_spec);
    let url = format!("https://github.com/{}/{}", org, repo);
    let at = match crate::split_kit_ref(kit_spec).1 {
        // A whole commit id names itself; there is nothing to ask.
        Some(at) if at.len() == 40 && at.bytes().all(|b| b.is_ascii_hexdigit()) => return Some(at.to_lowercase()),
        Some(at) => at,
        None => "main",
    };
    let (peeled, tag, head) = (format!("refs/tags/{at}^{{}}"), format!("refs/tags/{at}"), format!("refs/heads/{at}"));
    let out = Command::new("git")
        .args(["ls-remote", &url, &peeled, &tag, &head])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    pick_ref_sha(&String::from_utf8_lossy(&out.stdout), at)
}

/// The newest release among `git ls-remote --tags` lines: the highest tag
/// of the form `v1.2.3` or `1.2.3`. Any other tag (a pre-release, a name)
/// is not a release.
fn pick_newest_release(ls_remote: &str) -> Option<String> {
    ls_remote
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(_, name)| name.trim().strip_prefix("refs/tags/"))
        .filter(|tag| !tag.ends_with("^{}"))
        .filter_map(|tag| {
            let mut parts = tag.strip_prefix('v').unwrap_or(tag).split('.');
            let version: [u64; 3] = [parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?];
            parts.next().is_none().then_some((version, tag))
        })
        .max_by_key(|(version, _)| *version)
        .map(|(_, tag)| tag.to_string())
}

/// The newest release tag of a kit's repository: `Ok(None)` when it has no
/// release, and an error when the repository could not be asked. The two
/// are kept apart because a kit that has releases must not be installed
/// from `main` only because the question failed.
pub fn newest_release_tag(kit_spec: &str) -> crate::Outcome<Option<String>> {
    let (org, repo, _) = resolve_kit_spec(kit_spec);
    let url = format!("https://github.com/{org}/{repo}");
    let out = Command::new("git")
        .args(["ls-remote", "--tags", &url])
        // A repository that does not exist answers with a request to sign
        // in. Fail instead of asking at the keyboard.
        .env("GIT_TERMINAL_PROMPT", "0")
        .output();
    match out {
        Ok(out) if out.status.success() => Ok(pick_newest_release(&String::from_utf8_lossy(&out.stdout))),
        _ => Err(crate::Failure::new([
            format!("Could not ask {url} for its releases."),
            String::from("Check the kit's name and that GitHub can be reached."),
            format!("To install without asking, name a ref: {org}/{repo}@main"),
        ].join("\n"))),
    }
}

/// What a newly installed kit is written as in repo.yml, and so what is
/// fetched: `org/repo@ref` with the ref the caller gave; without one, the
/// entry repo.yml already has for this kit (`listed`), so a second init
/// does not move a kit; without that, the kit's newest release; and for a
/// kit with no release, plain `org/repo`, which follows its `main` branch.
pub fn install_spec(given: &str, listed: Option<&str>) -> crate::Outcome<String> {
    let (org, repo, _) = resolve_kit_spec(given);
    let kit = format!("{org}/{repo}");
    if let Some(at) = crate::split_kit_ref(given).1 {
        return Ok(format!("{kit}@{at}"));
    }
    if let Some(listed) = listed {
        let (o, r, _) = resolve_kit_spec(listed);
        if o == org && r == repo {
            return Ok(match crate::split_kit_ref(listed).1 {
                Some(at) => format!("{kit}@{at}"),
                None => kit,
            });
        }
    }
    Ok(match newest_release_tag(&kit)? {
        Some(tag) => format!("{kit}@{tag}"),
        None => kit,
    })
}

/// From `git ls-remote` lines, the commit `at` names: the commit an
/// annotated tag points at, else a plain tag, else a branch.
fn pick_ref_sha(ls_remote: &str, at: &str) -> Option<String> {
    let found: Vec<(&str, &str)> = ls_remote.lines().filter_map(|l| l.split_once('\t')).collect();
    [format!("refs/tags/{at}^{{}}"), format!("refs/tags/{at}"), format!("refs/heads/{at}")]
        .iter()
        .find_map(|want| found.iter().find(|(_, name)| name.trim() == want).map(|(sha, _)| sha.trim().to_string()))
        .filter(|sha| sha.len() >= 7)
}

/// Fetch a kit tarball from GitHub and extract it into `target_dir`.
///
/// Uses `curl | tar --strip-components=1` so the extract goes straight
/// to `target_dir` without a nested `{repo}-main/` directory. Preserves
/// symlinks natively, which a copy step would dereference.
///
/// No kit ships a symlink today; preserving them is the right default for
/// arbitrary kit content.
///
/// Returns true on success (and if at least one file was extracted).
pub fn fetch_kit_from_github(kit_spec: &str, target_dir: &std::path::Path) -> crate::Outcome<bool> {
    fetch_kit_at(kit_spec, target_dir, None)
}

/// Fetch a kit at one exact commit when it is known. An archive of `main`
/// can come back stale for a short while after a push (GitHub caches it), and
/// kit-update would then record the new commit id over the old files (a
/// removed hook would stay installed). Fetching by id gives exactly that
/// commit.
pub fn fetch_kit_at(kit_spec: &str, target_dir: &std::path::Path, sha: Option<&str>) -> crate::Outcome<bool> {
    let (org, repo, _) = resolve_kit_spec(kit_spec);
    let url = match sha {
        Some(sha) => format!("https://github.com/{}/{}/archive/{}.tar.gz", org, repo, sha),
        None => match crate::split_kit_ref(kit_spec).1 {
            Some(at) => format!("https://github.com/{}/{}/archive/{}.tar.gz", org, repo, at),
            None => format!("https://github.com/{}/{}/archive/refs/heads/main.tar.gz", org, repo),
        },
    };

    // Extract the tarball directly into target_dir using --strip-components=1
    // to drop the top-level "git-lex-kit-{name}-main/" directory. Extracting
    // in-place preserves symlinks (tar honors them natively); any round trip
    // through a copy step dereferences them.
    fs::create_dir_all(target_dir).ok();

    let status = Command::new("curl")
        .args(["-sL", "--fail", "-o", "-", &url])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|curl| {
            Command::new("tar")
                .args([
                    "xzf",
                    "-",
                    "-C",
                    &target_dir.to_string_lossy(),
                    "--strip-components=1",
                ])
                .stdin(curl.stdout.unwrap())
                .status()
        });

    match status {
        Ok(s) if s.success() => {
            // Verify we actually got files (curl --fail should prevent empty
            // extracts, but be safe).
            let has_files = fs::read_dir(target_dir)
                .ok()
                .map(|entries| entries.count() > 0)
                .unwrap_or(false);
            if !has_files {
                return Ok(false);
            }

            // IDENTITY CHECK — the fetch succeeding does not mean you got the
            // kit you asked for. GitHub serves renamed repos through a
            // redirect, so `git lex init --kit solo` follows
            // git-lex-kit-solo -> git-lex-kit-soul, lands SOUL bytes in a
            // directory named ...-solo, prints "installed", and exits 0. The
            // ontology then installs under its REAL short name (soul) while
            // repo.yml permanently records the requested one (solo), so every
            // type lookup hunts under `solo` and finds nothing: `create note`
            // says "Unknown document type", `list` returns []. A brand-new
            // repo, apparently installed, structurally empty.
            //
            // A genuinely missing kit fails loudly and correctly. The redirect
            // is the ONLY way to reach the quiet half-success.
            //
            // The check lives HERE, inside the fetch, rather than in any of
            // the four call sites — a gate the callers could forget to call is
            // a gate that will eventually not be called.
            let (_, _, requested_short) = resolve_kit_spec(kit_spec);
            match fs::read_to_string(target_dir.join("kit.yml")) {
                Ok(yml) => {
                    let declared = declared_kit_name(&yml);
                    if let Some(declared) = declared
                        && declared != requested_short {
                            eprintln!(
                                "There is no kit called '{}'. It was renamed to '{}'.",
                                requested_short, declared
                            );
                            eprintln!(
                                "Run your command again with '{}' instead — for example: \
                                 git lex init --kit {}",
                                declared, declared
                            );
                            eprintln!("Nothing was installed.");
                            // THE PROSE ABOVE IS FOR SOMEONE SETTING UP A REPO,
                            // not for us: it gives the one instruction in plain
                            // words. It does not lead with the mechanism
                            // (redirects), use internal words (ontology, document
                            // type), or describe an outcome the reader has never
                            // seen.
                            //
                            // The mechanism, for whoever debugs this later: GitHub
                            // serves renamed repos through a redirect, so the fetch
                            // succeeds and returns a DIFFERENT kit. Installing it
                            // would record the requested short name in repo.yml
                            // while the ontology installs under the real one, and
                            // every type lookup would then miss. The diagnosis
                            // belongs here in the source; the instruction belongs
                            // on the terminal.
                            //
                            // Take the wrong bytes with us. Leaving
                            // .lex/kit/<org>/git-lex-kit-solo/ on disk holding
                            // SOUL content is the exact artifact this gate
                            // exists to prevent, and someone reading the tree
                            // after a failed init would reasonably conclude the
                            // kit installed. A later init clears the whole
                            // kit root anyway; that is a reason it is harmless,
                            // not a reason to leave a lie on disk.
                            if let Err(e) = fs::remove_dir_all(target_dir) {
                                eprintln!(
                                    "       (could not remove the partial install at {}: {} — delete it by hand)",
                                    target_dir.display(), e
                                );
                            }
                            // Fail here rather than returning false: every
                            // caller's failure branch blames the network and
                            // tells you to check the repo exists. Both are
                            // false here — the repo exists and the fetch
                            // worked. A precise diagnosis followed by a wrong
                            // one misleads, so the precise one gets the last
                            // word.
                            return Err(crate::Failure::new(""));
                        }
                }
                Err(_) => {
                    // No kit.yml means identity cannot be confirmed. Say so
                    // rather than passing silently — an unverifiable install
                    // must not be quiet. Same register as the branch above:
                    // say what happened and what it means for the reader, not
                    // what the file layout is.
                    eprintln!(
                        "Note: this kit does not say which kit it is, so git-lex could not check \
                         that '{}' is what you actually got. Installing it anyway.",
                        requested_short
                    );
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Interactively prompt the user for each kit-declared init variable and
/// return the collected name→value map. Re-uses existing values from repo.yml
/// if present (supports idempotent re-init).
pub fn collect_init_variables(kit_name: &str, existing: &HashMap<String, String>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    // The `{kit}` template variable is the short name ("soul"), not the full
    // spec ("repolex-ai/git-lex-kit-soul"), because that's what templates want
    // to embed (e.g. `{kit}.memory.confidence`).
    let (_, _, short) = resolve_kit_spec(kit_name);
    out.insert("kit".to_string(), short);
    for name in kit_config_init_prompts(kit_name) {
        if let Some(v) = existing.get(&name) {
            out.insert(name, v.clone());
            continue;
        }
        eprint!("{}: ", name);
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap_or_default();
        let value = input.trim().to_string();
        if !value.is_empty() {
            out.insert(name, value);
        }
    }
    out
}

/// Install scaffold files from the kit into the repo root.
/// Scaffold files live in .lex/kit/scaffold/ and mirror the repo structure.
/// Raw byte-for-byte copy — no template processing, no variable substitution.
/// Always overwrites existing files. Symlinks are preserved as symlinks
/// (not dereferenced) — a general property of the copy; no kit ships a
/// scaffold symlink.
///
/// A `.claude/skills` symlink can still dangle in a repo, in two ways:
///
/// - KIT-BORN: a repo that committed a scaffold symlink from a kit that
///   shipped one. Cannot recur — no kit ships a scaffold symlink.
///
/// - MIGRATION-ORPHANED: a repo creates a WORKING symlink by hand, then
///   something later empties the directory it points at — for example
///   kit-update creating `Soul/Skill/` alongside a lowercase `skill/`, and a
///   later commit deleting the last file under `skill/` without knowing a
///   symlink points there.
///
/// The second is the live hazard. The lowercase `skill/` → `Soul/Skill/`
/// rename is exactly the move that causes it, and nothing warns on either
/// side. Note also that test/test-soul is a fixture where lowercase `skill/`
/// EXISTS and the link resolves, so removing the lowercase name breaks it.
///
/// These are infrastructure files the kit owns: .claude/, AGENTS.md, hooks,
/// etc. Agents don't edit them.
// NOTE: "Agents don't edit them" is the load-bearing assumption. It holds
// because the one agent-edited file in .claude/ — settings.json (identity +
// COPIA_CONFIG) — is special-cased through setup_substrate_claude, NOT this
// always-overwrite path. GUARD-RAIL: if a kit ever ships settings.json (or any
// other agent-touched file) in scaffold/, this path would silently clobber the
// agent's edits on every kit-update. Keep agent-editable files OUT of
// scaffold/, or route them through a drift-aware/merge path.
pub fn install_scaffold_files_from(kit_dir: &std::path::Path) -> usize {
    let root = match find_git_root() {
        Some(r) => r,
        None => return 0,
    };

    let mut count = 0;

    fn install_recursive(
        src_dir: &std::path::Path,
        dest_dir: &std::path::Path,
        keep: &[PathBuf],
        count: &mut usize,
    ) {
        let entries = match fs::read_dir(src_dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let src = entry.path();
            let name = entry.file_name();
            let dest = dest_dir.join(&name);

            let meta = match fs::symlink_metadata(&src) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let ft = meta.file_type();

            if ft.is_symlink() {
                let target = match fs::read_link(&src) {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                fs::create_dir_all(dest.parent().unwrap_or(&dest)).ok();
                if dest.symlink_metadata().is_ok() {
                    if dest.is_dir() && !dest.is_symlink() {
                        let _ = fs::remove_dir_all(&dest);
                    } else {
                        let _ = fs::remove_file(&dest);
                    }
                }
                #[cfg(unix)]
                {
                    if std::os::unix::fs::symlink(&target, &dest).is_ok() {
                        *count += 1;
                    }
                }
                continue;
            }

            if ft.is_dir() {
                fs::create_dir_all(&dest).ok();
                install_recursive(&src, &dest, keep, count);
                continue;
            }

            if ft.is_file() {
                if keep.contains(&dest) && dest.exists() {
                    continue;
                }
                if is_composite_hooks_file(&src) {
                    // Composed from every kit after the copies (#40).
                    continue;
                }
                fs::create_dir_all(dest.parent().unwrap_or(&dest)).ok();
                if dest.symlink_metadata().is_ok() {
                    let dmeta = dest.symlink_metadata().ok().map(|m| m.file_type());
                    if let Some(dft) = dmeta
                        && (dft.is_symlink() || dft.is_dir()) {
                            if dft.is_dir() && !dft.is_symlink() {
                                let _ = fs::remove_dir_all(&dest);
                            } else {
                                let _ = fs::remove_file(&dest);
                            }
                        }
                }
                if fs::copy(&src, &dest).is_ok() {
                    *count += 1;
                }
            }
        }
    }

    // Kit structure: ontology/, content/, harness/ (and legacy scaffold/).
    // Each maps to a different destination:
    //   ontology/ → .lex/ontology/  (kit-owned schema)
    //   content/  → repo root       (content files)
    //   harness/  → repo root       (substrate adapter files)
    //   www/      → .lex/www/       (web UI assets)
    //   scaffold/ → repo root       (legacy, for pre-migration kits)
    // The root SOUL.md is the soul's own identity document: the kit installs
    // its template once and never replaces an existing one. Copying the
    // template over it would let `git lex nuke` then `git lex init` reset a
    // soul's identity to the blank template (#51).
    let keep = [root.join("SOUL.md")];

    let ontology_src = kit_dir.join("ontology");
    if ontology_src.exists() {
        let ontology_dest = crate::layout::ontology_dir(&root);
        fs::create_dir_all(&ontology_dest).ok();
        install_recursive(&ontology_src, &ontology_dest, &keep, &mut count);
    }

    let content_src = kit_dir.join("content");
    if content_src.exists() {
        install_recursive(&content_src, &root, &keep, &mut count);
    }

    let harness_src = kit_dir.join("harness");
    if harness_src.exists() {
        install_recursive(&harness_src, &root, &keep, &mut count);
    }

    let www_src = kit_dir.join("www");
    if www_src.exists() {
        let www_dest = crate::layout::www_dir(&root);
        fs::create_dir_all(&www_dest).ok();
        install_recursive(&www_src, &www_dest, &keep, &mut count);
    }

    // Legacy: scaffold/ → repo root (for kits not yet migrated)
    let scaffold_src = kit_dir.join("scaffold");
    if scaffold_src.exists() {
        install_recursive(&scaffold_src, &root, &keep, &mut count);
    }

    count
}

/// `harness/.agents/hooks.json` in a kit: one file that more than one kit
/// legitimately contributes to (the soul kit's recall and save hooks, the
/// copia kit's four). It is never copied per kit; `compose_agents_hooks`
/// writes the repo's copy from every installed kit's file (#40).
fn is_composite_hooks_file(src: &Path) -> bool {
    src.file_name().is_some_and(|n| n == "hooks.json")
        && src.parent().and_then(Path::file_name).is_some_and(|n| n == ".agents")
        && src.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(|n| n == "harness")
}

/// What `compose_agents_hooks` did. The caller prints; this reports.
#[derive(Debug, Default, PartialEq)]
pub struct ComposedHooks {
    /// Kits (`org/repo`) that ship a `harness/.agents/hooks.json`.
    pub kits: Vec<String>,
    /// The repo's `.agents/hooks.json` was written because its bytes differed.
    pub written: bool,
    /// A hook name two kits both declare: (name, kit whose entry was kept,
    /// kit whose entry was dropped). A real kit-lane conflict, unlike two
    /// kits each shipping their own names in the same file.
    pub collisions: Vec<(String, String, String)>,
}

/// Write `.agents/hooks.json` as the union of every installed kit's
/// `harness/.agents/hooks.json`, keyed by hook name, names sorted (#40).
///
/// The file is composed fresh on every run from the kit copies under
/// `.lex/kit/`, so a removed kit's hooks leave with it and the result does
/// not depend on install order. Kits are visited in path order; when two
/// declare the same hook name the later one is kept and the pair is
/// reported. Written only when the bytes change. When no installed kit
/// ships the file, nothing is touched.
pub fn compose_agents_hooks(root: &Path) -> ComposedHooks {
    let mut report = ComposedHooks::default();
    let mut merged: std::collections::BTreeMap<String, serde_json::Value> =
        std::collections::BTreeMap::new();
    let mut owner: HashMap<String, String> = HashMap::new();

    let mut kit_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(orgs) = fs::read_dir(crate::layout::kits_dir(root)) {
        for org in orgs.flatten() {
            if let Ok(kits) = fs::read_dir(org.path()) {
                kit_dirs.extend(kits.flatten().map(|k| k.path()));
            }
        }
    }
    kit_dirs.sort();

    for kit_dir in kit_dirs {
        let src = kit_dir.join("harness").join(".agents").join("hooks.json");
        let Ok(content) = fs::read_to_string(&src) else { continue };
        let kit = kit_dir
            .strip_prefix(crate::layout::kits_dir(root))
            .unwrap_or(&kit_dir)
            .to_string_lossy()
            .replace('\\', "/");
        let map = match serde_json::from_str::<serde_json::Value>(&content) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => {
                eprintln!(
                    "warning: {} is not a JSON object of hooks — kit {} contributes nothing to .agents/hooks.json",
                    src.display(),
                    kit
                );
                continue;
            }
        };
        for (name, value) in map {
            if let Some(prev) = owner.insert(name.clone(), kit.clone()) {
                report.collisions.push((name.clone(), kit.clone(), prev));
            }
            merged.insert(name, value);
        }
        report.kits.push(kit);
    }

    if report.kits.is_empty() {
        return report;
    }
    let Ok(mut json) = serde_json::to_string_pretty(&merged) else { return report };
    json.push('\n');
    let dest = root.join(".agents").join("hooks.json");
    let unchanged = fs::read_to_string(&dest).map(|cur| cur == json).unwrap_or(false);
    if !unchanged {
        let _ = fs::create_dir_all(root.join(".agents"));
        match fs::write(&dest, json) {
            Ok(()) => report.written = true,
            Err(e) => eprintln!("ERROR: could not write .agents/hooks.json: {e}"),
        }
    }
    report
}

/// Does this document say a kit planted it? True when its frontmatter has a
/// key ending in `kitManaged` (bare, or dotted like `soul.Skill.kitManaged`)
/// whose value is `true`. Only the frontmatter is read.
pub fn says_kit_managed(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else { return false };
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return false;
    }
    for line in lines {
        if line.trim_end() == "---" {
            break;
        }
        let Some((key, value)) = line.split_once(':') else { continue };
        let key = key.trim();
        if (key == "kitManaged" || key.ends_with(".kitManaged"))
            && value.trim().trim_matches('"') == "true"
        {
            return true;
        }
    }
    false
}

/// Delete every document that says a kit planted it (`kitManaged: true`) and
/// that no installed kit ships any more: a skill the kit renamed or dropped.
/// A document without the line is never touched, whatever its name or
/// folder, so only what a kit delivered can be removed (per goodlux).
/// Returns the paths removed, relative to the repository.
///
/// `kit_dirs` must be every installed kit. If any of them is not a complete
/// fetch (no `kit.yml`), nothing is deleted: a kit that failed to download
/// would otherwise look like a kit that dropped all its files.
pub fn remove_dropped_kit_files(root: &Path, kit_dirs: &[PathBuf]) -> Vec<String> {
    if kit_dirs.is_empty() || kit_dirs.iter().any(|k| !k.join("kit.yml").is_file()) {
        return Vec::new();
    }
    let shipped = |rel: &Path| {
        kit_dirs.iter().any(|k| {
            k.join("content").join(rel).is_file() || k.join("scaffold").join(rel).is_file()
        })
    };
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                // Dot folders hold git, .lex and the harness copies, none of
                // which are documents.
                if !name.starts_with('.') && name != "target" && name != "node_modules" {
                    walk(&path, out);
                }
            } else if ft.is_file() && name.ends_with(".md") {
                out.push(path);
            }
        }
    }
    let mut docs = Vec::new();
    walk(root, &mut docs);
    docs.sort();
    let mut removed = Vec::new();
    for doc in docs {
        let Ok(rel) = doc.strip_prefix(root) else { continue };
        if shipped(rel) || !says_kit_managed(&doc) {
            continue;
        }
        match fs::remove_file(&doc) {
            Ok(_) => removed.push(rel.to_string_lossy().to_string()),
            Err(e) => eprintln!("ERROR: could not remove {}: {e}", rel.display()),
        }
    }
    removed
}

/// Report from `install_scaffold_files_from_skip_existing`.
///
/// - `installed`: files that were missing locally, copied from the kit.
/// - `skipped`: files already byte-identical to the kit's version.
/// - `updated`: files whose local copy differed — overwritten with the
///   kit's version (no backup copy; the old bytes live in git history).
///
/// Paths are relative to the repo root, for display.
#[derive(Default)]
pub struct ScaffoldInstallReport {
    pub installed: usize,
    pub skipped: usize,
    pub updated: Vec<String>,
    /// Overwritten files whose local bytes were not in the last commit
    /// (edited and not saved, or never tracked), each with the id of the
    /// git object those bytes were stored as first. Git history holds no
    /// copy of such a file, so this id is the only way back to it.
    pub kept_aside: Vec<(String, String)>,
    /// `<file>.bak` copies swept from beside kit-owned paths. Convergence
    /// writes no backup (per goodlux: these are tracked files in a git
    /// repo — git history IS the backup), so any found is residue.
    pub swept_baks: usize,
}

/// `YYYYMMDD-HHMMSS` (UTC) from `SystemTime`. Test-only: unique tmp-dir names.
#[cfg(test)]
fn timestamp_now_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Days since 1970-01-01.
    let days = (secs / 86400) as i64;
    let sod = secs % 86400;
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;

    // Civil-from-days (Howard Hinnant's algorithm — exact, no chrono dep).
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", y, m, d, hh, mm, ss)
}

/// True if the destination is a regular file whose bytes match `src`. Returns
/// false on any error (treat as drift so the agent gets a chance to inspect).
fn files_byte_identical(src: &Path, dest: &Path) -> bool {
    match (fs::read(src), fs::read(dest)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Collect the set of hook filenames (`<name>.sh`) shipped by an installed kit's
/// `harness/.claude/hooks/` dir. Used by the file-level hook reap to decide which
/// local hook files are kit-owned (survive) vs orphaned (removed). The caller passes
/// each installed kit's vendored dir; this unions them across all kits.
pub fn kit_shipped_hook_names(kit_dir: &Path) -> Vec<String> {
    let hooks_src = kit_dir.join("harness").join(".claude").join("hooks");
    let mut names = Vec::new();
    if let Ok(entries) = fs::read_dir(&hooks_src) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".sh") {
                names.push(name);
            }
        }
    }
    names
}

/// A local hook file is PERSONAL (protected from the reap) iff its event-namespace
/// segment is `local` — i.e. `<Event>-local-<purpose>.sh`. This is the escape hatch:
/// a squaddie's own hook, named `local`, still fires on its event but is never removed
/// or converged. Anything else must be kit-shipped or it is reaped.
fn is_local_hook_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".sh") else { return false };
    // Second segment (after the event) must be exactly "local".
    let mut parts = stem.split('-');
    let _event = parts.next();
    parts.next() == Some("local")
}

/// File-level hook reap (the twin of the registration reaper): after kit-update has
/// installed all kits, remove any `.claude/hooks/*.sh` that is NEITHER shipped by an
/// installed kit NOR a `<Event>-local-*.sh` personal hook. The removed file is renamed
/// to `<file>.bak` in place (recoverable; non-.sh so it never fires or re-reaps).
/// Returns the list of reaped rel-paths so the caller can also prune their
/// settings.json registrations.
///
/// SAFETY: only call this AFTER every kit has successfully fetched + installed —
/// kit-update bails hard on any fetch failure before this point, so `kit_hook_names`
/// is the COMPLETE canonical set. Never reap on a partial fetch (a network blip would
/// otherwise delete a real hook whose kit just didn't download).
pub fn reap_non_kit_non_local_hooks(
    root: &Path,
    kit_hook_names: &std::collections::HashSet<String>,
) -> Vec<String> {
    let hooks_dir = root.join(".claude").join("hooks");
    let mut reaped = Vec::new();
    let Ok(entries) = fs::read_dir(&hooks_dir) else { return reaped };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".sh") {
            continue; // only manage hook scripts; leave other files alone
        }
        // Survives if kit-shipped OR a local personal hook.
        if kit_hook_names.contains(&name) || is_local_hook_name(&name) {
            continue;
        }
        // Orphan: neither kit-owned nor local → keep a .bak, remove the hook.
        let dest = entry.path();
        let rel = dest
            .strip_prefix(root)
            .unwrap_or(&dest)
            .to_string_lossy()
            .to_string();
        let mut bak = dest.clone().into_os_string();
        bak.push(".bak");
        if fs::rename(&dest, PathBuf::from(bak)).is_ok() {
            reaped.push(rel);
        }
    }
    reaped
}

/// Delete every `*.kit-latest` file under the repo (skipping `.git/`).
/// Nothing writes `.kit-latest` drift sidecars: kit files simply overwrite,
/// with no sidecar and no `.bak` (git history is the backup), so any sidecar
/// found is debris. Returns rel-paths of removed files.
pub fn sweep_kit_latest_files(root: &Path) -> Vec<String> {
    let mut swept = Vec::new();
    fn walk(dir: &Path, root: &Path, swept: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if name == ".git" {
                    continue;
                }
                walk(&path, root, swept);
            } else if name.ends_with(".kit-latest") && fs::remove_file(&path).is_ok() {
                swept.push(path.strip_prefix(root).unwrap_or(&path).to_string_lossy().to_string());
            }
        }
    }
    walk(root, root, &mut swept);
    swept
}

/// The ONE file kit-update never overwrites: `SOUL.md` — a soul's identity is
/// the squaddie's own, never the kit's. Everything else a kit ships converges
/// to the kit version on update (per goodlux: a differing file gets the kit
/// version put in place, the agent never decides, and no `.bak` is written —
/// git history is the backup).
fn is_never_overwrite(dest: &Path) -> bool {
    dest.file_name().map(|n| n == "SOUL.md").unwrap_or(false)
}

/// Store the bytes of `rel` as a git object when the last commit does not
/// hold them, and return the object's id. `None` when the commit has those
/// exact bytes (nothing would be lost) or when git cannot store them.
fn keep_uncommitted_bytes(repo_root: &Path, rel: &str) -> Option<String> {
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").args(args).current_dir(repo_root).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    // `--no-filters` on both sides: the bytes on disk, compared with the
    // bytes on disk that would hash to what the commit holds.
    let on_disk = git(&["hash-object", "--no-filters", "--", rel])?;
    if git(&["rev-parse", "--verify", "--quiet", &format!("HEAD:{rel}")]).as_deref() == Some(on_disk.as_str()) {
        return None;
    }
    git(&["hash-object", "-w", "--no-filters", "--", rel])
}

/// Install a kit's files into the repo, safe for `kit-update` against a live
/// repo:
///   - Missing files: copied from kit (counted as `installed`).
///   - Identical files: silent no-op (counted as `skipped`).
///   - Differing files: overwritten with the kit version (recorded in
///     `updated`) — no backup copy, the old bytes live in git history.
///     No agent decision, no diff homework. A copy the last commit does
///     not hold is stored as a git object first (`kept_aside`).
///   - `SOUL.md`: never overwritten (identity is the squaddie's own).
pub fn install_scaffold_files_from_skip_existing(
    kit_dir: &std::path::Path,
) -> ScaffoldInstallReport {
    let root = match find_git_root() {
        Some(r) => r,
        None => return ScaffoldInstallReport::default(),
    };

    let mut report = ScaffoldInstallReport::default();

    struct Ctx<'a> {
        repo_root: &'a Path,
    }

    fn install_recursive(
        src_dir: &Path,
        dest_dir: &Path,
        ctx: &Ctx,
        report: &mut ScaffoldInstallReport,
    ) {
        let entries = match fs::read_dir(src_dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let src = entry.path();
            let name = entry.file_name();
            let dest = dest_dir.join(&name);

            let meta = match fs::symlink_metadata(&src) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let ft = meta.file_type();

            if ft.is_symlink() {
                let target = match fs::read_link(&src) {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                fs::create_dir_all(dest.parent().unwrap_or(&dest)).ok();
                if dest.symlink_metadata().is_ok() {
                    if dest.is_dir() && !dest.is_symlink() {
                        let _ = fs::remove_dir_all(&dest);
                    } else {
                        let _ = fs::remove_file(&dest);
                    }
                }
                #[cfg(unix)]
                {
                    if std::os::unix::fs::symlink(&target, &dest).is_ok() {
                        report.installed += 1;
                    }
                }
                continue;
            }

            if ft.is_dir() {
                fs::create_dir_all(&dest).ok();
                install_recursive(&src, &dest, ctx, report);
                continue;
            }

            if !ft.is_file() {
                continue;
            }
            if is_composite_hooks_file(&src) {
                // Composed from every kit after the copies (#40): a per-kit
                // copy here would make the last kit win by install order.
                continue;
            }

            fs::create_dir_all(dest.parent().unwrap_or(&dest)).ok();

            let dest_exists = dest.symlink_metadata().is_ok();
            let dest_is_regular_file = dest_exists
                && dest.symlink_metadata().ok().map(|m| m.file_type().is_file()).unwrap_or(false);

            // Residue sweep: `<file>.bak` beside a kit-owned path is litter.
            // Convergence writes no backup (per goodlux: these are tracked
            // files in a git repo — git history IS the backup).
            {
                let mut bak = dest.clone().into_os_string();
                bak.push(".bak");
                let bak = PathBuf::from(bak);
                if bak.is_file() && fs::remove_file(&bak).is_ok() {
                    report.swept_baks += 1;
                }
            }

            if !dest_exists {
                // Missing → install.
                if fs::copy(&src, &dest).is_ok() {
                    report.installed += 1;
                }
                continue;
            }

            // Destination exists. Identical → no-op.
            let identical = dest_is_regular_file && files_byte_identical(&src, &dest);
            if identical || is_never_overwrite(&dest) {
                report.skipped += 1;
                continue;
            }

            let rel = dest
                .strip_prefix(ctx.repo_root)
                .unwrap_or(&dest)
                .to_string_lossy()
                .to_string();
            if dest.is_dir() && !dest.is_symlink() {
                // Odd type: a DIRECTORY sits where the kit ships a file.
                // Deleting a directory wholesale could destroy untracked
                // user files — refuse loudly instead of guessing.
                eprintln!(
                    "warning: {rel} is a directory but the kit ships a file there — \
                     left untouched. Move the directory aside and re-run `git lex kit-update`."
                );
                continue;
            }
            // The old bytes live in git history only if they were committed.
            // A copy that was edited and not saved, or never tracked, is
            // stored as a git object first, and its id reported.
            if let Some(id) = keep_uncommitted_bytes(ctx.repo_root, &rel) {
                report.kept_aside.push((rel.clone(), id));
            }
            // Differs → converge to the kit version, no .bak: the old bytes
            // live in git history. Copy-to-temp + rename so a failed write
            // can never leave the live file truncated (rename-then-copy
            // could lose the file entirely on a failed second step), and
            // failure is LOUD, never swallowed.
            let mut tmp = dest.clone().into_os_string();
            tmp.push(".kit-tmp");
            let tmp = PathBuf::from(tmp);
            match fs::copy(&src, &tmp).and_then(|_| fs::rename(&tmp, &dest)) {
                Ok(_) => report.updated.push(rel),
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    eprintln!("ERROR: could not converge {rel}: {e} — local copy left as-is.");
                }
            }
        }
    }

    let ctx = Ctx { repo_root: &root };

    // Kit structure: ontology/, content/, harness/, www/
    // Ontology is kit-owned schema — converges like everything else.
    let ontology_src = kit_dir.join("ontology");
    if ontology_src.exists() {
        let ontology_dest = crate::layout::ontology_dir(&root);
        fs::create_dir_all(&ontology_dest).ok();
        install_recursive(&ontology_src, &ontology_dest, &ctx, &mut report);
    }

    let content_src = kit_dir.join("content");
    if content_src.exists() {
        install_recursive(&content_src, &root, &ctx, &mut report);
    }

    let harness_src = kit_dir.join("harness");
    if harness_src.exists() {
        install_recursive(&harness_src, &root, &ctx, &mut report);
    }

    let www_src = kit_dir.join("www");
    if www_src.exists() {
        let www_dest = crate::layout::www_dir(&root);
        fs::create_dir_all(&www_dest).ok();
        install_recursive(&www_src, &www_dest, &ctx, &mut report);
    }

    // Legacy: scaffold/ → repo root
    let scaffold_dir = kit_dir.join("scaffold");
    if scaffold_dir.exists() {
        install_recursive(&scaffold_dir, &root, &ctx, &mut report);
    }

    report
}

// ─── kit lifecycle ─────────────────────────────────────────────

/// Outcome of `fetch_and_validate_optional_kit`. See that function for the
/// validation flow.
#[derive(Debug)]
pub enum KitFetchOutcome {
    /// Fetched and scope-validated as Optional. The kit is on disk at the
    /// returned path, ready to install.
    Ready(PathBuf),
    /// Fetch failed (network, missing repo, etc.).
    FetchFailed,
    /// Fetched but kit.yml's `scope:` is not `optional`. Won't auto-install
    /// as an optional kit. The carried scope tells the caller why.
    ScopeMismatch(KitScope),
}

/// Fetch a kit from GitHub into the repo's `.lex/kit/{org}/{repo}/` and
/// verify its `scope:` is `optional`. Used by `kit-add` to install add-on
/// kits without conflating them with base or domain.
///
/// On `ScopeMismatch`, the fetched dir is left on disk (caller can inspect
/// or clean up). On `FetchFailed`, the dir is removed.
pub fn fetch_and_validate_optional_kit(kit_spec: &str) -> crate::Outcome<KitFetchOutcome> {
    let root = match find_git_root() {
        Some(r) => r,
        None => return Ok(KitFetchOutcome::FetchFailed),
    };
    let (org, repo, _) = resolve_kit_spec(kit_spec);
    let kit_dir = crate::layout::kit_dir(&root, &org, &repo);

    // Clean any prior state so the fetch is fresh.
    let _ = fs::remove_dir_all(&kit_dir);
    if fs::create_dir_all(&kit_dir).is_err() {
        return Ok(KitFetchOutcome::FetchFailed);
    }

    let sha = remote_kit_sha(kit_spec);
    if !fetch_kit_at(kit_spec, &kit_dir, sha.as_deref())? {
        let _ = fs::remove_dir_all(&kit_dir);
        return Ok(KitFetchOutcome::FetchFailed);
    }

    if let Some(sha) = sha {
        record_kit_sha(&kit_dir, &sha);
    }

    let scope = read_kit_scope(&kit_dir);
    if scope != KitScope::Optional {
        return Ok(KitFetchOutcome::ScopeMismatch(scope));
    }
    Ok(KitFetchOutcome::Ready(kit_dir))
}

/// Remove a kit's on-disk install dir (`.lex/kit/{org}/{repo}/`). Does NOT
/// touch the kit's content/ folders in the repo root (those are user data
/// — `cmd_kit_remove` asks before deleting).
pub fn remove_kit_install_dir(kit_spec: &str) -> std::io::Result<()> {
    let root = find_git_root().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "not in a git repo")
    })?;
    let (org, repo, _) = resolve_kit_spec(kit_spec);
    let kit_dir = crate::layout::kit_dir(&root, &org, &repo);
    if kit_dir.exists() {
        fs::remove_dir_all(&kit_dir)?;
    }
    if org == crate::KIT_GITHUB_ORG && repo.starts_with("git-lex-kit-") {
        let legacy_dir = crate::layout::kit_dir(&root, crate::LEGACY_KIT_GITHUB_ORG, &repo);
        if legacy_dir.exists() {
            fs::remove_dir_all(&legacy_dir)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_kit_ref_names_a_tag_before_a_branch_and_an_annotated_tag_by_its_commit() {
        let ls = "aaaaaaa1\trefs/heads/v1\nbbbbbbb2\trefs/tags/v1\nccccccc3\trefs/tags/v1^{}\nddddddd4\trefs/heads/main\n";
        assert_eq!(super::pick_ref_sha(ls, "v1").as_deref(), Some("ccccccc3"));
        assert_eq!(super::pick_ref_sha(ls, "main").as_deref(), Some("ddddddd4"));
        assert_eq!(super::pick_ref_sha("bbbbbbb2\trefs/tags/v1\naaaaaaa1\trefs/heads/v1\n", "v1").as_deref(), Some("bbbbbbb2"));
        // A name that only looks alike is not the ref.
        assert_eq!(super::pick_ref_sha("eeeeeee5\trefs/tags/v10\n", "v1"), None);
        assert_eq!(super::pick_ref_sha("", "v1"), None);
    }

    #[test]
    fn a_kit_spec_with_a_ref_is_the_same_kit() {
        assert_eq!(crate::split_kit_ref("soul"), ("soul", None));
        assert_eq!(crate::split_kit_ref("acme/my-kit@v2.0.1"), ("acme/my-kit", Some("v2.0.1")));
        assert_eq!(crate::split_kit_ref("soul@"), ("soul", None));
        assert_eq!(resolve_kit_spec("soul@v1"), resolve_kit_spec("soul"));
        assert_eq!(resolve_kit_spec("acme/git-lex-kit-garden@main").2, "garden");
        // A whole commit id is its own answer, with no network.
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(remote_kit_sha(&format!("acme/none@{sha}")).as_deref(), Some(sha));
    }

    use super::*;
    use std::io::Write;

    #[test]
    fn timestamp_now_utc_is_well_formed() {
        let ts = timestamp_now_utc();
        // YYYYMMDD-HHMMSS = 15 chars.
        assert_eq!(ts.len(), 15);
        assert_eq!(ts.chars().nth(8), Some('-'));
        let year: u32 = ts[0..4].parse().expect("year parses");
        assert!((2026..=2200).contains(&year), "year out of range: {}", year);
        let month: u32 = ts[4..6].parse().expect("month parses");
        assert!((1..=12).contains(&month), "month out of range: {}", month);
        let day: u32 = ts[6..8].parse().expect("day parses");
        assert!((1..=31).contains(&day), "day out of range: {}", day);
    }

    #[test]
    fn is_local_hook_name_only_matches_local_namespace() {
        assert!(is_local_hook_name("Stop-local-mything.sh"));
        assert!(is_local_hook_name("UserPromptSubmit-local-scratch.sh"));
        // kit-namespaced or plain → NOT local (those must be kit-shipped to survive).
        assert!(!is_local_hook_name("Stop-pool-moment.sh"));
        assert!(!is_local_hook_name("UserPromptSubmit-soul-recall.sh"));
        assert!(!is_local_hook_name("Stop.sh"));
        assert!(!is_local_hook_name("UserPromptSubmit.sh"));
        // "local" must be the SECOND segment, not buried elsewhere.
        assert!(!is_local_hook_name("Stop-pool-local.sh"));
    }

    #[test]
    fn reap_removes_orphans_keeps_kit_and_local() {
        let tmp = std::env::temp_dir().join(format!("glx_filereap_{}_{}", std::process::id(), timestamp_now_utc()));
        let hooks = tmp.join(".claude").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        // A kit-shipped hook, a local personal hook, and two orphans (old-named +
        // a stray). Plus a non-.sh file that must be ignored entirely.
        std::fs::write(hooks.join("UserPromptSubmit-soul-recall.sh"), b"kit\n").unwrap();
        std::fs::write(hooks.join("Stop-local-mine.sh"), b"personal\n").unwrap();
        std::fs::write(hooks.join("UserPromptSubmit.sh"), b"OLD combined\n").unwrap();       // orphan
        std::fs::write(hooks.join("Stop-copia-moment.sh"), b"OLD renamed\n").unwrap();       // orphan
        std::fs::write(hooks.join("README.md"), b"not a hook\n").unwrap();                    // ignored

        let mut kit_names = std::collections::HashSet::new();
        kit_names.insert("UserPromptSubmit-soul-recall.sh".to_string());

        let reaped = reap_non_kit_non_local_hooks(&tmp, &kit_names);

        // Both orphans reaped; kit + local + non-.sh survive.
        assert_eq!(reaped.len(), 2, "exactly the two orphans reaped");
        assert!(hooks.join("UserPromptSubmit-soul-recall.sh").exists(), "kit hook survives");
        assert!(hooks.join("Stop-local-mine.sh").exists(), "local hook survives");
        assert!(hooks.join("README.md").exists(), "non-.sh untouched");
        assert!(!hooks.join("UserPromptSubmit.sh").exists(), "old combined hook reaped");
        assert!(!hooks.join("Stop-copia-moment.sh").exists(), "old renamed hook reaped");
        // Orphans became .bak in place (recoverable, non-firing).
        assert!(hooks.join("UserPromptSubmit.sh.bak").exists(), "reaped hook kept as .bak");
        assert!(hooks.join("Stop-copia-moment.sh.bak").exists(), "reaped hook kept as .bak");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn reap_noop_on_empty_or_missing_hooks_dir() {
        let tmp = std::env::temp_dir().join(format!("glx_filereap_empty_{}_{}", std::process::id(), timestamp_now_utc()));
        // No .claude/hooks dir at all.
        let kit_names = std::collections::HashSet::new();
        let reaped = reap_non_kit_non_local_hooks(&tmp, &kit_names);
        assert!(reaped.is_empty(), "missing hooks dir → no reap, no panic");
    }

    #[test]
    fn sweep_removes_kit_latest_debris_everywhere() {
        let tmp = std::env::temp_dir().join(format!("glx_klsweep_{}_{}", std::process::id(), timestamp_now_utc()));
        let hooks = tmp.join(".claude").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::create_dir_all(tmp.join(".git")).unwrap();
        std::fs::write(hooks.join("SessionEnd.sh.kit-latest"), b"fossil\n").unwrap();
        std::fs::write(tmp.join("AGENTS.md.kit-latest"), b"fossil\n").unwrap();
        std::fs::write(tmp.join("AGENTS.md"), b"real\n").unwrap();
        std::fs::write(tmp.join(".git").join("x.kit-latest"), b"never touched\n").unwrap();

        let swept = sweep_kit_latest_files(&tmp);
        assert_eq!(swept.len(), 2, "both debris files swept: {:?}", swept);
        assert!(!hooks.join("SessionEnd.sh.kit-latest").exists());
        assert!(!tmp.join("AGENTS.md.kit-latest").exists());
        assert!(tmp.join("AGENTS.md").exists(), "real file untouched");
        assert!(tmp.join(".git").join("x.kit-latest").exists(), ".git/ never entered");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_dropped_kit_file_is_removed_and_an_authored_one_is_not() {
        let tmp = std::env::temp_dir().join(format!("glx_dropped_{}_{}", std::process::id(), timestamp_now_utc()));
        let kit = tmp.join(".lex/kit/org/git-lex-kit-soul");
        let skills = tmp.join("Soul/Skill");
        std::fs::create_dir_all(kit.join("content/Soul/Skill")).unwrap();
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(kit.join("kit.yml"), "name: soul\n").unwrap();
        let managed = "---\nsoul.Skill.kitManaged: true\n---\nbody\n";
        // Still shipped: stays. Dropped by the kit: goes. Written by the
        // agent, in the same folder: stays. Says kitManaged only in its
        // body, not its frontmatter: stays.
        std::fs::write(kit.join("content/Soul/Skill/soul-kit-journal.md"), managed).unwrap();
        std::fs::write(skills.join("soul-kit-journal.md"), managed).unwrap();
        std::fs::write(skills.join("soul-kit-gone.md"), managed).unwrap();
        std::fs::write(skills.join("mine.md"), "---\nsoul.Skill.title: \"mine\"\n---\nbody\n").unwrap();
        std::fs::write(skills.join("talks-about-it.md"), "---\ntitle: x\n---\nkitManaged: true\n").unwrap();

        let removed = remove_dropped_kit_files(&tmp, std::slice::from_ref(&kit));
        assert_eq!(removed, vec!["Soul/Skill/soul-kit-gone.md".to_string()]);
        assert!(skills.join("soul-kit-journal.md").exists());
        assert!(skills.join("mine.md").exists());
        assert!(skills.join("talks-about-it.md").exists());

        // A kit that did not download (no kit.yml) removes nothing.
        std::fs::write(skills.join("soul-kit-gone.md"), managed).unwrap();
        std::fs::remove_file(kit.join("kit.yml")).unwrap();
        assert!(remove_dropped_kit_files(&tmp, std::slice::from_ref(&kit)).is_empty());
        assert!(skills.join("soul-kit-gone.md").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn files_byte_identical_detects_identity() {
        let tmp = std::env::temp_dir().join(format!("git-lex-test-{}", timestamp_now_utc()));
        std::fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("a");
        let b = tmp.join("b");
        std::fs::write(&a, b"hello\n").unwrap();
        std::fs::write(&b, b"hello\n").unwrap();
        assert!(files_byte_identical(&a, &b));
        std::fs::write(&b, b"hello!\n").unwrap();
        assert!(!files_byte_identical(&a, &b));
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Smoke test: build a fake kit + fake repo, exercise the install path.
    /// Skipped if not in a git repo (we need find_git_root() to succeed).
    #[test]
    fn scaffold_install_smoke() {
        // Skip cleanly if find_git_root() returns None — the test asserts only
        // that the function's contract holds when it can run.
        if find_git_root().is_none() {
            return;
        }

        let tmp_root = std::env::temp_dir().join(format!("git-lex-kit-smoke-{}", timestamp_now_utc()));
        let kit_dir = tmp_root.join("kit");
        let harness_dir = kit_dir.join("harness").join(".claude").join("hooks");
        std::fs::create_dir_all(&harness_dir).unwrap();
        let mut f = std::fs::File::create(harness_dir.join("FakeHook.sh")).unwrap();
        f.write_all(b"#!/bin/bash\n# kit version\nexit 0\n").unwrap();

        // On a non-existent dest, behavior should install.
        // (We can't easily exercise the update branch without writing into the
        // real repo root, so this smoke just confirms no panic + counts work.)
        let report = install_scaffold_files_from_skip_existing(&kit_dir);
        // Either the file was installed in the real repo (and we should clean
        // up) or it was skipped there. Don't assert exact counts.
        let _ = report;
        // Cleanup: best-effort.
        std::fs::remove_dir_all(&tmp_root).ok();
        // If the test ran and the install landed inside the real repo's root,
        // try to remove it.
        if let Some(root) = find_git_root() {
            let _ = std::fs::remove_file(root.join(".claude").join("hooks").join("FakeHook.sh"));
            let _ = std::fs::remove_file(root.join(".claude").join("hooks").join("FakeHook.sh.bak"));
        }
    }

    // ─── Optional-kit / scope tests ──────────────────────────────────

    // Per-test unique dir. Tests run in parallel and `timestamp_now_utc()`
    // is second-resolution — collisions cause spurious failures. The atomic
    // counter + process id gives every call a fresh dir.
    fn unique_tmp_dir(prefix: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("{}-{}-{}-{}", prefix, pid, timestamp_now_utc(), n));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_tmp_repo_yml(content: &str) -> PathBuf {
        let tmp = unique_tmp_dir("git-lex-repo-yml");
        let p = tmp.join("repo.yml");
        std::fs::write(&p, content).unwrap();
        p
    }

    /// PIN: the canonical kit-ontology path is a CONTRACT downstream consumers
    /// (e.g. Pool) rely on as their ONE path. If this formula ever changes, this
    /// test must fail loudly so the move is deliberate — and so every consumer
    /// gets re-notified — rather than silently introducing a fallback chain
    /// (#8).
    #[test]
    fn canonical_kit_ontology_path_is_stable() {
        let root = Path::new("/repo");
        // Full org/repo spec resolves to the short name `copia`.
        let p = canonical_kit_ontology_path(root, "repolex-ai/git-lex-kit-copia");
        assert_eq!(
            p,
            Path::new("/repo/.lex/ontology/copia/copia.ttl"),
            "canonical kit-ontology path moved — update ALL downstream consumers \
             (Pool's locate_kit_copia_ontology, etc.) before changing this"
        );
        // Bare short-name spec resolves identically.
        let p2 = canonical_kit_ontology_path(root, "soul");
        assert_eq!(p2, Path::new("/repo/.lex/ontology/soul/soul.ttl"));
    }

    /// PIN: find_kit_ttl must resolve a kit installed at the canonical path —
    /// the function and the contract agree by construction.
    #[test]
    fn find_kit_ttl_resolves_canonical_install() {
        let tmp = unique_tmp_dir("git-lex-canon-ttl");
        // Lay down a kit ontology at the canonical path under a fake repo root.
        let canon = canonical_kit_ontology_path(&tmp, "repolex-ai/git-lex-kit-copia");
        std::fs::create_dir_all(canon.parent().unwrap()).unwrap();
        std::fs::write(&canon, "# copia ontology\n").unwrap();
        // try_dir's exact-name primary should find it at the canonical location.
        let dir = crate::layout::kit_ontology_dir(&tmp, "copia");
        let primary = dir.join("copia.ttl");
        assert!(primary.exists(), "canonical install must exist for the pin");
        assert_eq!(primary, canon, "find path agrees with the canonical contract");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn read_optional_kits_basic() {
        let p = write_tmp_repo_yml(
            "name: TEST\nkit: repolex-ai/git-lex-kit-soul\noptional_kits:\n  - repolex-ai/git-lex-kit-innerworld\n  - repolex-ai/git-lex-kit-thoughtsmith\n"
        );
        let got = read_repo_yml_optional_kits(&p);
        assert_eq!(got, vec![
            "repolex-ai/git-lex-kit-innerworld".to_string(),
            "repolex-ai/git-lex-kit-thoughtsmith".to_string(),
        ]);
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn read_optional_kits_empty_when_missing() {
        let p = write_tmp_repo_yml("name: TEST\nkit: foo/bar\n");
        assert!(read_repo_yml_optional_kits(&p).is_empty());
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn read_repo_yml_fields_skips_list_items() {
        // Regression: ensure the scalar-fields reader doesn't accidentally
        // pick up `- something` list items as malformed key:values.
        let p = write_tmp_repo_yml(
            "name: TEST\nkit: foo/bar\noptional_kits:\n  - a/b\n  - c/d\nother: thing\n"
        );
        let fields = read_repo_yml_fields(&p);
        assert_eq!(fields.get("name"), Some(&"TEST".to_string()));
        assert_eq!(fields.get("kit"), Some(&"foo/bar".to_string()));
        assert_eq!(fields.get("other"), Some(&"thing".to_string()));
        // The list items should NOT appear as fields.
        assert!(fields.get("a/b").is_none());
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn append_optional_kit_creates_section() {
        let p = write_tmp_repo_yml("name: TEST\nkit: foo/bar\n");
        append_optional_kit(&p, "x/y").unwrap();
        let got = read_repo_yml_optional_kits(&p);
        assert_eq!(got, vec!["x/y".to_string()]);
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn append_optional_kit_appends_to_existing() {
        let p = write_tmp_repo_yml(
            "name: TEST\nkit: foo/bar\noptional_kits:\n  - a/b\n"
        );
        append_optional_kit(&p, "c/d").unwrap();
        let got = read_repo_yml_optional_kits(&p);
        assert_eq!(got, vec!["a/b".to_string(), "c/d".to_string()]);
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn append_optional_kit_is_idempotent() {
        let p = write_tmp_repo_yml(
            "name: TEST\nkit: foo/bar\noptional_kits:\n  - a/b\n"
        );
        append_optional_kit(&p, "a/b").unwrap();
        append_optional_kit(&p, "a/b").unwrap();
        let got = read_repo_yml_optional_kits(&p);
        assert_eq!(got, vec!["a/b".to_string()]);
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn remove_optional_kit_finds_an_entry_that_carries_a_ref() {
        let dir = std::env::temp_dir().join(format!("git-lex-remove-kit-ref-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("repo.yml");
        fs::write(&path, "name: x\noptional_kits:\n  - repolex-ai/git-lex-kit-copia@v0.2.0\n  - acme/their-kit\n").unwrap();
        remove_optional_kit(&path, "copia").unwrap();
        assert_eq!(read_repo_yml_optional_kits(&path), vec!["acme/their-kit".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bytes_the_last_commit_lacks_are_kept_as_a_git_object() {
        let dir = std::env::temp_dir().join(format!("git-lex-keep-bytes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(&dir).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        git(&["init", "-q"]);
        fs::write(dir.join("kept.md"), "as committed\n").unwrap();
        git(&["add", "kept.md"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "-m", "one"]);

        // The commit holds these bytes: nothing to keep.
        assert_eq!(keep_uncommitted_bytes(&dir, "kept.md"), None);
        // Edited and not committed: stored, and readable back by id.
        fs::write(dir.join("kept.md"), "edited, not saved\n").unwrap();
        let id = keep_uncommitted_bytes(&dir, "kept.md").expect("an edited file is kept");
        assert_eq!(git(&["cat-file", "-p", &id]), "edited, not saved\n");
        // Never tracked: stored as well.
        fs::write(dir.join("new.md"), "never tracked\n").unwrap();
        let id = keep_uncommitted_bytes(&dir, "new.md").expect("an untracked file is kept");
        assert_eq!(git(&["cat-file", "-p", &id]), "never tracked\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn requires_and_extends_are_read_in_every_spelling() {
        assert_eq!(parse_kit_requires("name: copia\nextends: soul\n"), vec!["soul"]);
        assert_eq!(parse_kit_requires("requires: [soul, \"acme/their-kit\"]  # two\n"), vec!["soul", "acme/their-kit"]);
        assert_eq!(parse_kit_requires("requires:\n  - soul\n  - ravel # note\nscope: optional\n  - stray\n"), vec!["soul", "ravel"]);
        assert_eq!(parse_kit_requires("requires: soul\nextends: soul\n"), vec!["soul"]);
        assert!(parse_kit_requires("name: soul\ninit_prompts: []\n# requires: x\n").is_empty());
    }

    #[test]
    fn needs_are_checked_against_the_kits_repo_yml_lists() {
        let root = std::env::temp_dir().join(format!("git-lex-kit-needs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let kit = |org: &str, repo: &str, yml: &str| {
            let dir = root.join(".lex/kit").join(org).join(repo);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("kit.yml"), yml).unwrap();
            dir
        };
        let addon = kit("acme", "git-lex-kit-addon", "name: addon\nscope: optional\nrequires: [alpha, beta]\n");
        kit("acme", "git-lex-kit-alpha", "name: alpha\nscope: optional\n");
        fs::write(root.join(".lex/repo.yml"), "name: x\noptional_kits:\n  - acme/git-lex-kit-alpha@v1.0.0\n  - acme/git-lex-kit-addon\n").unwrap();

        // alpha is listed (with a ref); beta is not.
        assert_eq!(missing_requirements(&root, &addon), vec!["beta"]);
        // alpha is needed by the add-on; the add-on by nothing.
        assert_eq!(kits_requiring(&root, "acme", "git-lex-kit-alpha", "alpha"), vec!["acme/git-lex-kit-addon"]);
        assert!(kits_requiring(&root, "acme", "git-lex-kit-addon", "addon").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn newest_release_is_the_highest_version_tag() {
        let ls = "a1\trefs/tags/v0.9.0\na2\trefs/tags/v0.10.0\na3\trefs/tags/v0.10.0^{}\na4\trefs/tags/v1.0.0-rc1\na5\trefs/tags/nightly\na6\trefs/tags/0.2.5\n";
        assert_eq!(pick_newest_release(ls).as_deref(), Some("v0.10.0"));
        assert_eq!(pick_newest_release("a1\trefs/tags/nightly\n"), None);
        assert_eq!(pick_newest_release(""), None);
    }

    #[test]
    fn install_spec_keeps_a_given_ref_and_a_listed_entry() {
        // Neither case asks the network.
        assert_eq!(install_spec("copia@v0.2.0", None).ok().unwrap(), "subtexture-org/git-lex-kit-copia@v0.2.0");
        assert_eq!(install_spec("copia@main", Some("repolex-ai/git-lex-kit-copia@v0.1.0")).ok().unwrap(), "subtexture-org/git-lex-kit-copia@main");
        assert_eq!(install_spec("copia", Some("repolex-ai/git-lex-kit-copia@v0.1.0")).ok().unwrap(), "subtexture-org/git-lex-kit-copia@v0.1.0");
        assert_eq!(install_spec("copia", Some("copia")).ok().unwrap(), "subtexture-org/git-lex-kit-copia");
    }

    #[test]
    fn set_kit_ref_rewrites_only_the_named_kit() {
        let dir = std::env::temp_dir().join(format!("git-lex-set-kit-ref-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("repo.yml");
        let before = "# a comment\nname: x\nkit: repolex-ai/git-lex-kit-soul  # the main kit\nkitchen: untouched\noptional_kits:\n  - copia@v0.1.0\n  - \"acme/their-kit\"\nsubstrates:\n  - copia\n";
        fs::write(&path, before).unwrap();

        assert!(set_kit_ref(&path, "soul", "v1.2.0").unwrap());
        assert!(set_kit_ref(&path, "repolex-ai/git-lex-kit-copia", "main").unwrap());
        assert!(set_kit_ref(&path, "acme/their-kit@old", "0123abc").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# a comment\nname: x\nkit: repolex-ai/git-lex-kit-soul@v1.2.0  # the main kit\nkitchen: untouched\noptional_kits:\n  - copia@main\n  - \"acme/their-kit@0123abc\"\nsubstrates:\n  - copia\n"
        );
        // The base kit has its own writer: its line is replaced or added,
        // an empty one included, and a `kit:` line naming it is left alone.
        fs::write(&path, "name: x\nbase_kit: acme/their-base  # ours\nkit: soul\n").unwrap();
        set_base_kit(&path, "acme/their-base@v2").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "name: x\nbase_kit: acme/their-base@v2  # ours\nkit: soul\n");
        fs::write(&path, "kit: repolex-ai/git-lex-kit-base\nbase_kit:\noptional_kits:\n  - copia\n").unwrap();
        set_base_kit(&path, "repolex-ai/git-lex-kit-base@v1").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "kit: repolex-ai/git-lex-kit-base\nbase_kit: repolex-ai/git-lex-kit-base@v1\noptional_kits:\n  - copia\n");
        fs::write(&path, "kit: soul\noptional_kits:\n  - copia\n").unwrap();
        set_base_kit(&path, "repolex-ai/git-lex-kit-base@main").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "kit: soul\noptional_kits:\n  - copia\nbase_kit: repolex-ai/git-lex-kit-base@main\n");
        // A kit that is not listed changes nothing.
        let now = fs::read_to_string(&path).unwrap();
        assert!(!set_kit_ref(&path, "ravel", "v1").unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), now);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_optional_kit_drops_entry() {
        let p = write_tmp_repo_yml(
            "name: TEST\nkit: foo/bar\noptional_kits:\n  - a/b\n  - c/d\n"
        );
        remove_optional_kit(&p, "a/b").unwrap();
        let got = read_repo_yml_optional_kits(&p);
        assert_eq!(got, vec!["c/d".to_string()]);
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn remove_optional_kit_drops_empty_section() {
        let p = write_tmp_repo_yml(
            "name: TEST\nkit: foo/bar\noptional_kits:\n  - a/b\nother: thing\n"
        );
        remove_optional_kit(&p, "a/b").unwrap();
        let got = read_repo_yml_optional_kits(&p);
        assert!(got.is_empty());
        // `other:` must survive.
        let fields = read_repo_yml_fields(&p);
        assert_eq!(fields.get("other"), Some(&"thing".to_string()));
        // And `optional_kits:` key should NOT remain in the file.
        let content = std::fs::read_to_string(&p).unwrap();
        assert!(!content.contains("optional_kits:"),
            "expected optional_kits: to be removed, got: {}", content);
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn remove_optional_kit_missing_is_noop() {
        let p = write_tmp_repo_yml(
            "name: TEST\nkit: foo/bar\noptional_kits:\n  - a/b\n"
        );
        remove_optional_kit(&p, "x/y").unwrap();
        let got = read_repo_yml_optional_kits(&p);
        assert_eq!(got, vec!["a/b".to_string()]);
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn kit_scope_parses_known_values() {
        assert_eq!(KitScope::parse("base"), Some(KitScope::Base));
        assert_eq!(KitScope::parse("domain"), Some(KitScope::Domain));
        assert_eq!(KitScope::parse("optional"), Some(KitScope::Optional));
        assert_eq!(KitScope::parse("Optional"), Some(KitScope::Optional));
        assert_eq!(KitScope::parse("  optional  "), Some(KitScope::Optional));
        assert_eq!(KitScope::parse("nonsense"), None);
    }

    #[test]
    fn read_kit_scope_defaults_to_domain_when_missing() {
        let tmp = unique_tmp_dir("git-lex-kityml");
        std::fs::write(tmp.join("kit.yml"), "name: test\nfolder base: Test\n").unwrap();
        assert_eq!(read_kit_scope(&tmp), KitScope::Domain);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn read_kit_scope_picks_up_optional() {
        let tmp = unique_tmp_dir("git-lex-kityml-opt");
        std::fs::write(tmp.join("kit.yml"), "name: inner\nscope: optional\nfolder base: Innerworld\n").unwrap();
        assert_eq!(read_kit_scope(&tmp), KitScope::Optional);
        std::fs::remove_dir_all(&tmp).ok();
    }

    // ─── repo.yml substrates: tests ──────────────────────────────────

    #[test]
    fn read_substrates_basic() {
        let p = write_tmp_repo_yml(
            "name: TEST\nkit: foo/bar\nsubstrates:\n  - claude\n  - hermes\n"
        );
        let got = read_repo_yml_substrates(&p);
        assert_eq!(got, vec!["claude".to_string(), "hermes".to_string()]);
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn read_substrates_empty_when_missing() {
        let p = write_tmp_repo_yml("name: TEST\nkit: foo/bar\n");
        assert!(read_repo_yml_substrates(&p).is_empty());
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn substrates_and_optional_kits_coexist() {
        // Both lists in the same file should be independently readable.
        let p = write_tmp_repo_yml(
            "name: TEST\nkit: foo/bar\noptional_kits:\n  - org/kit-a\nsubstrates:\n  - claude\n  - hermes\n"
        );
        assert_eq!(read_repo_yml_optional_kits(&p), vec!["org/kit-a".to_string()]);
        assert_eq!(read_repo_yml_substrates(&p),
            vec!["claude".to_string(), "hermes".to_string()]);
        std::fs::remove_dir_all(p.parent().unwrap()).ok();
    }
}

#[cfg(test)]
mod overwrite_policy_tests {
    use super::*;

    #[test]
    fn soul_md_is_the_only_never_overwrite() {
        // SOUL.md — identity, never the kit's to replace.
        assert!(is_never_overwrite(Path::new("/repo/SOUL.md")));
        assert!(is_never_overwrite(Path::new("SOUL.md")));

        // Everything else a kit ships converges (overwritten; git history
        // is the backup).
        for p in [
            "/repo/.claude/hooks/PreCompact-soul-journal.sh",
            "/repo/.claude/skills/search-your-soul/SKILL.md",
            "/repo/Skill/search-your-soul.md",
            "/repo/AGENTS.md",
            "/repo/.claude/CLAUDE.md",
            "/repo/.claude/soul-listener.py",
            "/repo/Soul/Journal/__Journal.md",
        ] {
            assert!(!is_never_overwrite(Path::new(p)), "{p} must converge");
        }
    }

}

/// The kit version receipt — the fact that lets `kit-update` tell a real
/// update from a no-op.
#[cfg(test)]
mod kit_version_receipt_tests {
    use super::*;

    /// The receipt round-trips, and a MISSING receipt reads as unknown rather
    /// than as up-to-date. This is the whole point of the mechanism: an
    /// update can report success and deliver nothing, so an absent version
    /// must never be reported as a clean bill.
    #[test]
    fn absent_kit_sha_is_unknown_not_current() {
        let dir = std::env::temp_dir().join(format!("gl-kitsha-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert_eq!(installed_kit_sha(&dir), None,
            "a kit with no receipt must read as unknown");

        record_kit_sha(&dir, "6da3a09612345678901234567890123456789012");
        assert_eq!(installed_kit_sha(&dir).as_deref(),
            Some("6da3a09612345678901234567890123456789012"),
            "the receipt must round-trip in full — a truncated id cannot be compared later");

        // Whitespace-only is as absent as absent: a receipt that says nothing
        // is not a version, and must not be reported as one.
        fs::write(dir.join(KIT_SHA_FILE), "   \n").unwrap();
        assert_eq!(installed_kit_sha(&dir), None);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Display truncation never touches what is stored, and never panics on a
    /// short input.
    #[test]
    fn short_sha_truncates_for_display_only() {
        assert_eq!(short_sha("6da3a09612345678901234567890123456789012"), "6da3a096");
        assert_eq!(short_sha("abc"), "abc");
        assert_eq!(short_sha(""), "");
    }

    /// The redirect bug: GitHub serves a renamed kit repo through a redirect,
    /// so the fetch succeeds and the bytes are a DIFFERENT kit than the one
    /// asked for. kit.yml is the only thing in the payload that says what it
    /// actually is.
    #[test]
    fn kit_declares_its_own_name() {
        assert_eq!(declared_kit_name("name: soul\ninstall folders: true\n").as_deref(), Some("soul"));
        assert_eq!(declared_kit_name("# git-lex base kit\n\nname: base\n").as_deref(), Some("base"));
        assert_eq!(declared_kit_name("name: \"soul\"\n").as_deref(), Some("soul"),
            "a quoted name is the same name");

        // No name, no claim — the caller warns rather than refusing, because
        // an unverifiable kit is not the same as a wrong one.
        assert_eq!(declared_kit_name("install folders: true\n"), None);
        assert_eq!(declared_kit_name("name:\n"), None, "an empty name declares nothing");

        // A nested name belongs to something else. Reading it as the kit's
        // identity would turn this gate into a source of false refusals.
        assert_eq!(declared_kit_name("init_variables:\n  name: agent_name\n"), None);
    }
}

#[cfg(test)]
mod compose_agents_hooks_tests {
    use super::{compose_agents_hooks, is_composite_hooks_file};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn fresh_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glx-hooks-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ship(root: &Path, kit: &str, json: &str) {
        let dir = root.join(".lex/kit").join(kit).join("harness/.agents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("hooks.json"), json).unwrap();
    }

    #[test]
    fn only_the_kit_hooks_file_is_composite() {
        assert!(is_composite_hooks_file(Path::new("/r/.lex/kit/o/soul/harness/.agents/hooks.json")));
        assert!(!is_composite_hooks_file(Path::new("/r/.lex/kit/o/soul/harness/.claude/hooks.json")));
        assert!(!is_composite_hooks_file(Path::new("/r/.lex/kit/o/soul/harness/.agents/hooks/x.json")));
        assert!(!is_composite_hooks_file(Path::new("/r/.lex/kit/o/soul/content/.agents/hooks.json")));
    }

    /// #40: two kits, each with its own hook names — the repo file is the
    /// union, names sorted, whatever order the kits were installed in.
    #[test]
    fn two_kits_compose_into_one_file() {
        let root = fresh_root("union");
        ship(&root, "o/soul", r#"{"soul-save": {"Stop": [{"type": "command", "command": "git lex save"}]}}"#);
        ship(&root, "o/copia", r#"{"copia-share": {"PreInvocation": [{"type": "command", "command": "python3 x.py"}]}}"#);

        let r = compose_agents_hooks(&root);
        assert_eq!(r.kits, vec!["o/copia", "o/soul"]);
        assert!(r.written);
        assert!(r.collisions.is_empty());
        let out = fs::read_to_string(root.join(".agents/hooks.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let names: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(names, vec!["copia-share", "soul-save"]);
        assert!(out.ends_with('\n'));

        // Same kits again: nothing to write.
        let again = compose_agents_hooks(&root);
        assert!(!again.written);
        assert_eq!(fs::read_to_string(root.join(".agents/hooks.json")).unwrap(), out);
        let _ = fs::remove_dir_all(&root);
    }

    /// A kit that leaves takes its hooks with it: the file is composed
    /// from what is installed now, not merged onto what was there.
    #[test]
    fn a_removed_kit_leaves_the_file() {
        let root = fresh_root("removed");
        ship(&root, "o/soul", r#"{"soul-save": {}}"#);
        ship(&root, "o/copia", r#"{"copia-share": {}}"#);
        compose_agents_hooks(&root);
        fs::remove_dir_all(root.join(".lex/kit/o/copia")).unwrap();

        let r = compose_agents_hooks(&root);
        assert!(r.written);
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join(".agents/hooks.json")).unwrap()).unwrap();
        let names: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(names, vec!["soul-save"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// Two kits declaring ONE hook name is the real conflict: reported by
    /// name with both kits, the later kit in path order kept.
    #[test]
    fn a_shared_hook_name_is_reported() {
        let root = fresh_root("collide");
        ship(&root, "o/a-kit", r#"{"recall": {"from": "a"}}"#);
        ship(&root, "o/b-kit", r#"{"recall": {"from": "b"}}"#);

        let r = compose_agents_hooks(&root);
        assert_eq!(r.collisions, vec![("recall".to_string(), "o/b-kit".to_string(), "o/a-kit".to_string())]);
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join(".agents/hooks.json")).unwrap()).unwrap();
        assert_eq!(v["recall"]["from"], "b");
        let _ = fs::remove_dir_all(&root);
    }

    /// No installed kit ships the file: nothing is created or touched.
    #[test]
    fn no_kit_file_means_no_repo_file() {
        let root = fresh_root("none");
        fs::create_dir_all(root.join(".lex/kit/o/plain/harness/.claude")).unwrap();
        let r = compose_agents_hooks(&root);
        assert!(r.kits.is_empty());
        assert!(!r.written);
        assert!(!root.join(".agents").exists());
        let _ = fs::remove_dir_all(&root);
    }
}

// ─── engine runtime dirs: the managed .gitignore block ────────────

/// The engine runtime dirs every soul must gitignore: the per-soul LOCAL state
/// of the Subtexture engines. These hold index stores, embeddings, HNSW
/// indexes, and media roots — heavy, high-churn, machine-local, never
/// committed. `.weave/` is not listed: no engine uses it. Removing a live
/// entry commits someone's store at their next save (without ".ravel/" here,
/// a save commits the engine's whole RocksDB store), so check that no repo
/// holds the directory before dropping an entry.
///
/// Pocket law (per goodlux): in any tool's
/// dotdir, `_ignore/` is machine-local and everything else is committed. An
/// engine's entry converges whole-dir → `<dir>_ignore/` per repo, gated on
/// that engine's KNOWN legacy machine-local paths being gone from outside
/// the pocket — the engine's own data migration is the trigger, so the flip
/// can never make a pre-move store committable (the hazard: a transcript
/// tree with a file over GitHub's 100MB cap, one save away from a rejected
/// push). The gate + legacy lists are TRANSITIONAL — they can be removed
/// once every engine has moved.
struct EngineIgnore {
    dir: &'static str,
    /// Known legacy machine-local paths (relative to `dir`) from before the
    /// pocket law. `Some(paths)`: flip to the narrow pocket entry once ALL
    /// are absent. `None`: never flips (whole-dir entry retained).
    legacy: Option<&'static [&'static str]>,
}

const ENGINE_IGNORE: &[EngineIgnore] = &[
    // .pool/ stays untouched until the Pool conversion (per goodlux).
    EngineIgnore { dir: ".pool/", legacy: None },
    // Legacy path list not yet confirmed by the copia owner — whole-dir
    // until it is.
    EngineIgnore { dir: ".copia/", legacy: None },
    // Horae: the live render queue is machine-local sqlite at
    // .horae/sqlite/, which can run to hundreds of MB and must never be
    // committed. Whole-dir until the Horae owner confirms the legacy path
    // list (queue home + PNG spool), then flips to the pocket like every
    // pocket-law engine.
    EngineIgnore { dir: ".horae/", legacy: None },
    // The complete list (the engine's sync writes only these two): store +
    // transcript mirror.
    EngineIgnore { dir: ".ravel/", legacy: Some(&["oxigraph", "transcripts"]) },
    // Pan: defensive single entry.
    EngineIgnore { dir: ".pan/", legacy: Some(&["oxigraph"]) },
    // Punctum keeps its store only in `.punctum/_ignore/`, so there is no
    // legacy path to wait for. Without this entry `git lex save` would
    // commit Punctum's store.
    EngineIgnore { dir: ".punctum/", legacy: Some(&[]) },
];

/// git-lex's own pocket entry. UNCONDITIONAL: a legacy store lives under
/// `.git/lex/`, never loose in `.lex/`, so there is nothing to gate on.
const LEX_POCKET_IGNORE: &str = ".lex/_ignore/";

/// Any folder named `_ignore`, at any depth: every engine's pocket.
const ANY_POCKET_IGNORE: &str = "_ignore/";

/// The ignore entries to emit for this repo's ACTUAL layout: git-lex's own
/// pocket first, then each engine at whole-dir or narrow pocket form per the
/// gate above. Stray files outside a pocket after a flip are committable by
/// law and surface LOUD in git status — gating on dir-emptiness instead of
/// the known list would hide them forever.
fn engine_ignore_entries(root: &Path) -> Vec<String> {
    // Every machine-local store lives in a folder named `_ignore` (the
    // pocket law). One pattern line covers them all, at any depth, so a new
    // engine's pocket is ignored the day it appears, with no list to update
    // (an engine with no line in the list below would otherwise have its
    // store committed). The named lines stay for readers and
    // for engines whose stores are not yet in a pocket.
    let mut entries = vec![ANY_POCKET_IGNORE.to_string(), LEX_POCKET_IGNORE.to_string()];
    for e in ENGINE_IGNORE {
        let flipped = match e.legacy {
            None => false,
            Some(paths) => paths.iter().all(|p| !root.join(e.dir).join(p).exists()),
        };
        if flipped {
            entries.push(format!("{}_ignore/", e.dir));
        } else {
            entries.push(e.dir.to_string());
        }
    }
    entries
}

pub const ENGINE_GITIGNORE_BEGIN: &str = "# >>> git-lex engine runtime (managed) >>>";
pub const ENGINE_GITIGNORE_END: &str = "# <<< git-lex engine runtime (managed) <<<";

/// Idempotently ensure the soul repo's root `.gitignore` carries the managed
/// engine-runtime entries for this repo's layout (`engine_ignore_entries`).
/// Wrapped in a sentinel block so re-runs replace-in-place (never duplicate);
/// the next `git lex kit-update` re-emits the block, which is also how an
/// engine's whole-dir entry converges to its `_ignore/` pocket form after
/// that engine migrates its data. Reports (does NOT auto-remove) files
/// already tracked that now match, so the soul can `git rm --cached` them
/// deliberately — git-lex never mutates the index on the soul's behalf
/// (per goodlux).
pub fn ensure_engine_gitignore(root: &Path) {
    let gitignore = root.join(".gitignore");
    let existing = fs::read_to_string(&gitignore).unwrap_or_default();

    // Build the managed block from the repo's actual layout.
    let entries = engine_ignore_entries(root);
    let mut block = String::from(ENGINE_GITIGNORE_BEGIN);
    block.push('\n');
    for entry in &entries {
        block.push_str(entry);
        block.push('\n');
    }
    block.push_str(ENGINE_GITIGNORE_END);

    // Replace an existing managed block in place, or append a fresh one.
    let new_contents = if let (Some(start), Some(end_idx)) = (
        existing.find(ENGINE_GITIGNORE_BEGIN),
        existing.find(ENGINE_GITIGNORE_END),
    ) {
        let end = end_idx + ENGINE_GITIGNORE_END.len();
        let mut s = String::with_capacity(existing.len());
        s.push_str(&existing[..start]);
        s.push_str(&block);
        s.push_str(&existing[end..]);
        s
    } else if existing.trim().is_empty() {
        format!("{block}\n")
    } else {
        format!("{}\n\n{}\n", existing.trim_end(), block)
    };

    if new_contents != existing
        && fs::write(&gitignore, &new_contents).is_ok() {
            println!(
                "Ensured engine runtime dirs are gitignored ({}).",
                entries.join(" ")
            );
        }

    // Report — but never auto-remove — files already tracked that now match. A
    // soul that committed its engine state before this ran needs a deliberate
    // `git rm --cached` (history retained, files stay on disk).
    report_tracked_engine_paths(root);
}

/// What `remove_engine_gitignore` removed.
pub struct GitignoreRemoval {
    /// The managed block was present and is gone.
    pub removed_block: bool,
    /// Bare lines naming git-lex's own directories, outside the block,
    /// that were removed too.
    pub removed_lines: Vec<String>,
}

/// A bare `.gitignore` line that names a git-lex directory: a line with no
/// markers around it, which nothing else needs.
fn is_git_lex_ignore_line(line: &str) -> bool {
    matches!(
        line.trim(),
        ".lex" | ".lex/" | "/.lex" | "/.lex/" | ".lex/_ignore" | ".lex/_ignore/" | ".git/lex" | ".git/lex/"
    )
}

/// The inverse of `ensure_engine_gitignore`, for `git lex nuke`: every
/// git-lex line leaves the root `.gitignore`. The managed block goes
/// exactly, by its markers; bare lines naming `.lex/`, `.lex/_ignore/` or
/// `.git/lex/` go too (a repo may hold them without markers).
/// Everything else stays byte for byte, and a file left with nothing is
/// deleted. A nuked repository has no use for any of these lines, so
/// none is kept (#48).
pub fn remove_engine_gitignore(root: &Path) -> GitignoreRemoval {
    let gitignore = root.join(".gitignore");
    let Ok(existing) = fs::read_to_string(&gitignore) else {
        return GitignoreRemoval { removed_block: false, removed_lines: Vec::new() };
    };
    let (contents, removed_block) = match (existing.find(ENGINE_GITIGNORE_BEGIN), existing.find(ENGINE_GITIGNORE_END)) {
        (Some(start), Some(end_idx)) if end_idx >= start => {
            let mut end = end_idx + ENGINE_GITIGNORE_END.len();
            if existing[end..].starts_with('\n') {
                end += 1;
            }
            // The blank line ensure_engine_gitignore put before the block.
            let mut start = start;
            if existing[..start].ends_with("\n\n") {
                start -= 1;
            }
            (format!("{}{}", &existing[..start], &existing[end..]), true)
        }
        _ => (existing.clone(), false),
    };
    let mut removed_lines = Vec::new();
    let mut kept = String::with_capacity(contents.len());
    for line in contents.split_inclusive('\n') {
        if is_git_lex_ignore_line(line) {
            removed_lines.push(line.trim().to_string());
        } else {
            kept.push_str(line);
        }
    }
    if removed_block || !removed_lines.is_empty() {
        if kept.trim().is_empty() {
            let _ = fs::remove_file(&gitignore);
        } else {
            let _ = fs::write(&gitignore, &kept);
        }
    }
    GitignoreRemoval { removed_block, removed_lines }
}

/// Print a warning for any git-tracked paths that fall under the engine runtime
/// dirs, with the exact `git rm --cached` line to untrack them. Read-only: this
/// never touches the index.
fn report_tracked_engine_paths(root: &Path) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output();
    let stdout = match out {
        Ok(o) if o.status.success() => o.stdout,
        _ => return,
    };
    // Prefixes to match against tracked paths: the entries actually emitted
    // for this repo's layout (post-flip, e.g. `.ravel/config/` is committable
    // by law — only the pocket must stay untracked) plus legacy trees the
    // report should still catch — `.weave/` (a store under that name is
    // not ignored, so its owner needs the warning) and the capitalized
    // `Pool/` tree of the layout that has no `.pool/`.
    let mut prefixes: Vec<String> = engine_ignore_entries(root);
    prefixes.push(".weave/".to_string());
    prefixes.push("Pool/".to_string());
    let mut hits: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for path in stdout.split(|b| *b == 0) {
        if path.is_empty() {
            continue;
        }
        let p = String::from_utf8_lossy(path);
        for pre in &prefixes {
            if p.starts_with(pre.as_str()) {
                *hits.entry(pre.as_str()).or_insert(0) += 1;
                break;
            }
        }
    }
    if hits.is_empty() {
        return;
    }
    let total: usize = hits.values().sum();
    eprintln!(
        "\nwarning: {total} tracked file(s) match engine runtime dirs and should NOT be committed:"
    );
    for (pre, n) in &hits {
        eprintln!("    {pre} ({n} file(s))");
    }
    eprintln!("  To untrack (history retained, files stay on disk):");
    for pre in hits.keys() {
        eprintln!("    git rm -r --cached {}", pre.trim_end_matches('/'));
    }
    eprintln!("  Then commit the removal. (`Pool/` is legacy — migrate it to `.pool/` first.)\n");
}


#[cfg(test)]
mod gitignore_removal_tests {
    use super::{remove_engine_gitignore, ENGINE_GITIGNORE_BEGIN, ENGINE_GITIGNORE_END};

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("git-lex-gitignore-removal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_block_goes_and_everything_else_stays_byte_for_byte() {
        let d = scratch("mixed");
        let before = format!("target/\n*.log\n\n{ENGINE_GITIGNORE_BEGIN}\n.lex/_ignore/\n.pool/\n{ENGINE_GITIGNORE_END}\n");
        std::fs::write(d.join(".gitignore"), &before).unwrap();
        let r = remove_engine_gitignore(&d);
        assert!(r.removed_block);
        assert!(r.removed_lines.is_empty(), "{:?}", r.removed_lines);
        assert_eq!(std::fs::read_to_string(d.join(".gitignore")).unwrap(), "target/\n*.log\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_that_was_only_the_block_is_deleted() {
        let d = scratch("only");
        std::fs::write(d.join(".gitignore"), format!("{ENGINE_GITIGNORE_BEGIN}\n.lex/_ignore/\n{ENGINE_GITIGNORE_END}\n")).unwrap();
        let r = remove_engine_gitignore(&d);
        assert!(r.removed_block);
        assert!(!d.join(".gitignore").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bare_git_lex_lines_are_removed_and_the_rest_kept() {
        let d = scratch("bare");
        std::fs::write(d.join(".gitignore"), "/target\n.lex/\n.git/lex/\nnode_modules/\n  .lex/_ignore/  \n").unwrap();
        let r = remove_engine_gitignore(&d);
        assert!(!r.removed_block);
        assert_eq!(r.removed_lines, vec![".lex/".to_string(), ".git/lex/".to_string(), ".lex/_ignore/".to_string()]);
        assert_eq!(std::fs::read_to_string(d.join(".gitignore")).unwrap(), "/target\nnode_modules/\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_of_only_bare_lines_is_deleted() {
        let d = scratch("bareonly");
        std::fs::write(d.join(".gitignore"), ".lex/\n").unwrap();
        let r = remove_engine_gitignore(&d);
        assert_eq!(r.removed_lines, vec![".lex/".to_string()]);
        assert!(!d.join(".gitignore").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn no_gitignore_is_fine() {
        let d = scratch("none");
        let r = remove_engine_gitignore(&d);
        assert!(!r.removed_block && r.removed_lines.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
}
