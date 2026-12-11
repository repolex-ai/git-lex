//! The history graph, built on request.
//!
//! Sync keeps the store at what the files say now. What the repository said
//! at every earlier commit is a much larger graph that few readers need, so
//! it lives in a store of its own and is built only when asked for: by
//! `git lex history-graph`, or by gitlexd the first time a client asks for
//! link birthdays.

use crate::{Failure, Outcome};
use oxigraph::store::Store;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

/// One link between two things, and the ordinal of the commit it first
/// appeared in.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinkBirthday {
    pub from: String,
    pub predicate: String,
    pub target: String,
    pub born: usize,
}

/// The link birthdays as they are kept on disk: the answer, and the commit
/// the history graph had reached when it was read.
#[derive(Debug, Serialize, Deserialize)]
pub struct Kept {
    pub head: String,
    pub links: Vec<LinkBirthday>,
}

/// `git lex history-graph`.
pub fn cmd_history_graph() -> Outcome {
    let root = crate::require_git_root()?;
    let dir = crate::layout::history_store_dir(&root);
    let head = crate::sync::build_history_into(&dir, None)?;
    println!("History graph is at {} in {}", &head[..head.len().min(8)], dir.display());
    println!("It is a store of its own; `git lex sync` neither reads nor changes it.");
    Ok(())
}

/// Bring the history graph to the commit `at`, read the link birthdays out
/// of it and keep them beside the store. Run with the repository as the
/// working directory.
pub fn write_link_birthdays(at: &str) -> Outcome<Kept> {
    let root = crate::require_git_root()?;
    let dir = crate::layout::history_store_dir(&root);
    let head = crate::sync::build_history_into(&dir, Some(at))?;
    let failed = |e: String| Failure::new(format!("ERROR: {e}"));
    let store = Store::open(&dir).map_err(|e| failed(format!("cannot open the history store: {e}")))?;
    let ords: HashMap<String, usize> = crate::gitlexd::gitroutes::commits(&root, &head)
        .map_err(failed)?
        .into_iter()
        .map(|c| (c.id, c.ord))
        .collect();
    let links = link_birthdays(&store, crate::spo_events::lexhistory_graph_iri(), &ords).map_err(failed)?;
    let kept = Kept { head, links };
    let path = crate::layout::link_birthdays(&root);
    let text = serde_json::to_string(&kept).map_err(|e| failed(e.to_string()))?;
    // Written whole or not at all: the daemon may read it at any moment.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| failed(format!("cannot write {}: {e}", path.display())))?;
    Ok(kept)
}

/// The link birthdays kept for `root`, when they were read at `head`.
pub fn kept_link_birthdays(root: &Path, head: &str) -> Option<Vec<LinkBirthday>> {
    let text = std::fs::read_to_string(crate::layout::link_birthdays(root)).ok()?;
    let kept: Kept = serde_json::from_str(&text).ok()?;
    (kept.head == head).then_some(kept.links)
}

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const GL: &str = "https://subtexture.org/ontology/git-lex/";
const ONTOLOGY: &str = "https://subtexture.org/ontology/";

/// Every statement the history graph ever held that links one thing to
/// another, with the lowest ordinal among the commits that asserted it.
/// Types, a thing's own id and file, self links and links into an ontology
/// are not links between things.
pub fn link_birthdays(store: &Store, graph: &str, ords: &HashMap<String, usize>) -> Result<Vec<LinkBirthday>, String> {
    use oxigraph::sparql::QueryResults;
    let q = format!(
        "PREFIX gl: <{GL}>
         PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
         SELECT ?s ?p ?o ?c WHERE {{
             GRAPH <{graph}> {{ ?e rdf:reifies <<( ?s ?p ?o )>> ; gl:assertedIn ?c }}
             FILTER(isIRI(?o))
         }}"
    );
    #[allow(deprecated)]
    let results = store.query(q.as_str()).map_err(|e| format!("cannot read the history graph: {e}"))?;
    let QueryResults::Solutions(rows) = results else {
        return Err("the history graph did not answer with rows".to_string());
    };
    let mut born: HashMap<(String, String, String), usize> = HashMap::new();
    for row in rows {
        let row = row.map_err(|e| format!("cannot read the history graph: {e}"))?;
        let iri = |name: &str| match row.get(name) {
            Some(oxigraph::model::Term::NamedNode(n)) => Some(n.as_str().to_string()),
            _ => None,
        };
        let (Some(s), Some(p), Some(o), Some(c)) = (iri("s"), iri("p"), iri("o"), iri("c")) else { continue };
        if s == o || p == RDF_TYPE || p == format!("{GL}fileId") || p == format!("{GL}id") || o.starts_with(ONTOLOGY) {
            continue;
        }
        // A commit's address ends in its sha.
        let Some(ord) = c.rsplit('/').next().and_then(|sha| ords.get(sha)) else { continue };
        born.entry((s, p, o)).and_modify(|b| *b = (*b).min(*ord)).or_insert(*ord);
    }
    let mut out: Vec<LinkBirthday> =
        born.into_iter().map(|((from, predicate, target), born)| LinkBirthday { from, predicate, target, born }).collect();
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxigraph::io::RdfFormat;

    #[test]
    fn a_link_is_born_at_its_first_commit_and_only_links_between_things_count() {
        let g = "https://example.org/history";
        let c = |n: &str| format!("<https://example.org/git2/Commit/{n}>");
        let event = |i: usize, s: &str, p: &str, o: &str, commit: &str| {
            format!(
                "_:e{i} <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( <{s}> <{p}> {o} )>> <{g}> .\n\
                 _:e{i} <{GL}assertedIn> {} <{g}> .\n",
                c(commit)
            )
        };
        let (a, b) = ("https://example.org/Note/a", "https://example.org/Note/b");
        let rel = format!("{GL}relatedToId");
        let nq = event(1, a, &rel, &format!("<{b}>"), "ccc")
            + &event(2, a, &rel, &format!("<{b}>"), "bbb")
            + &event(3, a, &rel, &format!("<{a}>"), "bbb")
            + &event(4, a, RDF_TYPE, "<https://example.org/Note>", "bbb")
            + &event(5, a, &format!("{GL}fileId"), "<https://example.org/File/a.md>", "bbb")
            + &event(6, a, &rel, &format!("<{ONTOLOGY}soul/Note>"), "bbb")
            + &event(7, a, &format!("{GL}title"), "\"A\"", "bbb")
            + &event(8, b, &rel, &format!("<{a}>"), "zzz");
        let store = Store::new().unwrap();
        store.load_from_reader(RdfFormat::NQuads, nq.as_bytes()).unwrap();
        let ords: HashMap<String, usize> = [("bbb", 2), ("ccc", 3)].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let links = link_birthdays(&store, g, &ords).unwrap();
        // The one real link, at the earlier of its two commits; the link
        // from a commit that is not on the line is left out.
        assert_eq!(links, vec![LinkBirthday { from: a.into(), predicate: rel, target: b.into(), born: 2 }]);
    }
}
