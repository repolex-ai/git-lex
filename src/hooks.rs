//! Git hook management.
//!
//! git-lex needs to run extraction + validation before every commit. Rather
//! than exposing `extract` and `validate` as CLI commands that agents misuse,
//! we install a managed section in the git pre-commit hook.
//!
//! Respects `core.hooksPath` (used by husky, lefthook, etc.) — if set, we
//! write into that directory instead of `.git/hooks/`.
//!
//! NOTE: this module is POSIX-only. The managed hook is a `#!/bin/sh` script
//! and the executable bit is set via unix PermissionsExt under `#[cfg(unix)]`
//! (no Windows branch), so the commit-time extract+validate gate does not
//! install on Windows. Documented as a platform limitation (macOS/Linux);
//! a Windows hook path would be additive if ever needed.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use git_lex::find_git_root;

const MARKER_START: &str = "# --- git-lex managed (do not edit this section) ---";
const MARKER_END: &str = "# --- end git-lex managed ---";

// The pre-commit hook runs from the user's shell environment, not from
// Claude Code's plugin-augmented PATH. So we can't assume `git-lex` is on
// PATH — judges and other users may have only the bundled binary from the
// subtext plugin installed. The hook resolves git-lex in this order:
//
//   1. `$PATH` — for users with a system install (cargo, brew, etc.)
//   2. Newest `~/.claude/plugins/cache/repolex/subtext/*/bin/git-lex`
//      symlink — populated by the plugin's host-binaries setup on MCP start
//   3. Newest `~/.claude/plugins/cache/repolex/subtext/*/bin/.platforms/*/git-lex`
//      direct — covers the case where the symlink hasn't been created yet
//      because no Claude Code session has booted the plugin in this version
//      directory
//
// On miss: print a clear install-path message and fail the commit.
const MANAGED_SECTION: &str = "\
# --- git-lex managed (do not edit this section) ---
_glx=\"\"
if command -v git-lex >/dev/null 2>&1; then
    _glx=git-lex
else
    for d in \"$HOME\"/.claude/plugins/cache/repolex/subtext/*/bin; do
        if [ -x \"$d/git-lex\" ]; then _glx=\"$d/git-lex\"; fi
    done
    if [ -z \"$_glx\" ]; then
        for d in \"$HOME\"/.claude/plugins/cache/repolex/subtext/*/bin/.platforms/*; do
            if [ -x \"$d/git-lex\" ]; then _glx=\"$d/git-lex\"; fi
        done
    fi
fi
if [ -z \"$_glx\" ]; then
    echo \"git-lex not found on PATH or in ~/.claude/plugins/cache/repolex/subtext/*/bin/.\" >&2
    echo \"Install the subtext plugin (claude code: /plugin install subtext@repolex) or build from source.\" >&2
    exit 1
fi
\"$_glx\" hook pre-commit || exit 1
# --- end git-lex managed ---";

/// Ask Git for the effective hook directory (including linked worktrees,
/// separate git dirs and core.hooksPath). Pre-commit runs at the worktree
/// root, so resolve relative paths there, never at the caller's nested cwd.
/// Do not fall back to a guessed path when discovery fails.
fn hooks_dir() -> std::io::Result<PathBuf> {
    let root = find_git_root()
        .ok_or_else(|| std::io::Error::other("could not locate git worktree root"))?;
    let output = Command::new("git")
        .current_dir(&root)
        .args(["rev-parse", "--git-path", "hooks"])
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "git rev-parse --git-path hooks failed: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        )));
    }
    // Git emits one unquoted path followed by LF. Preserve legitimate spaces;
    // reject ambiguous/control-containing output instead of trimming it into
    // a different (potentially unguarded) directory.
    let path = std::str::from_utf8(&output.stdout)
        .map_err(|_| std::io::Error::other("git returned a non-UTF-8 hooks path"))?;
    let path = path.strip_suffix('\n').unwrap_or(path);
    if path.is_empty() || path.chars().any(char::is_control) {
        return Err(std::io::Error::other(
            "git returned an empty or malformed hooks path",
        ));
    }
    let path = PathBuf::from(path);
    Ok(if path.is_absolute() {
        path
    } else {
        root.join(path)
    })
}

/// Install or update the git-lex managed section in the pre-commit hook.
/// Preserves any existing user content in the file.
///
/// Returns Err when the hook could not be installed — the hook IS the
/// extract+validate enforcement gate, so a swallowed failure here means
/// every later commit silently skips extraction and SHACL validation.
/// Callers must surface the error instead of printing success.
/// Hook lines written by pre-marker-era git-lex (before the managed
/// section existed). Scrubbed on install so upgrading an old repo REPLACES
/// them — otherwise the broken legacy lines (`git-lex extract` /
/// `git-lex validate` are no longer subcommands) would keep failing every
/// commit above a perfectly good managed section.
const LEGACY_HOOK_LINES: &[&str] = &[
    "git-lex extract",
    "git lex extract",
    "git add .lex/extract/ 2>/dev/null",
    "git add .lex/extract/",
    "git-lex validate || exit 1",
    "git lex validate || exit 1",
];

/// Remove exact legacy git-lex lines from a hook script, preserving
/// everything else (a user's own hook content is never touched).
fn scrub_legacy_lines(content: &str) -> String {
    content
        .lines()
        .filter(|l| !LEGACY_HOOK_LINES.contains(&l.trim()))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// Converge the pre-commit hook before a save, healing the clone gap:
/// `git clone` does not copy `.git/hooks`, so every fresh clone of a
/// git-lex repo silently lost ALL save gates — cleanup, extraction,
/// validation, identity — and `save` committed ungated without a word.
/// (Found 2026-08-14: two independent lifecycle measurements ran in
/// hookless clones and reported the machinery broken; the machinery was
/// fine, the hook was absent.) Same law as the man page: a derived
/// artifact the binary can regenerate is converged, not assumed.
///
/// Returns Ok(true) if the hook file changed (caller narrates), Ok(false)
/// if it was already current. An error means the hook CANNOT be converged
/// (e.g. a damaged managed section) — the caller must refuse to save,
/// because a save without the hook is a save without gates.
pub(crate) fn converge_hook() -> std::io::Result<bool> {
    let dir = hooks_dir()?;
    let hook_path = dir.join("pre-commit");
    let before = fs::read_to_string(&hook_path).unwrap_or_default();
    install_hook_at(&dir)?;
    let after = fs::read_to_string(&hook_path)?;
    Ok(before != after)
}

/// Is git-lex's section in this repo's pre-commit hook, whole and once?
/// The same exact-line test `install_hook` uses, so the two never disagree.
pub(crate) fn hook_installed() -> bool {
    let Ok(dir) = hooks_dir() else { return false };
    let text = fs::read_to_string(dir.join("pre-commit")).unwrap_or_default();
    let starts = text.lines().filter(|l| l.trim() == MARKER_START).count();
    let ends = text.lines().filter(|l| l.trim() == MARKER_END).count();
    starts == 1 && ends == 1
}

pub(crate) fn install_hook() -> std::io::Result<()> {
    install_hook_at(&hooks_dir()?)
}

fn install_hook_at(dir: &std::path::Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;

    let hook_path = dir.join("pre-commit");
    let existing = fs::read_to_string(&hook_path).unwrap_or_default();

    // Markers are detected as EXACT lines, never substrings: a commented-out
    // marker ('## --- git-lex managed …') must not count as "section
    // present" — that combination made install report success while
    // installing nothing, silently disabling the extract+validate gate
    // (adversarial finding 2b).
    let starts = existing
        .lines()
        .filter(|l| l.trim() == MARKER_START)
        .count();
    let ends = existing.lines().filter(|l| l.trim() == MARKER_END).count();
    if starts != ends || starts > 1 {
        // Mangled managed section (deleted marker line, merge damage,
        // duplicated section). Rewriting through it risks destroying user
        // hook content (finding 2a) — refuse loudly instead.
        return Err(std::io::Error::other(format!(
            "pre-commit hook at {} has a damaged git-lex managed section \
             ({starts} start marker(s), {ends} end marker(s)); fix or delete \
             the hook file and re-run",
            hook_path.display()
        )));
    }

    let new_content = if existing.is_empty() {
        // No existing hook — create fresh
        format!("#!/bin/sh\n{}\n", MANAGED_SECTION)
    } else if starts == 1 {
        // Already has our section — replace it
        replace_managed_section(&existing, MANAGED_SECTION)
    } else {
        // Existing hook without our section: scrub any pre-marker-era
        // git-lex lines, then append the managed section.
        let scrubbed = scrub_legacy_lines(&existing);
        let rest = scrubbed.trim();
        if rest.is_empty() || rest == "#!/bin/sh" || rest == "#!/bin/bash" {
            // The old hook was entirely ours — start fresh.
            format!("#!/bin/sh\n{}\n", MANAGED_SECTION)
        } else {
            let mut content = scrubbed;
            if !content.ends_with('\n') {
                content.push('\n');
            }
            content.push('\n');
            content.push_str(MANAGED_SECTION);
            content.push('\n');
            content
        }
    };

    fs::write(&hook_path, &new_content)?;

    // Ensure executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(&hook_path)?;
        let mut perms = meta.permissions();
        perms.set_mode(perms.mode() | 0o111);
        fs::set_permissions(&hook_path, perms)?;
    }
    Ok(())
}

/// Remove the git-lex managed section from the pre-commit hook.
/// If the file only contained our section (plus shebang), removes the file entirely.
/// Returns true when a git-lex section was found and removed.
pub(crate) fn remove_hook() -> bool {
    let dir = match hooks_dir() {
        Ok(d) => d,
        Err(_) => return false,
    };

    let hook_path = dir.join("pre-commit");
    let existing = match fs::read_to_string(&hook_path) {
        Ok(s) => s,
        Err(_) => return false,
    };

    if !existing.contains(MARKER_START) {
        return false; // nothing to remove
    }

    let cleaned = replace_managed_section(&existing, "");
    let trimmed = cleaned.trim();

    // If only the shebang remains, remove the file entirely. Failures are
    // LOUD with the manual cure (review #55): remove_hook's caller is
    // `git lex nuke`, which ends with "git-lex is no longer active in this
    // repo" — a surviving managed section keeps invoking `git-lex hook
    // pre-commit` against the nuked repo and breaks every future commit
    // with no hint at nuke time.
    let result = if trimmed.is_empty() || trimmed == "#!/bin/sh" || trimmed == "#!/bin/bash" {
        fs::remove_file(&hook_path)
    } else {
        fs::write(&hook_path, &cleaned)
    };
    if let Err(e) = result {
        eprintln!(
            "warning: could not remove the git-lex section from {} ({e}) — the \
             pre-commit hook will KEEP calling git-lex and block commits. Delete \
             .git/hooks/pre-commit (or its git-lex section) by hand.",
            hook_path.display()
        );
        return false;
    }
    true
}

/// Replace the managed section between markers with new content.
/// If replacement is empty, removes the section entirely.
fn replace_managed_section(content: &str, replacement: &str) -> String {
    let mut result = String::new();
    let mut in_section = false;

    for line in content.lines() {
        if line.trim() == MARKER_START {
            in_section = true;
            if !replacement.is_empty() {
                result.push_str(replacement);
                result.push('\n');
            }
            continue;
        }
        if line.trim() == MARKER_END {
            in_section = false;
            continue;
        }
        if !in_section {
            result.push_str(line);
            result.push('\n');
        }
    }

    result
}

#[cfg(test)]
mod hook_convergence_tests {
    use super::*;

    /// The exact pre-marker-era hook found live in W4R3Z's repo on
    /// 2026-07-28 — the shape that broke every save after the binary
    /// upgrade removed the extract/validate subcommands.
    const ANCIENT_HOOK: &str = "#!/bin/sh\n\
        git-lex extract\n\
        git add .lex/extract/ 2>/dev/null\n\
        git-lex validate || exit 1\n";

    #[test]
    fn ancient_hook_lines_are_scrubbed_entirely() {
        let scrubbed = scrub_legacy_lines(ANCIENT_HOOK);
        assert!(!scrubbed.contains("git-lex extract"));
        assert!(!scrubbed.contains("git-lex validate"));
        assert!(!scrubbed.contains("git add .lex/extract/"));
        assert_eq!(scrubbed.trim(), "#!/bin/sh");
    }

    #[test]
    fn user_content_survives_the_scrub() {
        let mixed = "#!/bin/sh\nmy-own-linter --check\ngit-lex extract\n";
        let scrubbed = scrub_legacy_lines(mixed);
        assert!(scrubbed.contains("my-own-linter --check"));
        assert!(!scrubbed.contains("git-lex extract"));
    }

    #[test]
    fn managed_section_replacement_is_idempotent() {
        let once = format!("#!/bin/sh\n{}\n", MANAGED_SECTION);
        let twice = replace_managed_section(&once, MANAGED_SECTION);
        assert_eq!(once.trim(), twice.trim());
    }
}

#[cfg(test)]
mod hook_marker_damage_tests {
    use super::*;

    #[test]
    fn commented_out_marker_is_not_a_section() {
        // Substring detection used to see this as "section present" and
        // install nothing while reporting success (finding 2b). Exact-line
        // counting sees zero real markers → the append path runs instead.
        let hook = format!(
            "#!/bin/sh\n## {}\nmy-linter\n## {}\n",
            MARKER_START, MARKER_END
        );
        let starts = hook.lines().filter(|l| l.trim() == MARKER_START).count();
        assert_eq!(starts, 0);
    }

    #[test]
    fn replace_preserves_user_content_when_markers_are_intact() {
        let hook = format!(
            "#!/bin/sh\nuser-before\n{}\nold body\n{}\nuser-after\n",
            MARKER_START, MARKER_END
        );
        let out = replace_managed_section(&hook, MANAGED_SECTION);
        assert!(out.contains("user-before"));
        assert!(out.contains("user-after"));
        assert!(!out.contains("old body"));
    }
}
