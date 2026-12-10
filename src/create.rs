//! `git lex list` + `git lex create` — doctype discovery and document
//! scaffolding. Extracted from main.rs (#39, task #92).

use std::fs;
use git_lex::{Failure, Outcome};
use git_lex::{find_git_root, resolve_kit_spec};
use git_lex::git::resource_uri;
use git_lex::ontology::{self, get_kit_types};
use git_lex::kit::kit_config_str;

// ─── git lex list ──────────────────────────────────────────────

/// Walk every installed SHACL shape file (.lex/ontology/*/*-shapes.ttl)
/// and emit the class list, grouped by prefix.
pub(crate) fn cmd_list(json: bool) {
    let classes = ontology::all_classes();

    if json {
        let arr: Vec<serde_json::Value> = classes.iter().map(|(prefix, name, ns)| {
            serde_json::json!({
                "prefix": prefix,
                "class": name,
                "namespace": ns,
                "uri": format!("{}{}", ns, name),
            })
        }).collect();
        println!("{}", serde_json::to_string(&arr).unwrap());
        return;
    }

    if classes.is_empty() {
        println!("No classes found. Install a kit with `git lex init --kit <name>`.");
        return;
    }

    // Group by prefix for readability.
    let mut by_prefix: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for (prefix, name, _ns) in classes {
        by_prefix.entry(prefix).or_default().push(name);
    }

    for (prefix, mut names) in by_prefix {
        names.sort();
        println!("{} ({} classes):", prefix, names.len());
        for n in names {
            println!("  {}:{}", prefix, n);
        }
    }
}

// ─── git lex create ─────────────────────────────────────────────

/// Resolve a doctype string to the kit + class it belongs to, across
/// the union of base + domain + every installed optional kit.
///
/// Accepts two input shapes:
///   - bare name: `place` or `Place` (case-insensitive). Resolves if exactly
///     one kit declares this type. Errors with disambiguation hint if more
///     than one does.
///   - kit-prefixed: `innerworld/place` (also case-insensitive on the class
///     part; kit-short must match exactly). Resolves directly to that kit's
///     class, no collision check.
///
/// Returns (kit_spec, class_name, properties, all_valid_types_for_error).
/// On success, `all_valid_types_for_error` is empty. On no-match, callers
/// use it to build a helpful error message.
fn resolve_doctype_across_kits(
    doctype: &str,
    root: &std::path::Path,
) -> Result<(String, String, Vec<(String, String, bool, String)>), DoctypeError> {
    // Build the full installed-kit list, same order as kit-update: base,
    // domain, then optionals (alphabetical).
    let installed = git_lex::installed_kit_specs(root);

    // Detect kit-prefixed form: `innerworld/place` or `copia.place`. The kit-short is the
    // last segment of the kit spec (innerworld in repolex-ai/git-lex-kit-innerworld).
    let (kit_filter, class_part) = match doctype.split_once('/').or_else(|| doctype.split_once('.')) {
        Some((k, c)) => (Some(k.to_lowercase()), c.to_string()),
        None => (None, doctype.to_string()),
    };
    let class_lower = class_part.to_lowercase();

    // Collect all (kit_spec, class_name, properties) tuples matching the
    // class-name across kits (filtered by kit-short if prefixed form).
    let mut matches: Vec<(String, String, Vec<(String, String, bool, String)>)> = Vec::new();
    let mut all_choices: Vec<(String, String)> = Vec::new(); // (kit_short, class_name)
    for spec in &installed {
        let (_, _, short) = resolve_kit_spec(spec);
        if let Some(ref want_short) = kit_filter
            && short.to_lowercase() != *want_short { continue; }
        for (name, props) in get_kit_types(spec) {
            all_choices.push((short.clone(), name.clone()));
            if name.to_lowercase() == class_lower {
                matches.push((spec.clone(), name, props));
            }
        }
    }

    match matches.len() {
        0 => Err(DoctypeError::Unknown {
            requested: doctype.to_string(),
            kit_filter: kit_filter.clone(),
            choices: all_choices,
        }),
        1 => {
            let (spec, name, props) = matches.into_iter().next().unwrap();
            Ok((spec, name, props))
        }
        _ => {
            // Ambiguous: same class name in multiple kits. Build the
            // disambiguator hint.
            let hints: Vec<String> = matches.iter()
                .map(|(spec, name, _)| {
                    let (_, _, short) = resolve_kit_spec(spec);
                    format!("`{}/{}` (or `{}.{}`)", short, name.to_lowercase(), short, name.to_lowercase())
                })
                .collect();
            Err(DoctypeError::Ambiguous {
                requested: doctype.to_string(),
                hints,
            })
        }
    }
}

enum DoctypeError {
    Unknown {
        requested: String,
        kit_filter: Option<String>,
        choices: Vec<(String, String)>, // (kit_short, class_name)
    },
    Ambiguous {
        requested: String,
        hints: Vec<String>,
    },
}

pub(crate) fn cmd_create(
    doctype: Option<&str>,
    instance_id: Option<&str>,
    list: bool,
    json: bool,
) -> Outcome {
    if list || doctype.is_none() {
        cmd_list(json);
        return Ok(());
    }
    let doctype = doctype.unwrap();
    // Emit an error in the right format, then exit. Used for all failure
    // paths so --json consumers don't have to parse human text.
    let fail = |code: &str, msg: String| -> Failure {
        if json {
            let out = serde_json::json!({"ok": false, "error": code, "message": msg});
            Failure::new(serde_json::to_string(&out).unwrap())
        } else {
            Failure::new(msg)
        }
    };

    // Not require_git_root()? here: cmd_create's failure paths are all
    // JSON-aware via `fail` (--json consumers get structured errors), but
    // the message text matches require_git_root's canonical wording.
    let root = match find_git_root() {
        Some(r) => r,
        None => return Err(fail("not-a-repo", "fatal: not a git repository (run this inside a repo)".to_string())),
    };

    // Resolve the doctype across base + domain + all installed optional kits.
    // `kit` is the kit-spec that owns the resolved class — used to find the
    // folder_base for placing the new file.
    let (kit, class_name, properties) = match resolve_doctype_across_kits(doctype, &root) {
        Ok(t) => t,
        Err(DoctypeError::Unknown { requested, kit_filter, choices }) => {
            // Group choices by kit so the error is scannable.
            use std::collections::BTreeMap;
            let mut by_kit: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (k, c) in &choices {
                by_kit.entry(k.clone()).or_default().push(c.clone());
            }
            let kit_lines: Vec<String> = by_kit.iter()
                .map(|(k, types)| format!("  {}: {}", k, types.join(", ")))
                .collect();
            let prefix_hint = match kit_filter {
                Some(ref k) => format!("Unknown document type '{}' in kit '{}'.", requested, k),
                None => format!("Unknown document type '{}'.", requested),
            };
            return Err(fail("unknown-doctype", format!("{} Valid types:\n{}", prefix_hint, kit_lines.join("\n"))));
        }
        Err(DoctypeError::Ambiguous { requested, hints }) => {
            return Err(fail(
                "ambiguous-doctype",
                format!(
                    "Document type '{}' is defined in multiple kits. Use one of: {}",
                    requested,
                    hints.join(", ")
                ),
            ));
        }
    };

    // Generate filename from instance ID (becomes both filename and classId
    // value). TODO(w4r3z, Day 38) RESOLVED (selkie's incident, 2026-08-10,
    // was its predicted consequence): the default survives but is no longer
    // silent — a defaulted id is the FIRST line of output, teaching the id
    // argument exists — and the exists-collision goes through `fail` (exit 1),
    // so two id-less creates can no longer fight quietly over one file.
    let id_str = instance_id.unwrap_or("untitled");
    // The slug is the id: it names the file and fills the frontmatter, so
    // the two always agree and the address stays valid inside `<...>`.
    let slug = slug_of(id_str);
    if slug.is_empty() {
        return Err(fail("bad-id", format!(
            "The id \"{}\" has no letters or digits, so it makes no filename. \
             Give an id with at least one letter or digit. Nothing was created.",
            id_str
        )));
    }

    let folder_base = kit_config_str(&kit, "folder base");
    let type_dir = if let Some(ref base) = folder_base {
        root.join(base).join(&class_name)
    } else {
        root.join(&class_name)
    };
    fs::create_dir_all(&type_dir).ok();

    let filename = format!("{}.md", slug);
    let filepath = type_dir.join(&filename);
    let display_path = if let Some(ref base) = folder_base {
        format!("{}/{}/{}", base, class_name, filename)
    } else {
        format!("{}/{}", class_name, filename)
    };

    if filepath.exists() {
        return Err(fail("exists", format!(
            "File already exists: {} — pick a different id, or edit the \
             existing file (create never overwrites). Nothing was created.",
            display_path
        )));
    }

    // Auto-generate agent email for Agent type
    let agent_email = format!("{}@lex.local", slug);

    // Build frontmatter — flat dot notation: kit.class.property using the
    // short kit name, not the full org/repo spec.
    let (_, _, short) = resolve_kit_spec(&kit);
    let mut fm = String::new();
    fm.push_str("---\n");

    // The list form, stated once at the top (#101). `create` builds its own
    // frontmatter rather than copying __ClassName.md, so the worked example
    // that lands in the template never reaches the document an agent
    // actually authors in — this is the same fact at the second surface.
    fm.push_str(git_lex::multivalue_teaching_line());

    // The classId property name (convention-as-law: lowerFirst(Class) + "Id").
    // Used for auto-fill below AND the output's defaulted-id / required-list
    // teaching.
    let class_id_field = format!("{}Id", lower_first(&class_name));

    let author = crate::save::author_name();
    for (prop_name, prop_type, _required, comment) in &properties {
        if git_lex::NOT_FOR_THE_WRITER.contains(&prop_name.as_str()) {
            continue;
        }
        // Property names pass through as-is from the ontology (camelCase).
        // Class name is capitalized to match the ontology exactly.
        let key = format!("{}.{}.{}", short, class_name, prop_name);

        // Build the comment suffix from rdfs:comment
        let comment_suffix = if comment.is_empty() {
            String::new()
        } else {
            format!("  # {}", comment)
        };

        // Auto-fill the classId property from the instance ID
        if prop_name == &class_id_field && instance_id.is_some() {
            fm.push_str(&format!("{}: \"{}\"{}\n", key, slug, comment_suffix));
        } else if prop_name == "id" && instance_id.is_some() {
            // The UNIVERSAL id (git-lex:id, Rob-ruled 2026-08-21): the
            // Thing's full address, pre-filled in final form. Scaffolded
            // ALONGSIDE the per-class id during the transition window —
            // the one-swoop removal of the per-class fields comes after
            // the fleet migrates and the kits deprecate them.
            fm.push_str(&format!(
                "{}: <{}/{}/{}>{}\n",
                key, short, class_name, slug, comment_suffix
            ));
        } else if prop_name == "author" && let Some(author) = &author {
            // Who is writing, and on what model when that can be read.
            // Filled in here once; save never touches it, so a second
            // author can be added by hand (goodlux, 2026-11-22).
            fm.push_str(&format!("{}: \"{}\"{}\n", key, author, comment_suffix));
        } else if prop_name == "agentEmail" && class_name == "Agent" {
            // Auto-fill agentEmail for Agent type
            fm.push_str(&format!("{}: \"{}\"{}\n", key, agent_email, comment_suffix));
        } else {
            match prop_type.as_str() {
                "string" => fm.push_str(&format!("{}: \"\"{}\n", key, comment_suffix)),
                "reference" => fm.push_str(&format!("{}: {}\n", key, comment_suffix.trim_start())),
                _ => fm.push_str(&format!("{}: {}\n", key, comment_suffix.trim_start())),
            }
        }
    }

    fm.push_str("---\n\n");
    fm.push_str(&format!("# {}\n\n", id_str));
    fm.push_str("<!-- Write your content here -->\n");

    fs::write(&filepath, &fm).expect("failed to create document");

    // Document URI = <derived a-box base>/{path} — resource_uri derives the
    // base per repo (kit short name, else repo name; NEVER hardcoded —
    // Rob-ruled 2026-07-28), so the JSON payload matches what the
    // extraction pipeline will produce on the next sync. A soul-kit repo
    // gets https://repolex.ai/soul/{path}; other kits get their own base.
    let rel = filepath.strip_prefix(&root).unwrap_or(&filepath);
    let uri = resource_uri(&rel.to_string_lossy().replace('\\', "/"));

    if json {
        let out = serde_json::json!({
            "ok": true,
            "path": display_path,
            "uri": uri,
            "class": format!("{}:{}", short, class_name),
            "id": slug,
        });
        println!("{}", serde_json::to_string(&out).unwrap());
    } else {
        // Output layout is selkie's (incident doc, 2026-08-10): agents trim
        // command output and keep the TAIL, so state changes must survive
        // `| tail -3` — the defaulted-id warning comes first, instructions
        // live in the middle, and the created path is repeated as the LAST
        // line. Truncation must never destroy the state change.
        if instance_id.is_none() {
            println!("⚠  No id given — defaulted to \"untitled\".");
            println!("   Next time:  git lex create {} <id>   (the id becomes the filename and the {} value)", doctype, class_id_field);
            println!();
        }
        if slug != id_str {
            println!("The id \"{}\" became \"{}\" (ids are lowercase letters, digits and dashes).", id_str, slug);
        }
        println!("Created: {}", display_path);
        // Class-level annotations, one lookup for both: the rdfs:comment
        // prints as plain text (no "Type:" label — Rob, 2026-08-26: "just
        // print the text"), the authoringGuidance as a block below.
        // Terminal-only — the created DOCUMENT is not a delivery surface
        // (ruled in the property's own declaration; the same text lands
        // permanently in the class's __<Class>.md template), and --json
        // keeps its shape.
        let authoring = ontology::get_class_authoring(&kit, &class_name);
        if let Some(c) = &authoring.comment {
            println!("{}", c);
        }
        // Name the required-but-empty fields so "fill in required
        // frontmatter" means something without opening the file. The classId
        // is auto-filled when an id was given, so it drops off the list.
        // `id` is filled whenever an id was given, and `author` whenever the
        // writer could be read; neither is empty (th34, 2026-11-28: the
        // list named a filled id as empty). Fields the writer never fills
        // are not listed either.
        let author_filled = crate::save::author_name().is_some();
        let empty_required: Vec<&str> = properties.iter()
            .filter(|(name, _, required, _)| {
                *required
                    && !((name == &class_id_field || name == "id") && instance_id.is_some())
                    && !(name == "author" && author_filled)
                    && !git_lex::NOT_FOR_THE_WRITER.contains(&name.as_str())
            })
            .map(|(name, _, _, _)| name.as_str())
            .collect();
        if !empty_required.is_empty() {
            println!("Required frontmatter (currently empty): {}", empty_required.join(", "));
        }
        if class_name == "Agent" {
            println!("Agent ID: {}", agent_email);
            println!("Use this as your git author: git -c user.email=\"{}\"", agent_email);
        }
        if let Some(guidance) = &authoring.guidance {
            let guidance = guidance.trim();
            if !guidance.is_empty() {
                println!();
                println!("What belongs in the body:");
                for line in guidance.lines() {
                    println!("  {}", line);
                }
            }
        }
        println!();
        println!("Next:");
        if empty_required.is_empty() {
            println!("  1. Edit {}: fill in the fields you need, then write the body.", display_path);
        } else {
            println!("  1. Edit {}: fill in the required fields above, then write the body.", display_path);
        }
        println!("  2. Save it: git lex save \"<one line saying what this document is>\"");
        println!();
        println!("Saving is part of creating a document, so it needs nobody's go-ahead.");
        println!("The line is the commit message, e.g. \"Day 6, first journal entry\".");
        println!();
        println!("→ File created: {}  (edit this file, not a new one)", display_path);
    }
    Ok(())
}

/// `Journal` → `journal`. Splits on the first CHARACTER, so an empty name or
/// one that opens with a multi-byte letter cannot panic.
fn lower_first(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// `My Idea` → `my-idea`: lowercase, spaces to dashes, every other
/// character that is not a letter, digit or dash dropped. Empty when
/// nothing is left.
fn slug_of(id: &str) -> String {
    id.to_lowercase()
        .replace(' ', "-")
        .replace(|c: char| !c.is_alphanumeric() && c != '-', "")
}

#[cfg(test)]
mod slug_of_tests {
    use super::slug_of;

    #[test]
    fn lowercases_dashes_spaces_and_drops_other_symbols() {
        assert_eq!(slug_of("My Idea"), "my-idea");
        assert_eq!(slug_of("day-7"), "day-7");
        assert_eq!(slug_of("What's next?"), "whats-next");
        assert_eq!(slug_of("a/b.c"), "abc");
    }

    #[test]
    fn an_id_of_only_symbols_leaves_nothing() {
        assert_eq!(slug_of("?!/."), "");
        assert_eq!(slug_of(""), "");
    }
}

#[cfg(test)]
mod lower_first_tests {
    use super::lower_first;

    #[test]
    fn lowers_the_first_letter_and_survives_empty_and_multibyte_names() {
        assert_eq!(lower_first("Journal"), "journal");
        assert_eq!(lower_first("CameraAngle"), "cameraAngle");
        assert_eq!(lower_first(""), "");
        assert_eq!(lower_first("Émile"), "émile");
    }
}
