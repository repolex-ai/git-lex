//! `git lex kit-check [<folder>]`: read a kit's folder before it is released
//! and say, in plain words, everything that would go wrong in a soul
//! (per goodlux). It reads only; it changes nothing.
//!
//! The checks are the shape every kit follows (docs/kit-development/
//! kit-authoring.md): the ontology at `ontology/<kit>/<kit>.ttl` and only
//! there, parsing, under `https://subtexture.org/ontology/<kit>/`; every document
//! the kit ships naming a class its ontology declares; every kit-delivered
//! document named `<kit>-kit-...` and marked `kitManaged: true`; every Query
//! naming its `service`; and every stored-query id the kit's text mentions
//! being one the kit ships.

use git_lex::{Failure, Outcome};
use oxigraph::io::RdfFormat;
use oxigraph::store::Store;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Files a kit ships under these names because a harness or a soul looks for
/// them by name. They do not follow the `<kit>-kit-` rule.
const FIXED_NAMES: [&str; 5] = ["SOUL.md", "AGENTS.md", "FOUNDATION.md", "README.md", "CLAUDE.md"];

const SERVICES: [&str; 6] = ["git-lex", "pan", "ravel", "horae", "punctum", "syrinx"];

pub(crate) fn cmd_kit_check(folder: Option<String>) -> Outcome {
    let dir = PathBuf::from(folder.unwrap_or_else(|| ".".to_string()));
    let dir = dir.canonicalize().map_err(|e| Failure::new(format!("{}: {e}", dir.display())))?;
    let problems = check_kit(&dir);
    if problems.is_empty() {
        println!("{}: no problems found.", dir.display());
        Ok(())
    } else {
        for p in &problems {
            println!("- {p}");
        }
        Err(Failure::new(format!("{} problem(s) in {}.", problems.len(), dir.display())))
    }
}

/// Every problem in the kit at `dir`, each one sentence.
pub(crate) fn check_kit(dir: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    if !dir.join("kit.yml").is_file() {
        problems.push("There is no kit.yml at the top of the folder. Is this a kit?".to_string());
        return problems;
    }
    let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let kit_yml = std::fs::read_to_string(dir.join("kit.yml")).unwrap_or_default();
    // The kit's name is the one kit.yml declares; a repository named
    // git-lex-kit-<kit> may leave it out.
    let declared = kit_yml.lines().find_map(|l| l.strip_prefix("name:")).map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string());
    let short = match (declared, name.strip_prefix("git-lex-kit-")) {
        (Some(declared), _) if git_lex::is_kit_name(&declared) => declared,
        (Some(declared), _) => {
            problems.push(format!("kit.yml says name: {declared}; a kit's name is a lowercase word (letters, digits and dashes, starting with a letter)."));
            return problems;
        }
        (None, Some(short)) => short.to_string(),
        (None, None) => {
            problems.push(format!("kit.yml has no name:, and the folder is named {name}, not git-lex-kit-<kit>; say the kit's name in kit.yml."));
            return problems;
        }
    };
    let folder_base = kit_yml.lines().find_map(|l| l.trim().strip_prefix("folder base:")).map(|v| v.trim().to_string());

    // The ontology: in one place, parsing, under the kit's namespace.
    let ttl = dir.join("ontology").join(&short).join(format!("{short}.ttl"));
    for stray in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = stray.path();
        if p.extension().is_some_and(|e| e == "ttl") {
            problems.push(format!(
                "{} sits at the top of the kit; git-lex installs an ontology only from ontology/{short}/{short}.ttl, so this one never reaches a soul.",
                rel(dir, &p)
            ));
        }
    }
    let mut classes: BTreeSet<String> = BTreeSet::new();
    let namespace = format!("https://subtexture.org/ontology/{short}/");
    if ttl.is_file() {
        let text = std::fs::read_to_string(&ttl).unwrap_or_default();
        // Classes are read under the namespace the ontology really declares,
        // so a wrong namespace does not hide every class problem behind it.
        let declared_ns = git_lex::extract_kit_prefix(&text, &short).map(|(_, ns)| ns).unwrap_or_else(|| namespace.clone());
        match git_lex::extract_kit_prefix(&text, &short) {
            Some((_, ns)) if ns == namespace => {}
            Some((_, ns)) => problems.push(format!(
                "The ontology's {short}: prefix is <{ns}>; every kit's namespace is <{namespace}>. A query written against the wrong one returns no rows and no error."
            )),
            None => problems.push(format!("The ontology declares no {short}: prefix; declare @prefix {short}: <{namespace}> .")),
        }
        let store = Store::new().expect("in-memory store");
        match store.load_from_reader(RdfFormat::Turtle, text.as_bytes()) {
            Err(e) => problems.push(format!("ontology/{short}/{short}.ttl does not parse: {e}")),
            Ok(()) => classes = declared_classes(&store, &declared_ns),
        }
    } else if short != "base" {
        problems.push(format!("There is no ontology/{short}/{short}.ttl."));
    }

    // The documents the kit ships.
    let mut shipped_queries: BTreeSet<String> = BTreeSet::new();
    let mut texts: Vec<(PathBuf, String)> = Vec::new();
    for root in ["content", "scaffold", "harness"] {
        for file in markdown_under(&dir.join(root)) {
            let Ok(md) = std::fs::read_to_string(&file) else { continue };
            texts.push((file.clone(), md.clone()));
            if root == "harness" {
                continue;
            }
            let file_name = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if file_name.starts_with("__") || FIXED_NAMES.contains(&file_name.as_str()) {
                continue;
            }
            let (frontmatter, _) = git_lex::split_frontmatter(&md);
            let Some(map) = frontmatter.and_then(|f| git_lex::parse_frontmatter_map(f).ok()) else { continue };
            let keys: Vec<String> = map.keys().filter_map(|k| k.as_str().map(str::to_string)).collect();
            let mut doc_classes: BTreeSet<String> = BTreeSet::new();
            for key in &keys {
                let parts: Vec<&str> = key.split('.').collect();
                if let [kit, class, _] = parts.as_slice()
                    && *kit == short
                {
                    doc_classes.insert(class.to_string());
                }
            }
            if doc_classes.is_empty() {
                continue; // not a document of this kit's classes
            }
            let r = rel(dir, &file);
            for class in &doc_classes {
                if !classes.is_empty() && !classes.contains(class) {
                    problems.push(format!("{r} uses {short}.{class}.* keys, but the ontology declares no class {class}."));
                }
            }
            let value = |last: &str| {
                map.iter().find_map(|(k, v)| {
                    let k = k.as_str()?;
                    (k.starts_with(&format!("{short}.")) && k.rsplit('.').next() == Some(last)).then(|| v.clone())
                })
            };
            if !file_name.starts_with(&format!("{short}-kit-")) {
                problems.push(format!("{r}: a document the kit delivers is named {short}-kit-<name>.md, so a reader can tell it came from the kit."));
            }
            if value("kitManaged").and_then(|v| v.as_bool()) != Some(true) {
                problems.push(format!("{r} does not say {short}.<Class>.kitManaged: true, so kit-update cannot take it back if the kit drops it."));
            }
            if doc_classes.contains("Query") {
                let stem = file_name.trim_end_matches(".md");
                shipped_queries.insert(format!("<{short}/Query/{stem}>"));
                match value("service").and_then(|v| v.as_str().map(str::to_string)) {
                    None => problems.push(format!("{r} names no service; a stored query needs {short}.Query.service.")),
                    Some(s) if !SERVICES.contains(&s.as_str()) => problems.push(format!(
                        "{r} names the service \"{s}\"; the services are {}.",
                        SERVICES.join(", ")
                    )),
                    Some(_) => {}
                }
            }
            if let Some(base) = &folder_base {
                let under = rel(dir, &file);
                let expected = format!("content/{base}/");
                if root == "content" && !under.starts_with(&expected) {
                    problems.push(format!("{under} is outside content/{base}/, the kit's folder base."));
                }
            }
        }
    }

    // Every stored-query id this kit's text mentions must be one it ships.
    let wanted = format!("<{short}/Query/");
    for (file, md) in &texts {
        let mut rest = md.as_str();
        while let Some(i) = rest.find(&wanted) {
            let tail = &rest[i..];
            let Some(end) = tail.find('>') else { break };
            let id = &tail[..=end];
            let is_placeholder = id.contains('<') && id[1..].contains('<');
            if !is_placeholder && !shipped_queries.contains(id) && !id.contains("...") {
                problems.push(format!("{} mentions the stored query {id}, which the kit does not ship.", rel(dir, file)));
            }
            rest = &tail[end + 1..];
        }
    }
    problems.sort();
    problems.dedup();
    problems
}

/// Every owl:Class the ontology declares in the kit's namespace, by local name.
fn declared_classes(store: &Store, namespace: &str) -> BTreeSet<String> {
    let q = "SELECT ?c WHERE { ?c a <http://www.w3.org/2002/07/owl#Class> }";
    let mut out = BTreeSet::new();
    #[allow(deprecated)]
    if let Ok(oxigraph::sparql::QueryResults::Solutions(rows)) = store.query(q) {
        for row in rows.flatten() {
            if let Some(oxigraph::model::Term::NamedNode(n)) = row.get("c")
                && let Some(local) = n.as_str().strip_prefix(namespace)
            {
                out.insert(local.to_string());
            }
        }
    }
    out
}

fn markdown_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "md") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn rel(dir: &Path, p: &Path) -> String {
    p.strip_prefix(dir).unwrap_or(p).display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kit with one of each mistake: every check fires, and nothing else.
    #[test]
    fn every_check_fires_on_a_broken_kit() {
        let dir = std::env::temp_dir().join(format!("glx-kitcheck-{}/git-lex-kit-zz", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ontology/zz")).unwrap();
        std::fs::create_dir_all(dir.join("content/Zz/Query")).unwrap();
        std::fs::create_dir_all(dir.join("content/Zz/Skill")).unwrap();
        std::fs::write(dir.join("kit.yml"), "name: zz\nfolder base: Zz\n").unwrap();
        std::fs::write(dir.join("stray.ttl"), "").unwrap();
        std::fs::write(
            dir.join("ontology/zz/zz.ttl"),
            "@prefix zz: <https://subtexture.org/ontology/kit/zz/> .\n@prefix owl: <http://www.w3.org/2002/07/owl#> .\nzz:Query a owl:Class .\nzz:Skill a owl:Class .\n",
        )
        .unwrap();
        let q = "---\nzz.Query.id: <zz/Query/zz-kit-good>\nzz.Query.kitManaged: true\n---\n```sparql\nASK {}\n```\n";
        std::fs::write(dir.join("content/Zz/Query/zz-kit-good.md"), q).unwrap();
        std::fs::write(dir.join("content/Zz/Skill/plain-name.md"), "---\nzz.Skill.id: <zz/Skill/plain-name>\n---\nRun '<zz/Query/zz-kit-gone>' and '<zz/Query/zz-kit-good>'.\n").unwrap();
        std::fs::write(dir.join("content/Zz/Skill/zz-kit-odd.md"), "---\nzz.Thing.id: <zz/Thing/x>\nzz.Thing.kitManaged: true\n---\n").unwrap();

        let got = check_kit(&dir).join("\n");
        for expected in [
            "stray.ttl sits at the top of the kit",
            "prefix is <https://subtexture.org/ontology/kit/zz/>",
            "zz-kit-good.md names no service",
            "plain-name.md: a document the kit delivers is named zz-kit-<name>.md",
            "plain-name.md does not say zz.<Class>.kitManaged: true",
            "mentions the stored query <zz/Query/zz-kit-gone>, which the kit does not ship",
            "zz-kit-odd.md uses zz.Thing.* keys, but the ontology declares no class Thing",
        ] {
            assert!(got.contains(expected), "missing: {expected}\n--- got:\n{got}");
        }
        assert!(!got.contains("<zz/Query/zz-kit-good>, which"), "a shipped query was reported:\n{got}");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
