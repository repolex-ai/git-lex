//! Kit lifecycle commands: `kit-update`, `kit-add`, `kit-remove`.
//!
//! Command-level orchestration over the kit internals in `git_lex::kit`:
//! fetching kits, converging scaffold files and hooks, regenerating derived
//! artifacts (SHACL shapes, class templates, folder audit), and keeping the
//! engine runtime dirs (`ENGINE_GITIGNORE_DIRS`) gitignored.

use std::fs;
use std::path::Path;
use git_lex::{Failure, Outcome};

use git_lex::{find_git_root, resolve_kit_spec};

use crate::harness;
use crate::hooks;
use git_lex::kit::{append_optional_kit, fetch_and_validate_optional_kit,
                 installed_kit_sha, record_kit_sha, remote_kit_sha, short_sha,
                 install_scaffold_files_from_skip_existing, kit_config_str,
                 read_repo_yml_optional_kits, remove_kit_install_dir, remove_optional_kit,
                 KitFetchOutcome};
use git_lex::ontology::{self, get_kit_prefix_name, get_kit_types};
use crate::shacl::{build_shacl_shapes, parse_shacl_hints};
use git_lex::kit::ensure_engine_gitignore;
#[cfg(test)]
use git_lex::kit::{ENGINE_GITIGNORE_BEGIN, ENGINE_GITIGNORE_END};
use git_lex::require_git_root;

// ─── kit-update ────────────────────────────────────────────────


/// Fetch a single kit into its install dir. Caller decides whether to
/// remove-and-replace (cleanest for update) or skip-if-present.
/// Returns true on success.
fn fetch_kit_for_update(kit_spec: &str, sha: Option<&str>) -> Outcome<bool> {
    let root = match find_git_root() {
        Some(r) => r,
        None => return Ok(false),
    };
    let (org, repo, _) = resolve_kit_spec(kit_spec);
    let kit_dir = git_lex::layout::kit_dir(&root, &org, &repo);
    // Fetched beside the installed kit and moved into place only when the
    // fetch worked: with no network, the kit that was there stays.
    let fetched = beside(&kit_dir, "fetching");
    let _ = fs::remove_dir_all(&fetched);
    if fs::create_dir_all(&fetched).is_err() {
        return Ok(false);
    }
    let ok = git_lex::kit::fetch_kit_at(kit_spec, &fetched, sha);
    if !matches!(ok, Ok(true)) {
        let _ = fs::remove_dir_all(&fetched);
        return ok;
    }
    let replaced = replace_dir(&fetched, &kit_dir)?;
    if replaced {
        if let Err(e) = git_lex::remove_legacy_kit_dir(&root, &org, &repo) {
            eprintln!("warning: could not remove the old copy of {org}/{repo} under .lex/kit/{}/: {e}", git_lex::LEGACY_KIT_GITHUB_ORG);
        }
    }
    Ok(replaced)
}

/// A folder next to `dir`, named after it: `.<name>.<what>`.
fn beside(dir: &std::path::Path, what: &str) -> std::path::PathBuf {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    dir.with_file_name(format!(".{name}.{what}"))
}

/// Put `new` where `old` is. `old` is moved aside first and put back if the
/// move fails, so there is always a kit at `old`.
fn replace_dir(new: &std::path::Path, old: &std::path::Path) -> Outcome<bool> {
    let aside = beside(old, "replaced");
    let _ = fs::remove_dir_all(&aside);
    let had_old = old.exists();
    if had_old && fs::rename(old, &aside).is_err() {
        let _ = fs::remove_dir_all(new);
        return Ok(false);
    }
    if fs::rename(new, old).is_err() {
        if had_old {
            let _ = fs::rename(&aside, old);
        }
        let _ = fs::remove_dir_all(new);
        return Ok(false);
    }
    let _ = fs::remove_dir_all(&aside);
    Ok(true)
}

/// Regenerate the derived artifacts of every installed kit (the list is
/// repo.yml's). kit-add and kit-remove both change what a shared parent class
/// carries, so every kit's shapes are rebuilt with the new set in view. Class
/// folders are created only for `new_kit`, the kit being added.
fn regenerate_installed_kits(root: &std::path::Path, new_kit: Option<&str>) -> Outcome {
    for spec in git_lex::installed_kit_specs(root) {
        // Compared as kits, not as text: a listed kit may carry a ref.
        let is_new = new_kit.is_some_and(|n| {
            let ((no, nr, _), (o, r, _)) = (resolve_kit_spec(n), resolve_kit_spec(&spec));
            no == o && nr == r
        });
        regenerate_kit_artifacts(&spec, root, is_new)?;
    }
    Ok(())
}

/// Regenerate one kit's derived artifacts: SHACL shapes, class folders +
/// __ClassName.md templates, and the folder-vs-ontology audit.
///
/// Used by both `cmd_kit_update` (in a loop over all kits) and
/// `cmd_kit_add` (single-kit). Stays silent if the kit has no types.
fn regenerate_kit_artifacts(kit_name: &str, root: &std::path::Path, create_folders: bool) -> Outcome {
    match build_shacl_shapes(kit_name) {
        Ok(Some(shapes_path)) => println!("  SHACL shapes regenerated: {}",
            shapes_path.file_name().unwrap_or_default().to_string_lossy()),
        Ok(None) => {} // kit ships no ontology — nothing to regenerate
        Err(e) => {
            return Err(Failure::new([format!("fatal: SHACL shapes generation failed for '{}': {}", kit_name, e), String::from("       a broken kit ontology must not install silently — fix the kit TTL and re-run")].join("\n")));
        }
    }

    let templates_updated = emit_class_templates(kit_name, root, create_folders);

    // Folder audit — only meaningful when the kit declares a folder_base.
    let kit_types = get_kit_types(kit_name);
    let folder_base = kit_config_str(kit_name, "folder base");
    if let Some(ref base) = folder_base {
        let declared_all: std::collections::HashSet<String> =
            kit_types.iter().map(|(name, _)| name.clone()).collect();
        // The folder contract is `git-lex:foldered` (#74) — the SAME shared
        // predicate emit_class_templates applies (ontology::class_gets_folder;
        // two separate computations could drift).
        // Unfoldered classes are graph-only by design. Auditing "every known
        // class" instead would print phantom missing-folder lines.
        let expected: std::collections::HashSet<String> = declared_all
            .iter()
            .filter(|n| ontology::class_gets_folder(kit_name, n))
            .cloned()
            .collect();
        let base_dir = root.join(base);

        let mut missing = Vec::new();
        for name in &expected {
            if !base_dir.join(name).exists() {
                missing.push(name.clone());
            }
        }
        let mut extra = Vec::new();
        if let Ok(entries) = fs::read_dir(&base_dir) {
            for entry in entries.filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                // Extra = a folder no declared class explains — including
                // the folder of a class the kit has retired. A folder
                // for an unfoldered class is NOT extra: that is the owner's
                // choice to keep foldering a graph-only class.
                if entry.path().is_dir() && !declared_all.contains(&name) {
                    extra.push(name);
                }
            }
        }
        if !missing.is_empty() {
            eprintln!("  ⚠ Missing folders (in ontology but not on disk): {}", missing.join(", "));
        }
        // Reap-when-empty (per goodlux): an extra folder holding
        // nothing but kit scaffold debris (`__Name.md` template + `.gitkeep`)
        // is retired-class residue from a kit release that removed or moved
        // the class. Reap it. A folder with ANY real content stays put and
        // keeps its warning — content migration is per-repo, never automatic.
        let extra = if extra.is_empty() { extra } else {
            let declared = folders_declared_by_installed_kits(root);
            let mut kept = Vec::new();
            for name in extra {
                let dir = base_dir.join(&name);
                // Never reap through a symlink. A repo can carry live
                // symlinked trees that look like scaffold from the outside,
                // and a retired class's folder reaches this path — so the
                // guard belongs on the deletion, not on a separate report.
                if !declared.contains(&dir)
                    && !tree_has_symlink(&dir)
                    && folder_is_scaffold_only(&dir, &name)
                    && fs::remove_dir_all(&dir).is_ok()
                {
                    println!("  Reaped retired folder (scaffold only): {}/{}", base, name);
                } else {
                    kept.push(name);
                }
            }
            kept
        };
        if !extra.is_empty() {
            eprintln!("  ⚠ Extra folders (on disk but not in ontology): {}", extra.join(", "));
        }
        if missing.is_empty() && extra.is_empty() && !expected.is_empty() {
            println!("  Folders: {}/{} match ontology ✓", expected.len(), expected.len());
        }

    }

    if templates_updated > 0 {
        println!("  {} class template(s) regenerated.", templates_updated);
    }
    Ok(())
}

/// True when `dir` itself, or ANYTHING beneath it, is a symlink — or when
/// any of it can't be read (doubt = true: the residue receipt says nothing
/// rather than risk describing live symlinked infrastructure as residue).
fn tree_has_symlink(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else { return true };
    if meta.file_type().is_symlink() {
        return true;
    }
    if meta.is_dir() {
        let Ok(entries) = fs::read_dir(dir) else { return true };
        for e in entries.filter_map(|e| e.ok()) {
            if tree_has_symlink(&e.path()) {
                return true;
            }
        }
    }
    false
}

/// True when `dir` contains nothing except its own class template
/// (`__{class_name}.md`) and/or `.gitkeep` — i.e. pure kit scaffold with no
/// agent content. Subdirectories or any other file make it NOT scaffold-only.
fn folder_is_scaffold_only(dir: &Path, class_name: &str) -> bool {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return false,
    };
    let template = format!("__{}.md", class_name);
    for entry in entries.filter_map(|e| e.ok()) {
        if entry.path().is_dir() {
            return false;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name != template && name != ".gitkeep" {
            return false;
        }
    }
    true
}

/// Every folder path any installed kit declares as a foldered class. Guard
/// for the retired-folder reap: a folder that looks "extra" to the kit being
/// audited may legitimately belong to another installed kit sharing the same
/// folder base — those must never be reaped.
fn folders_declared_by_installed_kits(root: &Path) -> std::collections::HashSet<std::path::PathBuf> {
    let mut declared = std::collections::HashSet::new();
    for kit in git_lex::installed_kit_specs(root) {
        let base = kit_config_str(&kit, "folder base");
        for (type_name, _) in &get_kit_types(&kit) {
            if !ontology::class_gets_folder(&kit, type_name) {
                continue;
            }
            let dir = match &base {
                Some(b) => root.join(b).join(type_name),
                None => root.join(type_name),
            };
            declared.insert(dir);
        }
    }
    declared
}

/// Emit the `__ClassName.md` frontmatter template for every foldered class of
/// a kit. This is the CANONICAL template emitter — `git lex init`, `kit-add`
/// and `kit-update` all converge templates through it, so template output is
/// identical no matter which command wrote it. Returns the number of
/// templates written.
pub(crate) fn emit_class_templates(kit_name: &str, root: &std::path::Path, create_folders: bool) -> usize {
    let (_, _, short) = resolve_kit_spec(kit_name);

    let kit_types = get_kit_types(kit_name);
    let shapes_content = git_lex::ontology::read_kit_shapes(kit_name);
    let shacl_hints = parse_shacl_hints(&shapes_content, &short);
    let prefix_name = get_kit_prefix_name(&short);

    let folder_base = kit_config_str(kit_name, "folder base");
    let mut templates_updated = 0usize;
    for (type_name, properties) in &kit_types {
        // Foldered gate: the one shared predicate (#74), so this and the
        // folder audit cannot disagree. The default is graph-only, so
        // vocabulary classes never litter empty folders.
        if !ontology::class_gets_folder(kit_name, type_name) {
            continue;
        }

        let type_dir = if let Some(ref base) = folder_base {
            root.join(base).join(type_name)
        } else {
            root.join(type_name)
        };
        // Create the folder if (a) caller wants it (kit-add / kit-update) and
        // (b) it's missing. Templates land in here either way.
        if create_folders {
            fs::create_dir_all(&type_dir).ok();
            let gitkeep = type_dir.join(".gitkeep");
            if !gitkeep.exists() {
                fs::write(&gitkeep, "").ok();
            }
        } else if !type_dir.exists() {
            // No folder + no create → skip template emit so we don't litter
            // a __ClassName.md in a parent that doesn't have the kit folder.
            continue;
        }
        let template_path = type_dir.join(format!("__{}.md", type_name));

        let mut tmpl = String::new();
        tmpl.push_str("---\n");
        // How to write more than one value, on the surface people copy from
        // (#101). Same reason as the type words (#100): the template gets
        // read far more often than the ontology does.
        tmpl.push_str(&git_lex::multivalue_teaching_block(&short, type_name));
        // ONE LINE PER EMITTED KEY, not per source property.
        //
        // Several source properties can legitimately map onto one key: twin
        // properties that all collapse to relatedToId, and owl:onClass
        // restrictions that each produce their own sh:property on that same
        // path. Both are correct upstream; emitting one template line each
        // is not. A template that repeats a key is rejected by the
        // duplicate-key gate, and it is a kit-managed file a soul never
        // wrote and is told not to edit. The gate is repo-wide, so a
        // template for a class nobody uses would block EVERY save in the
        // repo. It would also break the rule printed in the template's own
        // header: write the key once.
        let mut emitted_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (prop_name, prop_type, _required, _comment) in properties {
            if git_lex::NOT_FOR_THE_WRITER.contains(&prop_name.as_str()) {
                continue;
            }
            let key = format!("{}.{}.{}", short, type_name, prop_name);
            if !emitted_keys.insert(key.clone()) {
                continue;
            }
            let hint = shacl_hints.get(&format!("{}:{}", prefix_name, prop_name));
            let comment = match hint {
                Some(h) => format!(" # {}", h),
                None => match prop_type.as_str() {
                    "reference" => " # IRI — repo-relative path or full IRI".to_string(),
                    _ => String::new(),
                },
            };
            tmpl.push_str(&format!("{}: {}\n", key, comment.trim_start()));
        }
        tmpl.push_str("---\n");
        // The class's authoringGuidance, as the template's BODY. This is the
        // surface that matters most: an agent writing a document by hand —
        // no `git lex create` in the loop — has this template and nothing
        // else. Safe to carry markdown: `__` templates are never walked
        // (nquad::is_template), so nothing here can reach the graph.
        if let Some(guidance) = ontology::get_class_authoring(kit_name, type_name).guidance {
            let guidance = guidance.trim();
            if !guidance.is_empty() {
                tmpl.push('\n');
                tmpl.push_str(guidance);
                tmpl.push('\n');
            }
        }
        // Count only what actually landed: if a swallowed write still
        // counted, "N template(s) regenerated" could be a lie — leaving a
        // stale __Class.md that scaffolds docs with retired keys.
        match fs::write(&template_path, &tmpl) {
            Ok(()) => templates_updated += 1,
            Err(e) => eprintln!(
                "warning: could not write class template {} ({e}) — the on-disk \
                 template is STALE; fix the error and re-run `git lex kit-update`",
                template_path.display()
            ),
        }
    }

    templates_updated
}

/// Build the ordered list of kits a `kit-update` should refresh.
/// Order matters: base first (carries shared scaffold/ontology), then
/// domain, then optionals (alphabetical for determinism in output).
///
/// A `target` is checked against the installed kits, and a kit that is not
/// installed is refused, but it does not shorten the list.
pub(crate) fn collect_kits_for_update(root: &std::path::Path, target: Option<&str>) -> Outcome<Vec<String>> {
    let all = git_lex::installed_kit_specs(root);
    match target {
        None => Ok(all),
        Some(t) => {
            // Exact match against installed list. Allow short or long form by
            // resolving both sides to canonical (org, repo) tuples.
            let (t_org, t_repo, _) = resolve_kit_spec(t);
            let matched: Vec<String> = all.into_iter()
                .filter(|k| {
                    let (o, r, _) = resolve_kit_spec(k);
                    o == t_org && r == t_repo
                })
                .collect();
            if matched.is_empty() {
                return Err(Failure::new(format!("Kit '{}' is not installed in this repo. Use `git lex kit-add` first.", t)));
            }
            // Naming a kit does not narrow the fetch: every installed kit is
            // refreshed. Kits depend on each other through the base kit's
            // ontology, so refreshing one alone can leave another failing its
            // rules (a newer base kit can require a property that an older
            // domain kit's documents lack, which blocks the save). A refresh
            // takes seconds.
            let _ = matched;
            Ok(git_lex::installed_kit_specs(root))
        }
    }
}

/// `--to <ref>`: write the ref the named kit is held at into repo.yml,
/// after checking that the kit's repository has it. The update that follows
/// then fetches it like any other held kit.
fn hold_kit_at(root: &std::path::Path, kit_arg: Option<&str>, at: &str) -> Outcome {
    let Some(kit) = kit_arg else {
        return Err(Failure::new("`--to` moves one kit, so name it: git lex kit-update <kit> --to <ref>"));
    };
    if at.is_empty() || at.chars().any(|c| c.is_whitespace() || c == '@' || c == '#' || c == '"' || c == '\'') {
        return Err(Failure::new(format!("'{at}' cannot be a tag, branch or commit name.")));
    }
    // `base` is this repository's base kit, whichever repository that is.
    let base = git_lex::base_kit_spec(root);
    let kit = if kit == "base" { git_lex::split_kit_ref(&base).0 } else { kit };
    let (org, repo, _) = resolve_kit_spec(kit);
    let installed = collect_kits_for_update(root, None)?;
    if !installed.iter().any(|k| {
        let (o, r, _) = resolve_kit_spec(k);
        o == org && r == repo
    }) {
        return Err(Failure::new(format!("Kit '{kit}' is not installed in this repo. Use `git lex kit-add` first.")));
    }
    if remote_kit_sha(&format!("{org}/{repo}@{at}")).is_none() {
        return Err(Failure::new([
            format!("'{at}' could not be found in https://github.com/{org}/{repo}."),
            String::from("Check that it has a tag or branch of that name, and that it can be reached."),
            String::from("Nothing was changed."),
        ].join("\n")));
    }
    let repo_yml = git_lex::layout::repo_yml(root);
    // The base kit is held on its own line, never on a `kit:` line that
    // happens to name it: the list of installed kits takes it from there.
    if git_lex::is_base_kit(root, &format!("{org}/{repo}")) {
        git_lex::kit::set_base_kit(&repo_yml, &format!("{org}/{repo}@{at}")).map_err(|e| Failure::new(format!("cannot write .lex/repo.yml: {e}")))?;
        println!("The base kit '{org}/{repo}' is now held at {at} (written to .lex/repo.yml as base_kit:).");
        return Ok(());
    }
    match git_lex::kit::set_kit_ref(&repo_yml, &format!("{org}/{repo}"), at) {
        Ok(true) => {
            println!("Kit '{org}/{repo}' is now held at {at} (written to .lex/repo.yml).");
            Ok(())
        }
        Ok(false) => Err(Failure::new(format!("Kit '{org}/{repo}' is installed but its line in .lex/repo.yml could not be found. Nothing was changed."))),
        Err(e) => Err(Failure::new(format!("cannot write .lex/repo.yml: {e}"))),
    }
}

pub(crate) fn cmd_kit_update(kit_arg: Option<String>, to: Option<String>) -> Outcome {
    let root = require_git_root()?;
    let lex_dir = git_lex::layout::lex_dir(&root);

    if !lex_dir.exists() {
        return Err(Failure::new("Not a git-lex repo. Run 'git lex init' first."));
    }
    if let Some(at) = &to {
        hold_kit_at(&root, kit_arg.as_deref(), at)?;
    }
    // `base` names this repository's base kit from here on as well.
    let kit_arg = kit_arg.map(|k| if k == "base" { git_lex::split_kit_ref(&git_lex::base_kit_spec(&root)).0.to_string() } else { k });

    // Every installed kit is fetched and every installed kit is rebuilt,
    // whether or not one was named. The rebuild can never be narrower than
    // that: converge_ontology_mirror below rewrites .lex/ontology/ for every
    // kit as an exact mirror of its payload, which does not contain the
    // derived -shapes.ttl, so every kit's shapes are deleted on every run and
    // must be rebuilt on every run. A kit left without shapes emits its
    // literals untyped (the typed-literal map is parsed out of the shape
    // files), an untyped literal does not match the typed one it should
    // replace, and the property ends up holding two values until the store
    // is rebuilt in full. The two lists are kept as two names so that a
    // change to what is fetched cannot narrow what is rebuilt (#102).
    let kits_to_fetch = collect_kits_for_update(&root, kit_arg.as_deref())?;
    let all_installed_kits = collect_kits_for_update(&root, None)?;

    // Fetch every kit fresh. Bail on any fetch failure — partial state is
    // worse than no state, and the only way to fail here is network/auth
    // (since the spec was validated against the installed list).
    // Version receipt. The tarball fetch is an archive of refs/heads/main with
    // no commit id inside it, so without a receipt "Kit update complete" could
    // report success while landing byte-identical content — and nobody could
    // tell the difference from inside their own repo, or check whether an
    // expected kit change had arrived. So: resolve the remote tip BEFORE the
    // fetch, read what was installed BEFORE the wipe, and say plainly which
    // of the three things happened.
    let mut already_current = 0usize;
    for spec in &kits_to_fetch {
        let (org, repo, _) = resolve_kit_spec(spec);
        let kit_dir = git_lex::layout::kit_dir(&root, &org, &repo);
        let before = installed_kit_sha(&git_lex::existing_kit_dir(&root, &org, &repo));
        let remote = remote_kit_sha(spec);
        if let Some(at) = git_lex::split_kit_ref(spec).1 {
            // A kit held at a ref is never replaced by a guess: when the ref
            // cannot be read, what is installed stays.
            let Some(r) = &remote else {
                return Err(Failure::new([
                    format!("Kit '{org}/{repo}' is set to '{at}' in .lex/repo.yml, and that could not be found."),
                    format!("Check that https://github.com/{org}/{repo} has a tag or branch of that name, and that it can be reached."),
                    String::from("Nothing was changed."),
                ].join("\n")));
            };
            if kit_dir.exists() && before.as_deref() == Some(r.as_str()) {
                println!("Kit '{org}/{repo}' is at {at} ({}), as set. Not fetched again.", short_sha(r));
                already_current += 1;
                continue;
            }
        }

        println!("Updating kit '{}/{}' from GitHub...", org, repo);
        if !fetch_kit_for_update(spec, remote.as_deref())? {
            return Err(Failure::new([format!("Failed to fetch kit '{}' from GitHub.", spec), format!("Check network access to https://github.com/{}/{}", org, repo)].join("\n")));
        }

        match (&before, &remote) {
            // Already current is a FIRST-CLASS outcome, not a quieter success
            // (per w3bl0rd): "nothing changed" is the reading people most
            // need and the one a success message is most likely to swallow.
            (Some(b), Some(r)) if b == r => {
                println!("  already current ({})", short_sha(r));
                already_current += 1;
            }
            (Some(b), Some(r)) => println!("  {} -> {}", short_sha(b), short_sha(r)),
            (None, Some(r)) => println!("  now at {} (no previous version recorded)", short_sha(r)),
            // Unknown is reported as unknown. A fetch that worked while
            // ls-remote did not is still a real fetch, but this run cannot
            // say what landed, and must not pretend otherwise.
            (_, None) => println!("  fetched, but the version could not be determined \
                                   (could not reach the remote to ask)"),
        }
        if let Some(r) = &remote {
            record_kit_sha(&kit_dir, r);
        }
    }

    // Install each kit's files. Missing → installed; identical → no-op;
    // differing → converged to the kit version (no backup — git history is
    // the backup, per goodlux). SOUL.md is never overwritten.
    let mut total_installed = 0usize;
    let mut total_skipped = 0usize;
    let mut all_updated: Vec<String> = Vec::new();
    let mut all_kept_aside: Vec<(String, String)> = Vec::new();
    let mut total_swept_baks = 0usize;
    // #72: which kit(s) converged each path this run. Two kits shipping the
    // SAME path with different content flip the file back and forth every
    // update — the last kit silently wins by install order, not intent.
    // Example: a base kit that ships an empty .claude/CLAUDE.md while a
    // domain kit ships the real one converges the path twice per update.
    let mut converged_by: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for spec in &kits_to_fetch {
        let (org, repo, _) = resolve_kit_spec(spec);
        let kit_dir = git_lex::existing_kit_dir(&root, &org, &repo);
        let report = install_scaffold_files_from_skip_existing(&kit_dir);
        total_installed += report.installed;
        total_skipped += report.skipped;
        total_swept_baks += report.swept_baks;
        for path in &report.updated {
            converged_by.entry(path.clone()).or_default().push(repo.clone());
        }
        all_updated.extend(report.updated);
        all_kept_aside.extend(report.kept_aside);
    }
    // What a kit planted and no longer ships is removed, and each path is
    // printed: a renamed kit skill must not leave its old name behind.
    // Every installed kit is asked, not only the one being updated: a file
    // another kit ships has not been dropped.
    let kit_dirs: Vec<std::path::PathBuf> = all_installed_kits
        .iter()
        .map(|spec| git_lex::kit_install_dir_for_spec(&root, spec))
        .collect();
    let dropped = git_lex::kit::remove_dropped_kit_files(&root, &kit_dirs);
    // A kit that renamed a file ships it under a new name in the same
    // folder, usually with `<kit>-kit-` in front. Saying "removed" for those
    // reads as if the skill were gone, so a dropped file whose new name is
    // there is reported as renamed.
    let renamed_to = |old: &str| -> Option<String> {
        let path = std::path::Path::new(old);
        let stem = path.file_stem()?.to_string_lossy().to_string();
        let folder = root.join(path.parent()?);
        std::fs::read_dir(&folder).ok()?.flatten().find_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let (_, rest) = name.split_once("-kit-")?;
            (rest == format!("{stem}.md")).then(|| path.parent().map(|p| p.join(&name).display().to_string()).unwrap_or(name.clone()))
        })
    };
    let (renamed, removed): (Vec<_>, Vec<_>) = dropped.iter().map(|old| (old, renamed_to(old))).partition(|(_, new)| new.is_some());
    if !renamed.is_empty() {
        println!("Renamed {} kit file(s); the kit ships them under a new name now:", renamed.len());
        for (old, new) in &renamed {
            println!("  {old} → {}", new.as_deref().unwrap_or(""));
        }
    }
    if !removed.is_empty() {
        println!(
            "Removed {} kit file(s) that no installed kit ships any more (the old copies are in git history):",
            removed.len()
        );
        for (path, _) in &removed {
            println!("  {path}");
        }
    }
    if total_swept_baks > 0 {
        println!(
            "Swept {} retired .bak convergence backup(s) — git history is the backup",
            total_swept_baks
        );
    }
    for (path, kits) in &converged_by {
        if kits.len() > 1 {
            eprintln!(
                "⚠ kit CONFLICT: {} is shipped by {} — each kit-update rewrites it {} times \
                 and `{}` wins only by install order. This is a kit-lane bug: exactly one \
                 kit should ship this file. Report it to the kit owner.",
                path,
                kits.join(" AND "),
                kits.len(),
                kits.last().map(String::as_str).unwrap_or("?")
            );
        }
    }

    // Stored-query starters: create .lex/query/ with the defaults if this
    // repo has never had one (folder exists = operator's, untouched).

    // File-level hook reap (twin of the registration reap) — extracted
    // step, see fn doc.
    reap_stale_hooks(&root);

    // Nothing writes .kit-latest drift sidecars; sweep any that are left.
    let swept = git_lex::kit::sweep_kit_latest_files(&root);
    if !swept.is_empty() {
        println!("Swept {} leftover .kit-latest file(s) (retired mechanism)", swept.len());
    }

    if total_installed > 0 || total_skipped > 0 || !all_updated.is_empty() {
        println!("Scaffold: {} file(s) installed, {} unchanged", total_installed, total_skipped);
        if !all_updated.is_empty() {
            println!(
                "Updated {} file(s) to the kit's version:",
                all_updated.len()
            );
            for path in &all_updated {
                println!("  {}", path);
            }
        }
        if !all_kept_aside.is_empty() {
            println!(
                "{} of them had changes that were not saved. Each old copy is kept as a git object:",
                all_kept_aside.len()
            );
            for (path, id) in &all_kept_aside {
                println!("  {}   git cat-file -p {}", path, short_sha(id));
            }
            println!("  Git may clear these away after two weeks. Copy out what you want to keep.");
        }
    }

    // Refresh substrate identity for every active substrate. Identity is
    // per-repo, not per-kit, so this runs once after all kit scaffolds are
    // in place. Each substrate gets its own injection pass.
    //
    // This pass is what registers hooks + writes the identity env block into
    // settings.json — through the ONE shared gate, whose no-agent_name
    // branch is LOUD: a silent skip there would leave hooks installed but
    // never firing (#67).
    harness::run_substrate_setup(&root, None)?;

    // Converge the managed-by header onto .lex/repo.yml. Runs here because
    // kit-update runs at every compaction, so every existing repo gets the
    // header with no one doing anything.
    // Idempotent; a failure is a warning, never a blocked update — a
    // missing comment is a teaching gap, not a broken repo.
    if let Err(e) = git_lex::git::ensure_repo_yml_header(&root) {
        eprintln!("warning: could not add the managed-by header to .lex/repo.yml: {e}");
    }

    // Retired-mechanism sweeps (legacy .env, ontology/kit/ tier,
    // link_semantics key) — extracted step, see fn doc.
    sweep_legacy_layouts(&root);

    // #71: converge .lex/ontology/ to exactly what the installed kits
    // own — extracted step, see fn doc.
    converge_ontology_mirror(&root);

    // Converge the engine runtime-dir gitignore on every existing soul. A soul
    // with a hand-written .gitignore may lack the `.pool/`/`.copia/`/`.weave/`
    // lines, and without them its engine index stores get committed to git
    // (hundreds of store files in one repo). Idempotent: adds
    // the sentinel block once, reports already-tracked files that now match so the
    // soul can `git rm --cached` them deliberately (never auto-mutates the index).
    ensure_engine_gitignore(&root);

    // Regenerate derived artifacts (shapes, class templates, folder audit)
    // for EVERY installed kit — never just the fetched one (#102). The
    // mirror above deleted every kit's shapes; whatever is not rebuilt here
    // stays deleted. Base first, same ordering rule as the fetch list.
    for spec in &all_installed_kits {
        let (org, repo, _) = resolve_kit_spec(spec);
        println!("Regenerating artifacts for '{}/{}'...", org, repo);
        regenerate_kit_artifacts(spec, &root, true)?;
    }

    // Converge the git pre-commit hook to the current managed section.
    // A repo may carry unmarked hook lines calling `git-lex extract` /
    // `validate`, which are not subcommands — without this, every save
    // fails until the hook is refreshed by hand.
    match hooks::install_hook() {
        Ok(()) => println!("Pre-commit hook: converged to current version."),
        Err(e) => {
            return Err(Failure::new([format!("ERROR: could not refresh the pre-commit hook: {e}"), String::from("`git lex save` may fail until the hook is fixed.")].join("\n")));
        }
    }

    // Identity floor: self-heal soul.Soul.soulId in the root SOUL.md from
    // the genesis sha (#29 — fills a missing/empty value AND corrects a
    // wrong one; the receipt prints inside heal_soul_id). A missing
    // SOUL.md was just restored by the scaffold install above; if it's
    // STILL absent something upstream is broken — say so rather than
    // letting the next save fail-loud without context.
    if let git_lex::soul_md::HealOutcome::NoSoulMd = git_lex::soul_md::heal_soul_id(&root) {
        eprintln!("warning: root SOUL.md is missing and the kit scaffold did not restore it —");
        eprintln!("`git lex sync`/`save` will refuse to run until it exists.");
    }
    // The username SOUL.md declares goes onto the machine's list of keys
    // (once; it is permanent there) and into .lex/repo.yml.
    if let Some(host) = git_lex::identity::host_dir() {
        match git_lex::identity::adopt_username(&root, &host, git_lex::identity::now_secs()) {
            Ok(_) => {}
            Err(why) => eprintln!("warning: {why}"),
        }
    }
    git_lex::soul_md::heal_store_lines(&root);
    // A soul with no username keeps its old address, and nothing else in
    // this run would say why.
    if git_lex::soul_md::soul_kit_installed(&root) && root.join("SOUL.md").is_file() {
        match git_lex::soul_md::username_at(&root) {
            Some(name) if git_lex::identity::valid_username(&name) => {}
            Some(name) => println!(
                "SOUL.md: soul.Soul.username is {name:?}, which cannot be used: a username is one word of lowercase \
                 letters and digits with at least one letter from g to z. Until it is, this soul keeps its old address."
            ),
            None => println!(
                "SOUL.md has no soul.Soul.username line, so this soul keeps its old address \
                 (https://subtexture.org/soul/Soul/<first commit>) and its store stays under https://subtexture.org/. \
                 The name is permanent once taken, so it is the soul's human who says what it is. \
                 Then add `soul.Soul.username: \"<name>\"` to SOUL.md's frontmatter and run `git lex kit-update` again."
            ),
        }
    }

    if already_current > 0 {
        println!("{} of {} kit(s) were already current — nothing changed for those.",
            already_current, kits_to_fetch.len());
    }
    println!("Kit update complete: {} kit(s) fetched, {} kit(s) rebuilt.",
             kits_to_fetch.len(), all_installed_kits.len());

    git_lex::context::refresh(&root);
    Ok(())
}

/// kit-update step: file-level hook reap (twin of the registration reap).
/// The keep-set MUST come from ALL installed kits — not just the kits
/// being updated — or a single-kit `kit-update soul` would reap every
/// other kit's hooks (moved to .bak and deregistered). Non-updated kits
/// weren't re-fetched, but
/// their install dirs are already on disk from their own install. If any
/// installed kit's dir is missing we can't know its hook set, so the reap
/// is SKIPPED (loudly) rather than guessed. Removed files stay beside as
/// `<file>.bak` — a reaped personal hook may be uncommitted user work,
/// the one case git history cannot cover — and their now-dangling
/// settings.json registrations get pruned by the substrate-setup pass
/// (the file is gone → its registration reaps).
fn reap_stale_hooks(root: &Path) {
    let mut kit_hook_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut reap_safe = true;
    for spec in git_lex::installed_kit_specs(root) {
        let kit_dir = git_lex::kit_install_dir_for_spec(root, &spec);
        if !kit_dir.exists() {
            eprintln!(
                "  ⚠ Kit '{}' has no install dir ({}); skipping the hook reap this run \
                 (can't know which hooks it ships). Run a full `git lex kit-update` to repair.",
                spec,
                kit_dir.display()
            );
            reap_safe = false;
            continue;
        }
        for name in git_lex::kit::kit_shipped_hook_names(&kit_dir) {
            kit_hook_names.insert(name);
        }
    }
    // Remove any .claude/hooks/*.sh that is neither kit-shipped nor a
    // `<Event>-local-*.sh` personal hook — this kills old-named hooks left
    // behind by a rename (otherwise old + new are both present and both
    // fire).
    if reap_safe {
        let reaped_hooks = git_lex::kit::reap_non_kit_non_local_hooks(root, &kit_hook_names);
        if !reaped_hooks.is_empty() {
            println!(
                "Removed {} hook file(s) no installed kit ships (old copy kept as <file>.bak):",
                reaped_hooks.len()
            );
            for path in &reaped_hooks {
                println!("  {}", path);
            }
        }
    }
}

/// kit-update step: sweep residue of layouts git-lex does not use. Three
/// lanes, all self-healing no-ops once clean:
/// - legacy `.env` (identity lives in .claude/settings.json; a leftover
///   .env can silently WIN over settings.json when both exist);
/// - legacy `.lex/ontology/kit/` tier (a single-kit layout; the resolver
///   is canonical-path-based and never reads it, so stale shapes there
///   only confuse);
/// - the `link_semantics:` repo.yml key (there is ONE link law, per
///   goodlux — inert config left lying around reads as meaning
///   something).
fn sweep_legacy_layouts(root: &Path) {
    let legacy_env = root.join(".env");
    if legacy_env.exists()
        && fs::remove_file(&legacy_env).is_ok() {
            println!("Removed legacy .env — identity now lives in .claude/settings.json");
        }

    let legacy_ontology = git_lex::layout::kit_ontology_dir(root, "kit");
    if legacy_ontology.exists()
        && fs::remove_dir_all(&legacy_ontology).is_ok() {
            println!("Removed legacy .lex/ontology/kit/ — shapes now resolve via canonical .lex/ontology/<short>/ path");
        }

    let ryml = git_lex::layout::repo_yml(root);
    if let Ok(content) = fs::read_to_string(&ryml)
        && content.lines().any(|l| l.trim_start().starts_with("link_semantics:")) {
            let cleaned: String = content
                .lines()
                .filter(|l| !l.trim_start().starts_with("link_semantics:"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            if fs::write(&ryml, cleaned).is_ok() {
                println!("Removed retired `link_semantics:` key from .lex/repo.yml (one link law)");
            }
        }
}

/// #71 (kit-update step): converge .lex/ontology/ to exactly what the
/// installed kits own. Kit installs copy additively and never delete, so
/// directories no installed kit ships can remain (top-level fm/ git/ lex/
/// lex-o/, removed optional kits, nested git-lex/git2/) — and the
/// ontology loader walks the WHOLE tree, so without this sweep their
/// stale vocabulary loads into the ontology graph. Ownership derives from the
/// installed kit payloads (.lex/kit/<org>/<repo>/ontology/<short>/):
/// unowned top-level dirs are reaped, owned dirs converge to an exact
/// MIRROR of their payload so nested leftovers go too. The -shapes.ttl
/// derived artifacts are regenerated just below, so the mirror losing
/// them is part of the design, not a casualty.
fn converge_ontology_mirror(root: &Path) {
    // Every error propagates: this copier rebuilds a dir
    // the sweep deletes, so a swallowed failure guts the live ontology
    // and the loader then reads "kit ships no ontology" — validation
    // silently skipped, object properties emitted as string literals.
    fn copy_dir_recursive(
        src: &std::path::Path,
        dest: &std::path::Path,
    ) -> std::io::Result<()> {
        fs::create_dir_all(dest)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            let d = dest.join(e.file_name());
            if e.path().is_dir() {
                copy_dir_recursive(&e.path(), &d)?;
            } else {
                fs::copy(e.path(), &d)?;
            }
        }
        Ok(())
    }
    // Ownership comes from the kits repo.yml lists (#17), never from whatever
    // install dirs happen to be on disk.
    let mut payload_dirs: Vec<(String, std::path::PathBuf)> = Vec::new();
    for spec in git_lex::installed_kit_specs(root) {
        let ont = git_lex::kit_install_dir_for_spec(root, &spec).join("ontology");
        if let Ok(shorts) = fs::read_dir(&ont) {
            for s in shorts.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
                payload_dirs.push((s.file_name().to_string_lossy().to_string(), s.path()));
            }
        }
    }
    // Fail-safe: an empty payload set means the kit tree is in a state
    // this sweep can't reason about — touch nothing.
    if !payload_dirs.is_empty() {
        let owned: std::collections::HashSet<&String> =
            payload_dirs.iter().map(|(n, _)| n).collect();
        let ont_root = git_lex::layout::ontology_dir(root);
        if let Ok(entries) = fs::read_dir(&ont_root) {
            for e in entries.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
                let name = e.file_name().to_string_lossy().to_string();
                if !owned.contains(&name) && fs::remove_dir_all(e.path()).is_ok() {
                    println!(
                        "Reaped orphaned ontology dir (no installed kit owns it): .lex/ontology/{}",
                        name
                    );
                }
            }
        }
        for (name, src) in &payload_dirs {
            let dest = ont_root.join(name);
            // Build the mirror BESIDE the live dir, then swap. Deleting
            // the live dir first and then copying would let one failed
            // copy leave .lex/ontology/<short>/ empty, and that path is
            // the documented contract external consumers (Pool) read
            // alone. This way a failure leaves the live dir untouched and
            // says so.
            let tmp = ont_root.join(format!(".{}.kit-tmp", name));
            let _ = fs::remove_dir_all(&tmp);
            if let Err(e) = copy_dir_recursive(src, &tmp) {
                eprintln!(
                    "ERROR: building the ontology mirror for `{name}` failed ({e}) — \
                     the live .lex/ontology/{name}/ is UNTOUCHED. Fix the error \
                     (disk/permissions) and re-run `git lex kit-update`."
                );
                let _ = fs::remove_dir_all(&tmp);
                continue;
            }
            if dest.exists()
                && let Err(e) = fs::remove_dir_all(&dest) {
                    eprintln!(
                        "ERROR: could not clear .lex/ontology/{name}/ for convergence \
                         ({e}) — left as-is; re-run `git lex kit-update` after fixing."
                    );
                    let _ = fs::remove_dir_all(&tmp);
                    continue;
                }
            if let Err(e) = fs::rename(&tmp, &dest) {
                eprintln!(
                    "ERROR: ontology mirror swap for `{name}` failed ({e}) — \
                     .lex/ontology/{name}/ is MISSING until a re-run of \
                     `git lex kit-update` succeeds. The kit payload copy is intact."
                );
                let _ = fs::remove_dir_all(&tmp);
            }
        }
    }
}

// ─── kit-add ─────────────────────────────────────────────────────

/// Add an optional kit to the repo. Validates `scope: optional`, installs
/// scaffold via the drift-handler, creates class folders + templates, and
/// records the kit in `repo.yml`'s `optional_kits:` list.
pub(crate) fn cmd_kit_add(kit_spec: String) -> Outcome {
    let root = require_git_root()?;
    let lex_dir = git_lex::layout::lex_dir(&root);
    if !lex_dir.exists() {
        return Err(Failure::new("Not a git-lex repo. Run 'git lex init' first."));
    }
    let (org, repo, _) = resolve_kit_spec(&kit_spec);
    let canonical_spec = format!("{}/{}", org, repo);

    // Refuse to re-add an already-installed kit; the right move is kit-update.
    let already: Vec<String> = read_repo_yml_optional_kits(&lex_dir.join("repo.yml"));
    let already_present = already.iter()
        .any(|s| {
            let (o, r, _) = resolve_kit_spec(s);
            o == org && r == repo
        });
    if already_present {
        return Err(Failure::new(format!("Kit '{}' is already installed. Use `git lex kit-update {}` to refresh it.", canonical_spec, canonical_spec)));
    }

    // Also refuse if it's the domain or base kit — those install via init,
    // not kit-add.
    if git_lex::is_base_kit(&root, &canonical_spec) {
        return Err(Failure::new(format!("Kit '{}' is the base kit — installed implicitly by `git lex init`. Cannot kit-add.", canonical_spec)));
    }
    if let Some(domain) = git_lex::RepoYml::load(&root).domain_kit() {
        let (d_org, d_repo, _) = resolve_kit_spec(&domain);
        if d_org == org && d_repo == repo {
            return Err(Failure::new(format!("Kit '{}' is this repo's domain kit. Cannot kit-add a domain kit.", canonical_spec)));
        }
    }

    // The ref given, else the kit's newest release, else its main branch.
    let install = git_lex::kit::install_spec(&kit_spec, None)?;
    match git_lex::split_kit_ref(&install).1 {
        Some(at) => println!("Fetching '{}' at {} from GitHub...", canonical_spec, at),
        None => println!("Fetching '{}' from GitHub (no release yet, following its main branch)...", canonical_spec),
    }
    let kit_dir = match fetch_and_validate_optional_kit(&install)? {
        KitFetchOutcome::Ready(p) => p,
        KitFetchOutcome::FetchFailed => {
            return Err(Failure::new([format!("Failed to fetch kit '{}' from GitHub.", canonical_spec), format!("Check that https://github.com/{}/{} exists and is reachable.", org, repo)].join("\n")));
        }
        KitFetchOutcome::ScopeMismatch(found_scope) => {
            eprintln!(
                "Kit '{}' has scope `{:?}`, not `Optional`. Use `git lex init --kit {}` for a domain kit.",
                canonical_spec, found_scope, canonical_spec
            );
            // Leave the fetched dir for inspection but back out of the install.
            return Err(Failure::new(""));
        }
    };
    // A kit that builds on another is not installed without it.
    let missing = git_lex::kit::missing_requirements(&root, &kit_dir);
    if !missing.is_empty() {
        let _ = fs::remove_dir_all(&kit_dir);
        return Err(Failure::new([
            format!("Kit '{}' needs {}, which this repository does not have.", canonical_spec, missing.join(" and ")),
            String::from("Install what it needs first: an add-on kit with `git lex kit-add <kit>`; a main kit is chosen at `git lex init --kit <kit>`."),
            String::from("Nothing was changed."),
        ].join("\n")));
    }
    println!("Kit fetched at {}.", kit_dir.strip_prefix(&root).unwrap_or(&kit_dir).display());

    // Record in repo.yml FIRST: repo.yml is the only answer to "which kits
    // are installed" (#17), so the artifacts below are generated for a kit
    // that is already listed.
    let repo_yml = lex_dir.join("repo.yml");
    if let Err(e) = append_optional_kit(&repo_yml, &install) {
        return Err(Failure::new([format!("fatal: could not record '{}' in .lex/repo.yml: {}", canonical_spec, e), format!("The kit was fetched but NOT installed. Fix the file and run `git lex kit-add {}` again.", canonical_spec)].join("\n")));
    }
    println!("Recorded '{}' under optional_kits in .lex/repo.yml.", install);

    // Install scaffold. For a new optional kit nothing should exist locally
    // yet, so this is almost entirely fresh-install — but if the agent has
    // already hand-authored files matching the kit's paths, those converge to
    // the kit version (no backup — git history is the backup, per goodlux).
    let report = install_scaffold_files_from_skip_existing(&kit_dir);
    if report.installed > 0 || report.skipped > 0 || !report.updated.is_empty() {
        println!(
            "Scaffold: {} file(s) installed, {} unchanged",
            report.installed, report.skipped
        );
        if !report.updated.is_empty() {
            println!(
                "Updated {} file(s) to the kit's version:",
                report.updated.len()
            );
            for path in &report.updated {
                println!("  {}", path);
            }
        }
    }

    // Regenerate derived artifacts for EVERY installed kit, not only this
    // one (per goodlux): a property the new kit declares on a shared
    // parent class belongs in the other kits' shapes now, not at the next
    // kit-update. The new kit's class folders are created on disk
    // immediately — discoverability.
    println!("Regenerating artifacts for '{}/{}' and the kits already installed...", org, repo);
    regenerate_installed_kits(&root, Some(&canonical_spec))?;

    // Register the kit's hooks (and reap any orphans) in the substrate
    // config. install_scaffold_files_from_skip_existing above copies the
    // hook *files* to .claude/hooks/, but a hook does nothing until it's
    // registered under its event in settings.json — run_substrate_setup is
    // that pass, the ONE shared gate with the loud no-agent_name branch
    // (#67). Identity is per-repo,
    // not per-kit, so it re-derives the whole hook set from all installed
    // kits — exactly the convergent behavior we want.
    harness::run_substrate_setup(&root, None)?;

    println!("Kit '{}' added.", canonical_spec);

    git_lex::context::refresh(&root);
    Ok(())
}

// ─── kit-remove ──────────────────────────────────────────────────

/// Remove an optional kit. Scrubs from repo.yml's optional_kits list and
/// deletes `.lex/kit/{org}/{repo}/`. Asks before deleting content folders
/// (e.g. `Innerworld/`) unless --force.
pub(crate) fn cmd_kit_remove(kit_spec: String, force: bool) -> Outcome {
    let root = require_git_root()?;
    let lex_dir = git_lex::layout::lex_dir(&root);
    if !lex_dir.exists() {
        return Err(Failure::new("Not a git-lex repo. Run 'git lex init' first."));
    }
    let (org, repo, _) = resolve_kit_spec(&kit_spec);
    let canonical_spec = format!("{}/{}", org, repo);

    // Refuse to remove the base or domain kit.
    if git_lex::is_base_kit(&root, &canonical_spec) {
        return Err(Failure::new("Cannot remove the base kit."));
    }
    if let Some(domain) = git_lex::RepoYml::load(&root).domain_kit() {
        let (d_org, d_repo, _) = resolve_kit_spec(&domain);
        if d_org == org && d_repo == repo {
            return Err(Failure::new(format!("Cannot remove the domain kit ('{}'). To switch domain kits, re-init.", canonical_spec)));
        }
    }

    // Verify it's in the optional_kits list. If not, nothing to do — but
    // still try to remove the on-disk dir in case of a half-removed state.
    let in_optionals = read_repo_yml_optional_kits(&lex_dir.join("repo.yml"))
        .iter()
        .any(|s| {
            let (o, r, _) = resolve_kit_spec(s);
            o == org && r == repo
        });
    if !in_optionals {
        return Err(Failure::with_code(format!("Kit '{}' is not in optional_kits. Nothing to remove.", canonical_spec), 0));
    }

    // A kit another installed kit builds on stays until that one is gone.
    let needed_by = git_lex::kit::kits_requiring(&root, &org, &repo, &resolve_kit_spec(&canonical_spec).2);
    if !needed_by.is_empty() {
        return Err(Failure::new([
            format!("Kit '{}' is needed by {}.", canonical_spec, needed_by.join(" and ")),
            String::from("Remove that first, then this one. Nothing was changed."),
        ].join("\n")));
    }

    // Identify the kit's content folder for the prompt. read folder_base
    // from the kit's kit.yml before we delete the install dir.
    let folder_base = kit_config_str(&canonical_spec, "folder base");
    let kit_types = get_kit_types(&canonical_spec);

    // Prompt before deleting content folders.
    let content_dir = folder_base.as_ref().map(|b| root.join(b));
    let content_exists = content_dir.as_ref().map(|p| p.exists()).unwrap_or(false);
    let mut delete_content = false;
    if content_exists {
        if force {
            delete_content = true;
        } else {
            eprint!(
                "Kit '{}' has a content folder at `{}/` with {} class folder(s). \
                 Delete it (with all your authored content inside)? [y/N] ",
                canonical_spec,
                folder_base.as_deref().unwrap_or("?"),
                kit_types.len()
            );
            let mut input = String::new();
            std::io::stdin().read_line(&mut input).unwrap_or_default();
            let input = input.trim().to_lowercase();
            delete_content = input == "y" || input == "yes";
        }
    }

    // Scrub repo.yml.
    let repo_yml = lex_dir.join("repo.yml");
    if let Err(e) = remove_optional_kit(&repo_yml, &canonical_spec) {
        return Err(Failure::new(format!("Failed to update repo.yml: {}", e)));
    }

    // Delete the kit install dir.
    if let Err(e) = remove_kit_install_dir(&canonical_spec) {
        eprintln!("Warning: failed to delete .lex/kit/{}/{}/: {}", org, repo, e);
    }

    // Delete content folder if confirmed.
    if delete_content {
        if let Some(cd) = content_dir {
            if let Err(e) = fs::remove_dir_all(&cd) {
                eprintln!("Warning: failed to delete content folder '{}': {}",
                    cd.strip_prefix(&root).unwrap_or(&cd).display(), e);
            } else {
                println!("Deleted content folder '{}/'.", folder_base.as_deref().unwrap_or("?"));
            }
        }
    } else if content_exists {
        println!("Content folder '{}/' kept on disk (you said no).", folder_base.as_deref().unwrap_or("?"));
    }

    // Delete the kit's ontology folder, then rebuild what was derived with
    // it in view: another kit's shapes can carry properties this kit
    // declared on a shared parent class, and the ontology graph holds its
    // vocabulary. repo.yml no longer lists the kit, so nothing reads the
    // folder either way (#17); this keeps the disk honest.
    let ont_dir = lex_dir.join("ontology").join(resolve_kit_spec(&canonical_spec).2);
    if ont_dir.is_dir()
        && let Err(e) = fs::remove_dir_all(&ont_dir) {
            eprintln!("Warning: failed to delete {}: {}", ont_dir.strip_prefix(&root).unwrap_or(&ont_dir).display(), e);
        }
    regenerate_installed_kits(&root, None)?;
    harness::run_substrate_setup(&root, None)?;

    println!("Kit '{}' removed.", canonical_spec);
    git_lex::context::refresh(&root);
    Ok(())
}

#[cfg(test)]
mod replace_dir_tests {
    use super::{beside, replace_dir};
    use std::fs;

    #[test]
    fn the_new_folder_takes_the_place_of_the_old_and_nothing_is_left_beside_it() {
        let base = std::env::temp_dir().join(format!("glx-replace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let kit = base.join("acme").join("my.kit");
        fs::create_dir_all(&kit).unwrap();
        fs::write(kit.join("old.txt"), "old").unwrap();
        let fetched = beside(&kit, "fetching");
        assert_eq!(fetched, base.join("acme").join(".my.kit.fetching"));
        fs::create_dir_all(&fetched).unwrap();
        fs::write(fetched.join("new.txt"), "new").unwrap();

        assert!(replace_dir(&fetched, &kit).unwrap());
        assert!(kit.join("new.txt").is_file() && !kit.join("old.txt").exists());
        let left: Vec<_> = fs::read_dir(base.join("acme")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("my.kit")]);

        // With nothing to put there, what is there stays.
        assert!(!replace_dir(&beside(&kit, "fetching"), &kit).unwrap());
        assert!(kit.join("new.txt").is_file());
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod residue_receipt_tests {
    use super::tree_has_symlink;
    use std::fs;

    /// PIN (residue receipt): the symlink guard.
    /// A plain tree is mentionable; a tree that IS or CONTAINS a symlink
    /// is never mentioned — live symlinked infrastructure must not be
    /// described as residue.
    #[test]
    fn symlink_anywhere_in_tree_silences_the_receipt() {
        let base = std::env::temp_dir().join(format!(
            "git-lex-residue-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let plain = base.join("Plain");
        fs::create_dir_all(plain.join("sub")).unwrap();
        fs::write(plain.join("__Plain.md"), "x").unwrap();
        fs::write(plain.join("sub").join("note.md"), "x").unwrap();
        assert!(!tree_has_symlink(&plain), "plain tree must be mentionable");

        #[cfg(unix)]
        {
            let linked = base.join("Linked");
            fs::create_dir_all(&linked).unwrap();
            std::os::unix::fs::symlink(&plain, linked.join("pkg")).unwrap();
            assert!(
                tree_has_symlink(&linked),
                "a symlink ANYWHERE beneath silences the receipt"
            );
            // The dir itself being a symlink silences it too.
            let alias = base.join("Alias");
            std::os::unix::fs::symlink(&plain, &alias).unwrap();
            assert!(tree_has_symlink(&alias));
        }

        // Nonexistent/unreadable = doubt = silence.
        assert!(tree_has_symlink(&base.join("NoSuch")));

        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod engine_gitignore_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;


    // ---- ensure_engine_gitignore: the .pool/.copia/.weave runtime-dir push ----

    fn tmp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gitlex-engine-ignore-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The exact entry lines of the managed block (contains() can't tell
    /// `.ravel/` from `.ravel/_ignore/` — line identity can).
    fn block_lines(got: &str) -> Vec<&str> {
        let start = got.find(ENGINE_GITIGNORE_BEGIN).expect("block begin");
        let end = got.find(ENGINE_GITIGNORE_END).expect("block end");
        got[start..end].lines().skip(1).collect()
    }

    #[test]
    fn engine_gitignore_appends_to_existing_blocklist() {
        let dir = tmp_repo("append");
        fs::write(dir.join(".gitignore"), ".lex/oxigraph/\ncustom/\n").unwrap();
        ensure_engine_gitignore(&dir);
        let got = fs::read_to_string(dir.join(".gitignore")).unwrap();
        // Original lines preserved.
        assert!(got.contains(".lex/oxigraph/"), "must keep existing entries");
        assert!(got.contains("custom/"));
        // Entries added under the sentinel. A layout with no engine dirs on
        // disk has no legacy paths anywhere, so flip-gated engines emit in
        // pocket form; .pool/ and .copia/ stay whole-dir (never flip / owner
        // unconfirmed); .lex/_ignore/ is unconditional.
        let lines = block_lines(&got);
        assert_eq!(
            lines,
            vec!["_ignore/", ".lex/_ignore/", ".pool/", ".copia/", ".horae/", ".ravel/_ignore/", ".pan/_ignore/", ".punctum/_ignore/"]
        );
        // .weave/ is not an engine dir — a re-emitted block must NOT
        // reintroduce it.
        assert!(!got.contains(".weave/"));
        assert!(got.contains(ENGINE_GITIGNORE_END));
        fs::remove_dir_all(&dir).ok();
    }

    // ---- pocket-law layout gate: both shapes pinned ----

    #[test]
    fn legacy_engine_layout_keeps_whole_dir_entry() {
        let dir = tmp_repo("legacy-holds");
        // One known legacy path still outside the pocket → the flip must NOT
        // happen, or transcripts (which can exceed GitHub's file size cap)
        // become committable one save before the migration runs.
        fs::create_dir_all(dir.join(".ravel").join("transcripts")).unwrap();
        ensure_engine_gitignore(&dir);
        let got = fs::read_to_string(dir.join(".gitignore")).unwrap();
        let lines = block_lines(&got);
        assert!(lines.contains(&".ravel/"), "whole-dir entry retained: {lines:?}");
        assert!(!lines.contains(&".ravel/_ignore/"), "must not flip early: {lines:?}");
        // The other flip-gated engine is unaffected by ravel's layout.
        assert!(lines.contains(&".pan/_ignore/"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn migrated_engine_layout_flips_to_pocket_entry() {
        let dir = tmp_repo("pocket-flips");
        // Data moved into the pocket, nothing legacy outside it → narrow
        // entry, so .ravel/config/ etc. become committable per the law.
        fs::create_dir_all(dir.join(".ravel").join("_ignore").join("oxigraph")).unwrap();
        fs::create_dir_all(dir.join(".ravel").join("config")).unwrap();
        ensure_engine_gitignore(&dir);
        let got = fs::read_to_string(dir.join(".gitignore")).unwrap();
        let lines = block_lines(&got);
        assert!(lines.contains(&".ravel/_ignore/"), "narrow entry expected: {lines:?}");
        assert!(!lines.contains(&".ravel/"), "whole-dir entry must be gone: {lines:?}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pool_never_flips_even_with_pocket_layout() {
        let dir = tmp_repo("pool-never");
        // Even a pocket-shaped .pool/ stays whole-dir ignored (per goodlux):
        // untouched until the Pool conversion.
        fs::create_dir_all(dir.join(".pool").join("_ignore")).unwrap();
        ensure_engine_gitignore(&dir);
        let got = fs::read_to_string(dir.join(".gitignore")).unwrap();
        let lines = block_lines(&got);
        assert!(lines.contains(&".pool/"), "{lines:?}");
        assert!(!lines.contains(&".pool/_ignore/"), "{lines:?}");
        // Same for .copia/ until its owner confirms a legacy list.
        assert!(lines.contains(&".copia/"), "{lines:?}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn engine_migration_converges_block_on_rerun() {
        let dir = tmp_repo("converge");
        // Before: legacy layout → whole-dir. After the engine moves its data
        // into the pocket, the SAME call converges the entry — the engine's
        // migration is the trigger, no flag day.
        let legacy = dir.join(".ravel").join("oxigraph");
        fs::create_dir_all(&legacy).unwrap();
        ensure_engine_gitignore(&dir);
        let before = block_lines(&fs::read_to_string(dir.join(".gitignore")).unwrap())
            .contains(&".ravel/");
        assert!(before);
        fs::remove_dir_all(&legacy).unwrap();
        fs::create_dir_all(dir.join(".ravel").join("_ignore").join("oxigraph")).unwrap();
        ensure_engine_gitignore(&dir);
        let got = fs::read_to_string(dir.join(".gitignore")).unwrap();
        let lines = block_lines(&got);
        assert!(lines.contains(&".ravel/_ignore/"), "{lines:?}");
        assert!(!lines.contains(&".ravel/"), "{lines:?}");
        assert_eq!(got.matches(ENGINE_GITIGNORE_BEGIN).count(), 1);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn engine_gitignore_is_idempotent() {
        let dir = tmp_repo("idempotent");
        fs::write(dir.join(".gitignore"), ".lex/oxigraph/\n").unwrap();
        ensure_engine_gitignore(&dir);
        let once = fs::read_to_string(dir.join(".gitignore")).unwrap();
        ensure_engine_gitignore(&dir);
        ensure_engine_gitignore(&dir);
        let thrice = fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert_eq!(once, thrice, "re-running must not duplicate the block");
        // Exactly one sentinel pair.
        assert_eq!(thrice.matches(ENGINE_GITIGNORE_BEGIN).count(), 1);
        assert_eq!(thrice.matches(ENGINE_GITIGNORE_END).count(), 1);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn engine_gitignore_replaces_block_in_place_on_dir_change() {
        let dir = tmp_repo("replace");
        // Simulate an OLD managed block missing a future dir (e.g. only .pool/).
        let old = format!(
            "keepme/\n\n{}\n.pool/\n{}\ntail/\n",
            ENGINE_GITIGNORE_BEGIN, ENGINE_GITIGNORE_END
        );
        fs::write(dir.join(".gitignore"), &old).unwrap();
        ensure_engine_gitignore(&dir);
        let got = fs::read_to_string(dir.join(".gitignore")).unwrap();
        // The block is rewritten in place (still one pair), now with all
        // entries, and the surrounding non-managed lines are untouched.
        assert_eq!(got.matches(ENGINE_GITIGNORE_BEGIN).count(), 1);
        let lines = block_lines(&got);
        assert_eq!(
            lines,
            vec!["_ignore/", ".lex/_ignore/", ".pool/", ".copia/", ".horae/", ".ravel/_ignore/", ".pan/_ignore/", ".punctum/_ignore/"]
        );
        assert!(!got.contains(".weave/"), "retired entry must be dropped on rewrite");
        assert!(got.contains("keepme/"), "content before the block is preserved");
        assert!(got.contains("tail/"), "content after the block is preserved");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn engine_gitignore_creates_file_when_absent() {
        let dir = tmp_repo("create");
        // No .gitignore at all.
        ensure_engine_gitignore(&dir);
        let got = fs::read_to_string(dir.join(".gitignore")).unwrap();
        let lines = block_lines(&got);
        assert_eq!(
            lines,
            vec!["_ignore/", ".lex/_ignore/", ".pool/", ".copia/", ".horae/", ".ravel/_ignore/", ".pan/_ignore/", ".punctum/_ignore/"]
        );
        assert!(!got.contains(".weave/"));
        assert_eq!(got.matches(ENGINE_GITIGNORE_BEGIN).count(), 1);
        fs::remove_dir_all(&dir).ok();
    }

    // ---- folder_is_scaffold_only: the retired-folder reap gate ----

    #[test]
    fn scaffold_only_folder_is_reapable() {
        let dir = tmp_repo("reap-scaffold");
        let task = dir.join("Task");
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("__Task.md"), "---\n---\n").unwrap();
        fs::write(task.join(".gitkeep"), "").unwrap();
        assert!(folder_is_scaffold_only(&task, "Task"));
        // Empty folder (no template, no .gitkeep) is also reapable.
        let empty = dir.join("Mantra");
        fs::create_dir_all(&empty).unwrap();
        assert!(folder_is_scaffold_only(&empty, "Mantra"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn folder_with_content_is_never_reapable() {
        let dir = tmp_repo("reap-content");
        let tex = dir.join("Texture");
        fs::create_dir_all(&tex).unwrap();
        fs::write(tex.join("__Texture.md"), "---\n---\n").unwrap();
        fs::write(tex.join("self.md"), "agent content").unwrap();
        assert!(!folder_is_scaffold_only(&tex, "Texture"));
        // A foreign template (another class's __X.md) also blocks the reap.
        let odd = dir.join("Habit");
        fs::create_dir_all(&odd).unwrap();
        fs::write(odd.join("__Task.md"), "---\n---\n").unwrap();
        assert!(!folder_is_scaffold_only(&odd, "Habit"));
        // A subdirectory blocks the reap.
        let sub = dir.join("Dream");
        fs::create_dir_all(sub.join("archive")).unwrap();
        assert!(!folder_is_scaffold_only(&sub, "Dream"));
        // A missing folder is not reapable (nothing to do).
        assert!(!folder_is_scaffold_only(&dir.join("Nope"), "Nope"));
        fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod update_scope_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmp_repo(tag: &str, repo_yml: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gitlex-update-scope-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(git_lex::layout::lex_dir(&dir)).unwrap();
        fs::write(git_lex::layout::repo_yml(&dir), repo_yml).unwrap();
        dir
    }

    const THREE_KITS: &str = "kit: repolex-ai/git-lex-kit-soul\n\
                              optional_kits:\n  - repolex-ai/git-lex-kit-copia\n";

    /// #102, stated as a test: an argument narrows the FETCH scope and must
    /// leave the REBUILD scope alone.
    ///
    /// The rebuild scope is what regenerates SHACL shapes, and
    /// converge_ontology_mirror deletes every kit's shapes on every run —
    /// so a kit missing from this list ends up with NO shapes, which silently
    /// untypes its literals. A narrowed rebuild on `kit-update copia` would
    /// leave the soul kit in exactly that state.
    #[test]
    fn an_argument_narrows_the_fetch_but_never_the_rebuild() {
        let root = tmp_repo("narrow", THREE_KITS);

        let rebuild = collect_kits_for_update(&root, None).unwrap();
        assert!(rebuild.len() >= 3, "expected base+soul+copia, got {:?}", rebuild);

        // Naming a kit refreshes every installed kit, so the kits stay in
        // step with the base kit they all build on...
        let fetch = collect_kits_for_update(&root, Some("repolex-ai/git-lex-kit-copia")).unwrap();
        assert_eq!(fetch, rebuild, "naming one kit refreshes them all");
        // ...and a kit that is not installed is still refused.
        assert!(collect_kits_for_update(&root, Some("repolex-ai/git-lex-kit-nope")).is_err());

        // ...and the rebuild scope, taken the way cmd_kit_update takes it,
        // is unchanged and still covers every installed kit.
        let rebuild_again = collect_kits_for_update(&root, None).unwrap();
        assert_eq!(rebuild, rebuild_again);
        for kit in &rebuild {
            assert!(
                rebuild_again.contains(kit),
                "{} dropped out of the rebuild scope — its shapes would be deleted \
                 by the ontology mirror and never regenerated",
                kit
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Base is always in the rebuild scope, even when the argument names a
    /// different kit — base ships git-lex's own vocabulary, so losing its
    /// shapes untypes File/fm facts in every repo.
    #[test]
    fn base_kit_is_always_rebuilt() {
        let root = tmp_repo("base", THREE_KITS);
        let rebuild = collect_kits_for_update(&root, None).unwrap();
        assert!(
            rebuild.iter().any(|k| k == git_lex::BASE_KIT),
            "base kit missing from rebuild scope: {:?}",
            rebuild
        );
        let _ = fs::remove_dir_all(&root);
    }
}

