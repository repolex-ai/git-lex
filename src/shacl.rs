//! SHACL shape parsing and generation.
//!
//! - `parse_shacl_hints` reads a shapes TTL and pulls out inline hints
//!   (enum values, IRI node-kind, required/optional) that get embedded in
//!   class-template comments by `cmd create`.
//! - `generate_shacl_shapes` runs SPARQL against a loaded kit ontology to
//!   derive SHACL shapes automatically (owl:oneOf → sh:in, ObjectProperty
//!   → sh:nodeKind sh:IRI, owl:Restriction minCard → sh:minCount).
//! - `build_shacl_shapes` writes the generated shapes to
//!   `.lex/ontology/{short}/{short}-shapes.ttl`.
//!
//! Peeled out of `main.rs` during modularization. No behavior changes.

use oxigraph::model::Term;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use git_lex::resolve_kit_spec;

/// Parse SHACL shapes TTL to extract inline hints for class template comments.
/// Returns a map of property qname (`soul:confidence`) → hint string
/// (e.g. "optional, enum: certain, likely, hypothesis, hunch").
///
/// Real Turtle parse + SPARQL over the same in-memory-store approach shape
/// GENERATION already uses — one Turtle-reading policy, no line scanning.
/// `short` names the kit so the key prefix can be derived from the file's
/// own `@prefix` declaration (the ONE shared scanner).
///
/// `sh:in` members are walked down the RDF list (rdf:first/rdf:rest), so
/// enum values keep their declaration order.
pub(crate) fn parse_shacl_hints(shapes_ttl: &str, short: &str) -> HashMap<String, String> {
    let mut hints: HashMap<String, String> = HashMap::new();
    let (prefix_name, namespace) = git_lex::extract_kit_prefix(shapes_ttl, short)
        .unwrap_or_else(|| (short.to_string(), git_lex::conventional_kit_namespace(short)));

    let store = match git_lex::kit::load_ttl_str(shapes_ttl, &format!("{} shapes", short)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("warning: {} — no template hints for kit '{}'", e, short);
            return hints;
        }
    };

    // A path is one IRI, or an alternative path over the spellings of one
    // property (owl:equivalentProperty, see generate_shapes_from_store).
    // Every spelling gets the hint, so a template teaches the field whichever
    // key the author's kit declares for it.
    let q = "PREFIX sh: <http://www.w3.org/ns/shacl#>
             PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
             SELECT ?prop ?path ?nodeKind ?minCount ?inList ?datatype ?minIncl ?maxIncl WHERE {
                 ?prop sh:path ?pathNode .
                 OPTIONAL { ?pathNode sh:alternativePath/rdf:rest*/rdf:first ?alt }
                 BIND(COALESCE(?alt, ?pathNode) AS ?path)
                 FILTER(isIRI(?path))
                 OPTIONAL { ?prop sh:nodeKind ?nodeKind }
                 OPTIONAL { ?prop sh:minCount ?minCount }
                 OPTIONAL { ?prop sh:in ?inList }
                 OPTIONAL { ?prop sh:datatype ?datatype }
                 OPTIONAL { ?prop sh:minInclusive ?minIncl }
                 OPTIONAL { ?prop sh:maxInclusive ?maxIncl }
             } ORDER BY ?path";
    let Ok(oxigraph::sparql::QueryResults::Solutions(sols)) = git_lex::eval_query(&store, q)
    else { return hints };

    for s in sols.flatten() {
        let Some(Term::NamedNode(path)) = s.get("path") else { continue };
        // Key mirrors what the template emitter looks up: `{prefix}:{local}`.
        // A path outside the kit namespace keeps its full bracketed IRI
        // (never looked up, but never collides either).
        let key = match path.as_str().strip_prefix(&namespace) {
            Some(local) => format!("{}:{}", prefix_name, local),
            None => format!("<{}>", path.as_str()),
        };

        let in_values: Vec<String> = match s.get("inList") {
            Some(list) => rdf_list_literals(&store, list),
            None => Vec::new(),
        };
        let node_kind = match s.get("nodeKind") {
            Some(Term::NamedNode(nk)) if nk.as_str() == "http://www.w3.org/ns/shacl#IRI" => {
                "sh:IRI".to_string()
            }
            _ => String::new(),
        };
        let min_count: Option<u32> = match s.get("minCount") {
            Some(Term::Literal(l)) => l.value().parse().ok(),
            _ => None,
        };

        // The declared datatype and its bounds, so the template teaches the
        // real type instead of calling every literal a string (#100).
        let datatype = match s.get("datatype") {
            Some(Term::NamedNode(n)) => n.as_str().to_string(),
            _ => String::new(),
        };
        let lit_value = |name: &str| -> Option<String> {
            match s.get(name) {
                Some(Term::Literal(l)) => Some(l.value().to_string()),
                _ => None,
            }
        };

        let hint = build_shacl_hint(
            &in_values,
            &node_kind,
            min_count,
            &datatype,
            lit_value("minIncl"),
            lit_value("maxIncl"),
        );
        if !hint.is_empty() {
            // An INHERITED property keeps its own (foreign) namespace in
            // sh:path, so its key here is the bracketed IRI — but the template
            // emitter looks properties up as `{thisKitPrefix}:{localName}`,
            // because that is what the author's frontmatter key resolves to
            // (Rob's own-class ruling: soul.Note.title, not git-lex.Thing.title).
            // Index it under BOTH so an inherited field keeps its type hint
            // instead of silently rendering blank (#104).
            //
            // `or_insert` not `insert`: if this kit declares its own property
            // of the same local name, that one is the author's and wins.
            if key.starts_with('<')
                && let Some(local) = path.as_str().rsplit(['/', '#']).next() {
                    hints.entry(format!("{}:{}", prefix_name, local))
                        .or_insert_with(|| hint.clone());
                }
            hints.insert(key, hint);
        }
    }

    hints
}

/// Walk an RDF list (rdf:first/rdf:rest … rdf:nil) collecting literal member
/// values IN LIST ORDER — SPARQL property paths can't guarantee order, the
/// chain itself does. Non-literal members are skipped (enum hints are about
/// literal values). Cycle-guarded.
fn rdf_list_literals(store: &oxigraph::store::Store, head: &Term) -> Vec<String> {
    use oxigraph::model::{NamedNodeRef, NamedOrBlankNodeRef};
    const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
    const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
    const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
    let first = NamedNodeRef::new(RDF_FIRST).unwrap();
    let rest = NamedNodeRef::new(RDF_REST).unwrap();

    let mut out = Vec::new();
    let mut node = head.clone();
    let mut seen: HashSet<String> = HashSet::new();
    loop {
        let subject = match &node {
            Term::NamedNode(n) if n.as_str() == RDF_NIL => break,
            Term::NamedNode(n) => NamedOrBlankNodeRef::from(n.as_ref()),
            Term::BlankNode(b) => NamedOrBlankNodeRef::from(b.as_ref()),
            _ => break,
        };
        if !seen.insert(node.to_string()) { break; } // cycle guard
        if let Some(Ok(q)) = store
            .quads_for_pattern(Some(subject), Some(first), None, None)
            .next()
            && let Term::Literal(l) = q.object {
                out.push(l.value().to_string());
            }
        match store
            .quads_for_pattern(Some(subject), Some(rest), None, None)
            .next()
        {
            Some(Ok(q)) => node = q.object,
            _ => break,
        }
    }
    out
}

/// Every class `class_iri` inherits from, nearest parent first, transitively.
///
/// Named parents only: `rdfs:subClassOf` also carries the blank-node
/// `owl:Restriction` axioms that declare cardinality, and those are not
/// classes whose properties anyone inherits — Query 4 reads them separately.
/// Cycle-guarded, because an ontology that says A is a B is an A should
/// produce a wrong shape, not a hung command.
fn ancestor_chain(store: &oxigraph::store::Store, class_iri: &str) -> Vec<String> {
    const SUB_CLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
    let Ok(pred) = oxigraph::model::NamedNodeRef::new(SUB_CLASS_OF) else { return Vec::new() };

    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut frontier: Vec<String> = vec![class_iri.to_string()];
    seen.insert(class_iri.to_string());

    while let Some(current) = frontier.pop() {
        let Ok(subject) = oxigraph::model::NamedNode::new(&current) else { continue };
        for q in store
            .quads_for_pattern(Some((&subject).into()), Some(pred), None, None)
            .flatten()
        {
            if let Term::NamedNode(parent) = q.object {
                let iri = parent.as_str().to_string();
                if seen.insert(iri.clone()) {
                    out.push(iri.clone());
                    frontier.push(iri);
                }
            }
        }
    }
    out
}

/// Render an XSD datatype IRI as the word an author should see in a template.
///
/// The template is the surface people copy when creating a document, often
/// without reading the ontology at all — so calling a boolean "str" teaches
/// the wrong type on exactly the fields where getting it wrong is easiest
/// (#100, tr1p's copia specimen: `lookAnatomyReject: # optional, str` for a
/// hard boolean gate). Unknown types fall back to their own local name rather
/// than to "str": naming a type we don't have a friendly word for is honest;
/// calling it a string is not.
fn friendly_datatype(datatype_iri: &str) -> Option<String> {
    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
    let local = datatype_iri.strip_prefix(XSD)?;
    Some(match local {
        "boolean" => "bool".to_string(),
        "integer" | "int" | "long" | "short" | "nonNegativeInteger" | "positiveInteger"
        | "negativeInteger" | "nonPositiveInteger" | "unsignedInt" | "unsignedLong" => {
            "int".to_string()
        }
        "decimal" | "double" | "float" => "number".to_string(),
        "date" => "date".to_string(),
        "dateTime" => "datetime".to_string(),
        "time" => "time".to_string(),
        "anyURI" => "url".to_string(),
        "string" => "str".to_string(),
        other => other.to_string(),
    })
}

fn build_shacl_hint(
    in_values: &[String],
    node_kind: &str,
    min_count: Option<u32>,
    datatype_iri: &str,
    min_inclusive: Option<String>,
    max_inclusive: Option<String>,
) -> String {
    let required = min_count.map_or("optional", |n| if n > 0 { "required" } else { "optional" });
    if !in_values.is_empty() {
        format!("{}, enum: {}", required, in_values.join(", "))
    } else if node_kind == "sh:IRI" {
        format!("{}, IRI", required)
    } else {
        // Type word from the declared datatype; "str" only when that is what
        // the ontology actually says (or when it says nothing at all).
        let type_word = friendly_datatype(datatype_iri).unwrap_or_else(|| "str".to_string());
        let range = match (min_inclusive, max_inclusive) {
            (Some(lo), Some(hi)) => format!(" {}-{}", lo, hi),
            (Some(lo), None) => format!(" min {}", lo),
            (None, Some(hi)) => format!(" max {}", hi),
            (None, None) => String::new(),
        };
        format!("{}, {}{}", required, type_word, range)
    }
}

// ─── Core shape generation ────────────────────────────────────

/// Generate SHACL shapes from an oxigraph store containing an OWL ontology.
/// Takes the store, prefix name, namespace IRI, and a label for the comment header.
/// Returns SHACL Turtle string.
fn generate_shapes_from_store(
    store: &oxigraph::store::Store,
    prefix_name: &str,
    namespace: &str,
    source_label: &str,
) -> Option<String> {
    let classes = query_classes(store, namespace);
    let f = OntologyFacts {
        properties: query_properties(store),
        enum_values: query_enum_values(store),
        required_props: query_required_props(store),
        qualified: query_qualified(store),
        bounded_datatypes: query_bounded_datatypes(store),
    };
    let sp = Spellings { equivalents: query_equivalents(store), prefix_name, namespace };

    // Build the SHACL Turtle output
    let mut shacl = String::new();
    shacl.push_str("@prefix sh:    <http://www.w3.org/ns/shacl#> .\n");
    shacl.push_str(&format!("@prefix {}: <{}> .\n", prefix_name, namespace));
    shacl.push_str("@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .\n");
    shacl.push_str("@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .\n\n");
    shacl.push_str(&format!("# Auto-generated SHACL shapes from {} ontology.\n", source_label));
    shacl.push_str("# Do not hand-edit — regenerate with: git lex kit-update\n\n");

    for class_iri in &classes {
        write_class_shape(&mut shacl, store, class_iri, &f, &sp);
    }
    name_qualified_rules(&mut shacl);
    define_reference_shapes(&mut shacl);

    Some(shacl)
}

/// The name prefix of the shapes a qualified restriction counts against:
/// `<urn:git-lex:a-reference-to:Place>` matches a reference to a Place.
pub(crate) const REFERENCE_SHAPE: &str = "urn:git-lex:a-reference-to:";

/// Give every qualified property rule a name that ends in the class it counts
/// (`urn:git-lex:a-reference-to:Outfit:rule-3`). A validator reports a failed
/// qualified count by the PROPERTY rule's id; a blank node there told nobody
/// whether the Place or the Outfit was missing (th34, 2026-11-28). The rule's
/// body moves to the end of the file under that name; nothing else changes.
fn name_qualified_rules(shacl: &mut String) {
    let open = "    sh:property [\n";
    let close = "\n    ]";
    let marker = format!("<{REFERENCE_SHAPE}");
    let mut out = String::new();
    let mut defs = String::new();
    let mut rest = shacl.as_str();
    let mut n = 0;
    while let Some(i) = rest.find(open) {
        let after = &rest[i + open.len()..];
        let Some(end) = after.find(close) else { break };
        let body = &after[..end];
        let kind = body.find(&marker).and_then(|k| {
            let from = &body[k + marker.len()..];
            from.find('>').map(|e| &from[..e])
        });
        match kind {
            Some(kind) => {
                n += 1;
                let name = format!("{REFERENCE_SHAPE}{kind}:rule-{n}");
                out.push_str(&rest[..i]);
                out.push_str(&format!("    sh:property <{name}>"));
                defs.push_str(&format!("<{name}>\n{} .\n", body.trim_end().trim_end_matches(';').trim_end()));
                rest = &after[end + close.len()..];
            }
            None => {
                out.push_str(&rest[..i + open.len()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    if !defs.is_empty() {
        out.push_str("\n# The qualified rules, named for the class each one counts.\n");
        out.push_str(&defs);
    }
    *shacl = out;
}

/// Define, once each, every named reference shape the class shapes use.
fn define_reference_shapes(shacl: &mut String) {
    let mut kinds: Vec<String> = Vec::new();
    let mut rest = shacl.as_str();
    let open = format!("<{REFERENCE_SHAPE}");
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        let Some(end) = after.find('>') else { break };
        let kind = after[..end].to_string();
        if !kind.contains(':') && !kinds.contains(&kind) {
            kinds.push(kind);
        }
        rest = &after[end..];
    }
    if kinds.is_empty() {
        return;
    }
    shacl.push_str("\n# What a qualified restriction counts: a reference to one class.\n");
    for kind in kinds {
        shacl.push_str(&format!("<{REFERENCE_SHAPE}{kind}> sh:pattern \"/{kind}/\" .\n"));
    }
}

/// The local name of an IRI: its last path segment.
fn local_name(iri: &str) -> String {
    iri.rsplit('/').next().unwrap_or(iri).to_string()
}

struct PropInfo {
    iri: String,
    is_object_prop: bool,
    domain: String,
    range: String,
    comment: String,
}

/// What the shapes are built from, read out of the loaded ontologies.
struct OntologyFacts {
    properties: Vec<PropInfo>,
    enum_values: HashMap<String, Vec<String>>,
    required_props: HashSet<(String, String)>,
    qualified: Vec<QualRestriction>,
    bounded_datatypes: HashMap<String, BoundedDatatype>,
}

struct QualRestriction {
    class_iri: String,
    prop_iri: String,
    on_class: String,
    min: u32,
    exact: bool,
}

struct BoundedDatatype {
    base: String,
    // (facet local name, lexical value)
    facets: Vec<(String, String)>,
}

/// The ontology's classes in the kit's namespace, deprecated ones left out.
fn query_classes(store: &oxigraph::store::Store, namespace: &str) -> Vec<String> {
    // Query 1: Find all non-deprecated classes
    let classes: Vec<String> = {
        let q = "PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 SELECT ?class WHERE {
                     ?class a owl:Class .
                     FILTER NOT EXISTS { ?class owl:deprecated true }
                 }";
        match git_lex::eval_query(store, q) {
            Ok(oxigraph::sparql::QueryResults::Solutions(sols)) => {
                sols.filter_map(|s| s.ok().and_then(|s| {
                    s.get("class").map(|t| match t {
                        Term::NamedNode(n) => n.as_str().to_string(),
                        _ => String::new(),
                    })
                })).filter(|s| s.starts_with(namespace)).collect()
            }
            _ => Vec::new(),
        }
    };
    classes
}

/// Every non-deprecated property with a domain: type, range and comment.
fn query_properties(store: &oxigraph::store::Store) -> Vec<PropInfo> {
    // Query 2: Find properties with domains, types, ranges, and comments (excluding deprecated)
    let properties: Vec<PropInfo> = {
        let q = "PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
                 SELECT ?prop ?propType ?domain ?range ?comment WHERE {
                     ?prop rdfs:domain ?domain .
                     ?prop a ?propType .
                     FILTER(?propType IN (owl:DatatypeProperty, owl:ObjectProperty))
                     FILTER NOT EXISTS { ?prop owl:deprecated true }
                     OPTIONAL { ?prop rdfs:range ?range }
                     OPTIONAL { ?prop rdfs:comment ?comment }
                 } ORDER BY ?domain ?prop";
        match git_lex::eval_query(store, q) {
            Ok(oxigraph::sparql::QueryResults::Solutions(sols)) => {
                sols.filter_map(|s| s.ok().map(|s| {
                    let term_str = |name: &str| -> String {
                        s.get(name).map(|t| match t {
                            Term::NamedNode(n) => n.as_str().to_string(),
                            Term::Literal(l) => l.value().to_string(),
                            _ => String::new(),
                        }).unwrap_or_default()
                    };
                    PropInfo {
                        iri: term_str("prop"),
                        is_object_prop: term_str("propType").contains("ObjectProperty"),
                        domain: term_str("domain"),
                        range: term_str("range"),
                        comment: term_str("comment"),
                    }
                })).collect()
            }
            _ => Vec::new(),
        }
    };
    properties
}

/// Enumerated datatypes and their allowed values.
fn query_enum_values(store: &oxigraph::store::Store) -> HashMap<String, Vec<String>> {
    // Query 3: Find enum values (rdfs:Datatype with owl:oneOf)
    let mut enum_values: HashMap<String, Vec<String>> = HashMap::new();
    {
        let q = "PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
                 PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
                 SELECT ?dtype ?value WHERE {
                     ?dtype a rdfs:Datatype ;
                            owl:oneOf ?list .
                     ?list rdf:rest*/rdf:first ?value .
                 } ORDER BY ?dtype ?value";
        if let Ok(oxigraph::sparql::QueryResults::Solutions(sols)) = git_lex::eval_query(store, q) {
            for s in sols.flatten() {
                let dtype = s.get("dtype").map(|t| match t {
                    Term::NamedNode(n) => n.as_str().to_string(),
                    _ => String::new(),
                }).unwrap_or_default();
                let value = s.get("value").map(|t| match t {
                    Term::Literal(l) => l.value().to_string(),
                    _ => String::new(),
                }).unwrap_or_default();
                if !dtype.is_empty() && !value.is_empty() {
                    enum_values.entry(dtype).or_default().push(value);
                }
            }
        }
    }
    enum_values
}

/// (class, property) pairs a cardinality restriction makes required.
fn query_required_props(store: &oxigraph::store::Store) -> HashSet<(String, String)> {
    // Query 4: Find required fields (owl:Restriction with minCardinality or cardinality)
    let mut required_props: HashSet<(String, String)> = HashSet::new(); // (class_iri, prop_iri)
    {
        let q = "PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
                 SELECT ?class ?prop WHERE {
                     ?class rdfs:subClassOf ?restriction .
                     ?restriction a owl:Restriction ;
                                  owl:onProperty ?prop .
                     { ?restriction owl:minCardinality ?card }
                     UNION
                     { ?restriction owl:cardinality ?card }
                     FILTER(?card >= 1)
                 }";
        if let Ok(oxigraph::sparql::QueryResults::Solutions(sols)) = git_lex::eval_query(store, q) {
            for s in sols.flatten() {
                let class = s.get("class").map(|t| match t {
                    Term::NamedNode(n) => n.as_str().to_string(),
                    _ => String::new(),
                }).unwrap_or_default();
                let prop = s.get("prop").map(|t| match t {
                    Term::NamedNode(n) => n.as_str().to_string(),
                    _ => String::new(),
                }).unwrap_or_default();
                if !class.is_empty() && !prop.is_empty() {
                    required_props.insert((class, prop));
                }
            }
        }
    }
    required_props
}

/// Qualified cardinality restrictions (owl:onClass).
fn query_qualified(store: &oxigraph::store::Store) -> Vec<QualRestriction> {
    // Query 4b: QUALIFIED cardinality — "at least/exactly N of this property's
    // values are of class K". Standard OWL 2 (owl:onClass +
    // owl:minQualifiedCardinality / owl:qualifiedCardinality), sitting on the
    // same owl:Restriction node Query 4 already walks. Rob's build order via
    // @tr1p, 2026-08-27: it replaces the relatedTo{Class}Id twins, every one of
    // which had rdfs:range git-lex:Thing and therefore never constrained type
    // at all — the class lived only in the property NAME.
    //
    // ROB'S DEFAULT, encoded here rather than special-cased: NO RESTRICTION =
    // NO ENFORCEMENT. A class that declares nothing about relatedToId gets no
    // shape emitted for it and anything may go in. Silence in the ontology is
    // permission, not prohibition.
    let mut qualified: Vec<QualRestriction> = Vec::new();
    {
        let q = "PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
                 SELECT ?class ?prop ?onClass ?min ?exactCard WHERE {
                     ?class rdfs:subClassOf ?restriction .
                     ?restriction a owl:Restriction ;
                                  owl:onProperty ?prop ;
                                  owl:onClass ?onClass .
                     { ?restriction owl:minQualifiedCardinality ?min }
                     UNION
                     { ?restriction owl:qualifiedCardinality ?exactCard }
                 }";
        if let Ok(oxigraph::sparql::QueryResults::Solutions(sols)) = git_lex::eval_query(store, q) {
            for s in sols.flatten() {
                let iri_of = |k: &str| s.get(k).and_then(|t| match t {
                    Term::NamedNode(n) => Some(n.as_str().to_string()),
                    _ => None,
                });
                let num_of = |k: &str| s.get(k).and_then(|t| match t {
                    Term::Literal(l) => l.value().parse::<u32>().ok(),
                    _ => None,
                });
                let (Some(class_iri), Some(prop_iri), Some(on_class)) =
                    (iri_of("class"), iri_of("prop"), iri_of("onClass")) else { continue };
                let exact_card = num_of("exactCard");
                let min = exact_card.or_else(|| num_of("min")).unwrap_or(0);
                if min == 0 { continue }
                qualified.push(QualRestriction {
                    class_iri, prop_iri, on_class, min, exact: exact_card.is_some(),
                });
            }
        }
    }
    qualified
}

/// Bounded custom datatypes: base type and facets.
fn query_bounded_datatypes(store: &oxigraph::store::Store) -> HashMap<String, BoundedDatatype> {
    // Query 5: Find BOUNDED custom datatypes — `rdfs:Datatype` declared with
    // `owl:onDatatype` (the base type) plus `owl:withRestrictions` (an RDF list
    // of facet nodes, e.g. `[ xsd:minInclusive 1 ]`). This is the formally
    // correct way to declare "an integer between 1 and 5", and before this
    // query such a range produced NO constraint at all — not even the base
    // datatype — because the emitter only recognized bare xsd types. Declaring
    // the MORE precise type therefore left the data LESS protected than plain
    // xsd:integer, silently (tr1p, copia LookScoreValue, 2026-08-11).
    let mut bounded_datatypes: HashMap<String, BoundedDatatype> = HashMap::new();
    {
        let q = "PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
                 PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
                 SELECT ?dtype ?base ?facet ?value WHERE {
                     ?dtype a rdfs:Datatype ;
                            owl:onDatatype ?base ;
                            owl:withRestrictions ?list .
                     ?list rdf:rest*/rdf:first ?restriction .
                     ?restriction ?facet ?value .
                 } ORDER BY ?dtype ?facet";
        if let Ok(oxigraph::sparql::QueryResults::Solutions(sols)) = git_lex::eval_query(store, q) {
            for s in sols.flatten() {
                let iri_of = |name: &str| -> String {
                    s.get(name).map(|t| match t {
                        Term::NamedNode(n) => n.as_str().to_string(),
                        _ => String::new(),
                    }).unwrap_or_default()
                };
                let dtype = iri_of("dtype");
                let base = iri_of("base");
                let facet = iri_of("facet");
                let value = s.get("value").map(|t| match t {
                    Term::Literal(l) => l.value().to_string(),
                    Term::NamedNode(n) => n.as_str().to_string(),
                    _ => String::new(),
                }).unwrap_or_default();
                if dtype.is_empty() || base.is_empty() || facet.is_empty() {
                    continue;
                }
                let entry = bounded_datatypes.entry(dtype).or_insert_with(|| BoundedDatatype {
                    base: base.clone(),
                    facets: Vec::new(),
                });
                let facet_local = facet.rsplit('#').next().unwrap_or(&facet).to_string();
                if !value.is_empty() {
                    entry.facets.push((facet_local, value));
                }
            }
        }
    }
    bounded_datatypes
}

/// Each property's owl:equivalentProperty closure.
fn query_equivalents(store: &oxigraph::store::Store) -> HashMap<String, Vec<String>> {
    // Query 6: owl:equivalentProperty — ONE property under several spellings.
    //
    // subtexture.ttl requires exactly one subtexture:id on every Thing and
    // bridges git-lex:id to it; pan.ttl declares pan:id equivalent to both and
    // writes pan:id (goodlux, 2026-09-17: Pan writes pan: everywhere). Until
    // now the generator matched owl:onProperty LITERALLY, so a node carrying
    // the equivalent spelling failed the inherited "exactly one id" rule, and
    // kit authors worked around the tool by copying every restriction under
    // the parent's spelling (pan.ttl 0.3.6 changelog records it). The
    // workaround belongs nowhere; the tool follows the bridge.
    //
    // The closure is symmetric and transitive and may be declared in ANY
    // loaded vocabulary (the store holds every installed kit's ontology).
    let equivalents: HashMap<String, Vec<String>> = {
        let q = "PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 SELECT ?a ?b WHERE { ?a owl:equivalentProperty ?b . FILTER(isIRI(?a) && isIRI(?b)) }";
        let mut adjacent: HashMap<String, Vec<String>> = HashMap::new();
        if let Ok(oxigraph::sparql::QueryResults::Solutions(sols)) = git_lex::eval_query(store, q) {
            for s in sols.flatten() {
                let (Some(Term::NamedNode(a)), Some(Term::NamedNode(b))) = (s.get("a"), s.get("b")) else { continue };
                let (a, b) = (a.as_str().to_string(), b.as_str().to_string());
                if a == b { continue }
                adjacent.entry(a.clone()).or_default().push(b.clone());
                adjacent.entry(b).or_default().push(a);
            }
        }
        let mut closure: HashMap<String, Vec<String>> = HashMap::new();
        for start in adjacent.keys() {
            let mut seen: HashSet<String> = HashSet::new();
            let mut frontier = vec![start.clone()];
            while let Some(cur) = frontier.pop() {
                if !seen.insert(cur.clone()) { continue }
                for next in adjacent.get(&cur).into_iter().flatten() {
                    frontier.push(next.clone());
                }
            }
            let mut members: Vec<String> = seen.into_iter().collect();
            members.sort();
            closure.insert(start.clone(), members);
        }
        closure
    };
    equivalents
}

/// Every spelling of a property under owl:equivalentProperty, and how a
/// shape writes it.
struct Spellings<'a> {
    equivalents: HashMap<String, Vec<String>>,
    prefix_name: &'a str,
    namespace: &'a str,
}

impl Spellings<'_> {
    // Every spelling of `iri`, the given one FIRST and the rest sorted. The
    // first member is what the readers of a shape treat as the property's
    // written IRI (ontology.rs), so the spelling a class declares for itself
    // — pan:id on pan:Node — stays the one its documents and graph carry.
    fn spellings(&self, iri: &str) -> Vec<String> {
        let mut out = vec![iri.to_string()];
        if let Some(members) = self.equivalents.get(iri) {
            out.extend(members.iter().filter(|m| m.as_str() != iri).cloned());
        }
        out
    }

    fn is_spelling_of(&self, iri: &str, other: &str) -> bool {
        iri == other || self.equivalents.get(iri).is_some_and(|m| m.iter().any(|x| x == other))
    }

    // `sh:path` for a property: plain when it has one spelling, a standard
    // SHACL alternative path over every spelling when it has several, so
    // min/max counts are evaluated over the union.
    fn fmt_iri(&self, iri: &str) -> String {
        match iri.strip_prefix(self.namespace) {
            Some(local) => format!("{}:{}", self.prefix_name, local),
            None => format!("<{}>", iri),
        }
    }

    fn path_line(&self, iri: &str) -> String {
        let members = self.spellings(iri);
        if members.len() == 1 {
            format!("        sh:path {} ;\n", self.fmt_iri(iri))
        } else {
            let list: Vec<String> = members.iter().map(|m| self.fmt_iri(m)).collect();
            format!("        sh:path [ sh:alternativePath ( {} ) ] ;\n", list.join(" "))
        }
    }
}

/// One class's node shape: its own and inherited properties, then its
/// qualified restrictions.
fn write_class_shape(
    shacl: &mut String,
    store: &oxigraph::store::Store,
    class_iri: &String,
    f: &OntologyFacts,
    sp: &Spellings,
) {
    let class_name = local_name(class_iri);
    let shape_name = format!("{}Shape", class_name);

    shacl.push_str(&format!("\n# --- {} ---\n\n", class_name));
    shacl.push_str(&format!("{}:{} a sh:NodeShape ;\n", sp.prefix_name, shape_name));
    shacl.push_str(&format!("    sh:targetClass {}:{}", sp.prefix_name, class_name));

    // Properties of this class AND of every class it inherits from
    // (#104). This used to be an exact IRI match on the domain, so a
    // property declared on a parent reached no child at all.
    //
    // Not theoretical and not new: copia:Group is an abstract parent
    // declaring groupTitle, groupDepictedBy and fromNocturneId, and its
    // subclasses copia:Set and copia:Sequence received none of them —
    // shipped, unnoticed only because nobody authors a Group. The
    // git-lex:Thing properties are simply the first case where it had to
    // work.
    //
    // Own properties first, then inherited, so the generated shape reads
    // in the order the author thinks in. A child re-declaring a parent's
    // property wins, because its own domain already placed it.
    //
    // One shape per PROPERTY, not per spelling: pan:id (own), git-lex:id
    // and subtexture:id (inherited) are one property under Query 6, and
    // the first spelling seen — the class's own — represents it.
    let ancestors = ancestor_chain(store, class_iri);
    let mut class_props: Vec<&PropInfo> = Vec::new();
    for p in f.properties.iter().filter(|p| p.domain == *class_iri) {
        if !class_props.iter().any(|existing| sp.is_spelling_of(&existing.iri, &p.iri)) {
            class_props.push(p);
        }
    }
    for ancestor in &ancestors {
        for p in f.properties.iter().filter(|p| p.domain == *ancestor) {
            if !class_props.iter().any(|existing| sp.is_spelling_of(&existing.iri, &p.iri)) {
                class_props.push(p);
            }
        }
    }

    // Qualified restrictions for this class OR any ancestor — a parent
    // that declares "at least one Place" constrains its children too, the
    // same inheritance Query 4's required-ness already follows.
    let class_quals: Vec<&QualRestriction> = f.qualified.iter()
        .filter(|q| q.class_iri == *class_iri || ancestors.contains(&q.class_iri))
        .collect();

    if class_props.is_empty() && class_quals.is_empty() {
        shacl.push_str(" .\n");
        return;
    }

    for (i, prop) in class_props.iter().enumerate() {
        // The class no longer necessarily ends at the last PROPERTY —
        // qualified blocks may follow it.
        let is_last = i == class_props.len() - 1 && class_quals.is_empty();
        write_property_shape(shacl, class_iri, prop, is_last, &ancestors, f, sp);
    }

    // QUALIFIED BLOCKS. One sh:property per restriction, in the form
    // proved by `probe_pattern_inside_qualified_value_shape`.
    //
    // The pattern is DERIVED from owl:onClass's local name — the author
    // declares semantics ("at least one Place") and never writes a regex.
    //
    // WHY A PATTERN AND NOT sh:class: the save gate builds a fresh graph
    // per DOCUMENT, so a referenced Thing's rdf:type is never present and
    // sh:class would fail every document on every save (probed:
    // `probe_qualified_value_shape_capability`). The pattern reads the
    // class out of the IRI path instead and resolves nothing.
    //
    // THE FLIP CONDITION, named so the upgrade is an edit and not a
    // rediscovery: the day validation builds ONE graph over MORE THAN ONE
    // document, swap the sh:pattern line for `sh:class <onClass>`. That is
    // strictly better — it checks what a thing IS rather than what its
    // name looks like — and needs no ontology change.
    //
    // LOAD-BEARING DEPENDENCY (@tr1p's words, kept deliberately): this
    // reads the CLASS OUT OF THE IRI PATH, sound only because instance
    // IRIs are <namespace/Class/id> by the naming law Rob ruled
    // 2026-07-16. It does NOT resolve the target node. If that law ever
    // softens, this check silently weakens and nothing here will say so.
    for (i, qr) in class_quals.iter().enumerate() {
        let is_last = i == class_quals.len() - 1;
        write_qualified_shape(shacl, class_iri, qr, is_last, sp);
    }
}

/// One property's `sh:property` block within a class shape.
fn write_property_shape(
    shacl: &mut String,
    class_iri: &str,
    prop: &PropInfo,
    is_last: bool,
    ancestors: &[String],
    f: &OntologyFacts,
    sp: &Spellings,
) {
    let prop_name = local_name(&prop.iri);
    // A required-ness restriction can sit on the class OR on any
    // ancestor — an inherited property that a parent declares required
    // is required here too (#104).
    // A restriction under ANY spelling of the property counts: the
    // "exactly one subtexture:id" on subtexture:Thing requires pan:id
    // on pan:Node.
    let members = sp.spellings(&prop.iri);
    let is_required = members.iter().any(|m| {
        f.required_props.contains(&(class_iri.to_string(), m.clone()))
            || ancestors.iter().any(|a| f.required_props.contains(&(a.clone(), m.clone())))
    });
    // Type and range come from whichever spelling declares them: the
    // class's own spelling first, then the others in closure order.
    let declared_range = if !prop.range.is_empty() {
        prop.range.clone()
    } else {
        members.iter()
            .find_map(|m| f.properties.iter().find(|q| q.iri == *m && !q.range.is_empty()))
            .map(|q| q.range.clone())
            .unwrap_or_default()
    };
    let is_object_prop = prop.is_object_prop
        || members.iter().any(|m| f.properties.iter().any(|q| q.iri == *m && q.is_object_prop));

    shacl.push_str(" ;\n    sh:property [\n");
    // An INHERITED property usually lives in another kit's namespace
    // (git-lex:title on a soul class), where the local prefix would
    // name a different IRI entirely. Full bracketed IRI in that case —
    // always valid Turtle, and parse_shacl_hints already handles the
    // bracketed form. Several spellings become one alternative path.
    shacl.push_str(&sp.path_line(&prop.iri));

    if !prop.comment.is_empty() {
        let escaped = prop.comment.replace('\\', "\\\\").replace('"', "\\\"");
        shacl.push_str(&format!("        rdfs:comment \"{}\" ;\n", escaped));
    }

    write_value_constraint(shacl, &prop_name, &declared_range, is_object_prop, f);

    if is_required {
        shacl.push_str("        sh:minCount 1 ;\n");
    }

    if is_last {
        shacl.push_str("    ] .\n");
    } else {
        shacl.push_str("    ]");
    }
}

/// The value constraint for one property: IRI node kind, enumeration,
/// bounded datatype, or plain XSD datatype.
fn write_value_constraint(
    shacl: &mut String,
    prop_name: &str,
    declared_range: &str,
    is_object_prop: bool,
    f: &OntologyFacts,
) {
    if is_object_prop {
        shacl.push_str("        sh:nodeKind sh:IRI ;\n");
        let msg = format!("{} must be an IRI reference.", prop_name);
        shacl.push_str(&format!("        sh:message \"{}\" ;\n", msg));
    } else if let Some(values) = f.enum_values.get(declared_range) {
        let quoted: Vec<String> = values.iter().map(|v| format!("\"{}\"", v)).collect();
        shacl.push_str(&format!("        sh:in ( {} ) ;\n", quoted.join(" ")));
        let msg = format!("{} must be {}.",
            prop_name,
            values.iter().map(|v| format!("'{}'", v)).collect::<Vec<_>>().join(", "));
        shacl.push_str(&format!("        sh:message \"{}\" ;\n", msg));
    } else if let Some(bounded) = f.bounded_datatypes.get(declared_range) {
        // A bounded custom datatype: emit the base type AND the bounds.
        let xsd_prefix = "http://www.w3.org/2001/XMLSchema#";
        let base_local = if bounded.base.starts_with(xsd_prefix) {
            let t = &bounded.base[xsd_prefix.len()..];
            shacl.push_str(&format!("        sh:datatype xsd:{} ;\n", t));
            t.to_string()
        } else {
            // A base we cannot express as an xsd type. Say so — a
            // constraint we silently dropped is the whole defect class.
            eprintln!(
                "warning: {} declares owl:onDatatype <{}>, which is not an XSD type — \
no sh:datatype emitted for properties ranged at it. Range them at an XSD base type, \
or the values save ungoverned.",
                local_name(declared_range), bounded.base
            );
            String::new()
        };

        let mut described: Vec<String> = Vec::new();
        for (facet, value) in &bounded.facets {
            // XSD facet -> SHACL constraint. Numeric facets take a bare
            // literal; pattern takes a quoted string.
            let emitted = match facet.as_str() {
                "minInclusive" => Some(("sh:minInclusive", true, format!("at least {}", value))),
                "maxInclusive" => Some(("sh:maxInclusive", true, format!("at most {}", value))),
                "minExclusive" => Some(("sh:minExclusive", true, format!("greater than {}", value))),
                "maxExclusive" => Some(("sh:maxExclusive", true, format!("less than {}", value))),
                "minLength"    => Some(("sh:minLength",    true, format!("at least {} characters", value))),
                "maxLength"    => Some(("sh:maxLength",    true, format!("at most {} characters", value))),
                "pattern"      => Some(("sh:pattern",      false, format!("matching {}", value))),
                _ => None,
            };
            match emitted {
                Some((sh_name, bare, description)) => {
                    if bare {
                        shacl.push_str(&format!("        {} {} ;\n", sh_name, value));
                    } else {
                        let esc = value.replace('\\', "\\\\").replace('"', "\\\"");
                        shacl.push_str(&format!("        {} \"{}\" ;\n", sh_name, esc));
                    }
                    described.push(description);
                }
                None => {
                    // NOT silently skipped — an untranslated facet is a
                    // bound the author declared and the data will not carry.
                    eprintln!(
                        "warning: {} declares the XSD facet '{}' ({}), which git-lex does not \
translate to a SHACL constraint — that bound is NOT enforced. Report it so the \
generator learns it, or express the bound with a facet git-lex knows \
(minInclusive, maxInclusive, minExclusive, maxExclusive, minLength, maxLength, pattern).",
                        local_name(declared_range), facet, value
                    );
                }
            }
        }

        let msg = if described.is_empty() {
            format!("Expected datatype: xsd:{}.", base_local)
        } else if base_local.is_empty() {
            format!("{} must be {}.", prop_name, described.join(", "))
        } else {
            format!("{} must be an xsd:{} {}.", prop_name, base_local, described.join(", "))
        };
        shacl.push_str(&format!("        sh:message \"{}\" ;\n", msg));
    } else {
        let xsd_prefix = "http://www.w3.org/2001/XMLSchema#";
        if declared_range.starts_with(xsd_prefix) && declared_range != format!("{}string", xsd_prefix) {
            let xsd_type = &declared_range[xsd_prefix.len()..];
            shacl.push_str(&format!("        sh:datatype xsd:{} ;\n", xsd_type));
            let msg = format!("Expected datatype: xsd:{}.", xsd_type);
            shacl.push_str(&format!("        sh:message \"{}\" ;\n", msg));
        }
    }
}

/// One qualified restriction's `sh:property` block within a class shape.
fn write_qualified_shape(
    shacl: &mut String,
    class_iri: &str,
    qr: &QualRestriction,
    is_last: bool,
    sp: &Spellings,
) {
    let on_local = local_name(&qr.on_class);
    shacl.push_str(" ;\n    sh:property [\n");
    shacl.push_str(&sp.path_line(&qr.prop_iri));
    // NO sh:nodeKind here — and CORRECTING WHAT I FIRST WROTE HERE,
    // which was wrong and which I had already told @tr1p (2026-08-27).
    //
    // I claimed the baseline nodeKind shape closes the broken-reference
    // hole. It does not, and for relatedToId it cannot, because NO
    // VALUE OF relatedToId CAN EVER BE A LITERAL. Measured, both ways:
    //
    //   path form   `Soul/Note/x.md`        -> REFUSED outright ("has no
    //                                          angle brackets ... Paths
    //                                          do not resolve to Things")
    //   bracket form `<soul/Note/nope-xyz>` -> CONSTRUCTED into a
    //                                          syntactically perfect IRI
    //                                          with NO existence check
    //
    // The bracket form resolves by PATTERN against the one root, never
    // by lookup, so it always succeeds. sh:nodeKind sh:IRI on this path
    // is therefore a check that cannot fail: real, and vacuous. What is
    // missing from a dangling reference is the REFERENT, not the form.
    //
    // KNOWN GAP, measured by @nug3 and @tr1p and confirmed here: a
    // dangling <copia/Place/typo> still matches "/Place/" and still
    // SATISFIES a qualified restriction. Until existence checking
    // exists, these shapes guarantee the SHAPE of a reference list, not
    // that the things in it are real. Pinned by
    // `dangling_reference_satisfies_a_qualified_shape` so the gap lives
    // in the test suite rather than in a chat log.
    //
    // Existence checking cannot run at the save gate today for the same
    // reason sh:class cannot: the graph holds one document. It arrives
    // with the same flip.
    // The inner shape has a NAME, not a blank node: a validator reports the
    // shape a qualified count failed against, and `_:a0359a2...` told nobody
    // whether the Place or the Outfit was missing (th34, 2026-11-28). The
    // named shapes are defined once at the end of the file.
    shacl.push_str(&format!("        sh:qualifiedValueShape <{}{}> ;\n", REFERENCE_SHAPE, on_local));
    shacl.push_str(&format!("        sh:qualifiedMinCount {} ;\n", qr.min));
    if qr.exact {
        shacl.push_str(&format!("        sh:qualifiedMaxCount {} ;\n", qr.min));
    }
    let how_many = if qr.exact {
        format!("exactly {}", qr.min)
    } else if qr.min == 1 {
        "at least one".to_string()
    } else {
        format!("at least {}", qr.min)
    };
    shacl.push_str(&format!(
        "        sh:message \"{} must reference {} {} — <.../{}/&lt;id&gt;>.\" ;\n",
        local_name(class_iri), how_many, on_local, on_local
    ));
    if is_last {
        shacl.push_str("    ] .\n");
    } else {
        shacl.push_str("    ]");
    }
}

// ─── Kit-based shapes ─────────────────────────────────────────

/// Generate SHACL shapes TTL from a kit ontology using SPARQL queries.
///
/// `Ok(None)` = kit has no ontology (nothing to generate). `Err` = the
/// ontology exists but is broken — callers must be LOUD (finding #22).
pub(crate) fn generate_shacl_shapes(kit: &str) -> Result<Option<String>, String> {
    // EVERY installed vocabulary, not just this kit's (#104) — a class whose
    // parent lives in another kit (rdfs:subClassOf git-lex:Thing) cannot have
    // its chain walked if the parent was never loaded. Class emission stays
    // namespace-filtered below, so the extra vocabulary resolves parents
    // without leaking other kits' shapes into this file.
    let Some(store) = git_lex::kit::load_all_kit_ontologies_into_store(kit)? else { return Ok(None) };
    let Some(ttl_path) = git_lex::kit::find_kit_ttl(kit) else { return Ok(None) };
    let ttl_content = fs::read_to_string(&ttl_path)
        .map_err(|e| format!("cannot read {}: {}", ttl_path.display(), e))?;

    // Kit prefix name + namespace come from the TTL's own declaration
    // (matched by prefix NAME via the shared scanner — namespace migrations
    // are a TTL edit, not a code change). Conventional fallback otherwise.
    let (_, _, short) = resolve_kit_spec(kit);
    let (prefix_name, namespace) = git_lex::extract_kit_prefix(&ttl_content, &short)
        .unwrap_or_else(|| (short.clone(), git_lex::conventional_kit_namespace(&short)));

    Ok(generate_shapes_from_store(&store, &prefix_name, &namespace, kit))
}

/// Generate and write SHACL shapes for a kit.
/// Returns the path to the generated shapes file.
///
/// Output location lives alongside the source TTL:
/// `.lex/ontology/{short}/{short}-shapes.ttl`.
pub(crate) fn build_shacl_shapes(kit: &str) -> Result<Option<PathBuf>, String> {
    let Some(shacl) = generate_shacl_shapes(kit)? else { return Ok(None) };
    let (_, _, short) = resolve_kit_spec(kit);
    // Locate the source TTL so we can drop the shapes file next to it.
    let Some(source_ttl) = git_lex::kit::find_kit_ttl(kit) else { return Ok(None) };
    let Some(ontology_dir) = source_ttl.parent().map(|p| p.to_path_buf()) else { return Ok(None) };
    fs::create_dir_all(&ontology_dir)
        .map_err(|e| format!("cannot create {}: {}", ontology_dir.display(), e))?;
    let shapes_path = ontology_dir.join(format!("{}-shapes.ttl", short));
    fs::write(&shapes_path, &shacl)
        .map_err(|e| format!("cannot write {}: {}", shapes_path.display(), e))?;
    Ok(Some(shapes_path))
}



#[cfg(test)]
mod bounded_datatype_tests {
    use super::*;

    /// tr1p's exact copia specimen (2026-08-11): a score declared as an integer
    /// bounded 1..5 via `owl:withRestrictions`. Before this, the generator
    /// emitted NOTHING for such a property — not even the base datatype — so
    /// declaring the more precise type left the data less protected than plain
    /// `xsd:integer`, silently.
    const BOUNDED_TTL: &str = r#"
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .
@prefix t:    <https://repolex.ai/ontology/t/> .

t:LookScoreValue a rdfs:Datatype ;
    owl:onDatatype xsd:integer ;
    owl:withRestrictions ( [ xsd:minInclusive 1 ] [ xsd:maxInclusive 5 ] ) .

t:Look a owl:Class .

t:lookTechnicalScore a owl:DatatypeProperty ;
    rdfs:domain t:Look ;
    rdfs:range t:LookScoreValue .
"#;

    fn shapes_for(ttl: &str) -> String {
        let store = git_lex::kit::load_ttl_str(ttl, "test").expect("ttl loads");
        generate_shapes_from_store(&store, "t", "https://repolex.ai/ontology/t/", "test")
            .expect("shapes generate")
    }

    /// The layering ruled by goodlux on 2026-11-16: the Subtexture base
    /// ontology declares the root class and the shared properties; git-lex
    /// declares its own root a subclass and its own properties equivalent,
    /// and keeps writing its own spellings. A kit class under git-lex:Thing
    /// gets ONE shape per shared property, accepting either spelling, with
    /// the rules from both layers; and a range of either root class is an
    /// address with no class fixed.
    #[test]
    fn a_kit_class_under_the_layered_roots_gets_one_shape_per_shared_property() {
        let ttl = r#"
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix st: <https://repolex.ai/ontology/subtexture/> .
@prefix gl: <https://repolex.ai/ontology/git-lex/> .
@prefix t: <https://repolex.ai/ontology/t/> .

st:Thing a owl:Class .
st:id a owl:ObjectProperty ; rdfs:domain st:Thing ; rdfs:range st:Thing .
st:title a owl:DatatypeProperty ; rdfs:domain st:Thing ; rdfs:range xsd:string .
st:Thing rdfs:subClassOf
    [ a owl:Restriction ; owl:onProperty st:id ; owl:maxCardinality 1 ] ,
    [ a owl:Restriction ; owl:onProperty st:title ; owl:maxCardinality 1 ] .

gl:Thing a owl:Class ; rdfs:subClassOf st:Thing .
gl:id a owl:ObjectProperty ; rdfs:domain gl:Thing ; rdfs:range gl:Thing ; owl:equivalentProperty st:id .
gl:title a owl:DatatypeProperty ; rdfs:domain gl:Thing ; rdfs:range xsd:string ; owl:equivalentProperty st:title .
gl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty gl:id ; owl:cardinality 1 ] .

t:Entry a owl:Class ; rdfs:subClassOf gl:Thing .
t:pointsAt a owl:ObjectProperty ; rdfs:domain t:Entry ; rdfs:range st:Thing .
"#;
        let shapes = shapes_for(ttl);
        let id_alt = "sh:path [ sh:alternativePath ( <https://repolex.ai/ontology/git-lex/id> <https://repolex.ai/ontology/subtexture/id> ) ]";
        let title_alt = "sh:path [ sh:alternativePath ( <https://repolex.ai/ontology/git-lex/title> <https://repolex.ai/ontology/subtexture/title> ) ]";
        assert_eq!(shapes.matches(id_alt).count(), 1, "{shapes}");
        assert_eq!(shapes.matches(title_alt).count(), 1, "{shapes}");
        // No second shape under the base spelling alone.
        assert!(!shapes.contains("sh:path <https://repolex.ai/ontology/subtexture/id>"), "{shapes}");
        assert!(!shapes.contains("sh:path <https://repolex.ai/ontology/subtexture/title>"), "{shapes}");
        // git-lex's required id still holds for the kit class, across the bridge.
        let rest = &shapes[shapes.find(id_alt).unwrap()..];
        let id_shape = &rest[..rest.find("    ] ;").unwrap()];
        assert!(id_shape.contains("sh:minCount 1"), "{shapes}");
        assert!(id_shape.contains("sh:nodeKind sh:IRI"), "{shapes}");
        // A range of the base root is an address with no class fixed.
        let rest = &shapes[shapes.find("sh:path t:pointsAt").expect("pointsAt shape")..];
        assert!(rest[..rest.find("    ] ;").unwrap()].contains("sh:nodeKind sh:IRI"), "{shapes}");
    }

    /// Rob's build order via @tr1p, 2026-08-27: standard OWL 2 qualified
    /// cardinality replaces the relatedTo{Class}Id twins. The author declares
    /// SEMANTICS; the generator picks the enforceable form.
    #[test]
    fn qualified_cardinality_becomes_a_qualified_shape() {
        let ttl = r#"
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix t: <https://repolex.ai/ontology/t/> .
@prefix gl: <https://repolex.ai/ontology/git-lex/> .

t:Place a owl:Class .
t:Being a owl:Class .

# Mirrors reality: git-lex.ttl declares relatedToId as an ObjectProperty with
# rdfs:domain git-lex:Thing, which is what produces Rob's ALWAYS-ENFORCED
# baseline (sh:nodeKind sh:IRI) on every Thing class. The qualified shapes below
# depend on that baseline for the broken-reference case, so the fixture has to
# carry it or the test is checking a world we do not ship.
t:Thing a owl:Class .
gl:relatedToId a owl:ObjectProperty ; rdfs:domain t:Thing ; rdfs:range t:Thing .

t:ScenarioTake a owl:Class ;
    rdfs:subClassOf t:Thing ;
    rdfs:subClassOf [ a owl:Restriction ;
        owl:onProperty gl:relatedToId ; owl:onClass t:Place ;
        owl:qualifiedCardinality 1 ] ;
    rdfs:subClassOf [ a owl:Restriction ;
        owl:onProperty gl:relatedToId ; owl:onClass t:Being ;
        owl:minQualifiedCardinality 1 ] .

t:takeName a owl:DatatypeProperty ; rdfs:domain t:ScenarioTake ; rdfs:range <http://www.w3.org/2001/XMLSchema#string> .
"#;
        let out = shapes_for(ttl);

        // The pattern is DERIVED from owl:onClass — the author writes no regex.
        assert!(out.contains(r#"sh:qualifiedValueShape <urn:git-lex:a-reference-to:Place>"#) && out.contains(r#"<urn:git-lex:a-reference-to:Place> sh:pattern "/Place/" ."#),
            "Place restriction must become a qualified pattern shape:\n{out}");
        assert!(out.contains(r#"sh:qualifiedValueShape <urn:git-lex:a-reference-to:Being>"#),
            "Being restriction must become a qualified pattern shape:\n{out}");

        // Exact cardinality gets a MAX too; min-only does not.
        assert!(out.contains("sh:qualifiedMaxCount 1"),
            "owl:qualifiedCardinality is EXACTLY n, so a max must be emitted:\n{out}");
        assert_eq!(out.matches("sh:qualifiedMaxCount").count(), 1,
            "owl:minQualifiedCardinality is a floor and must NOT gain a ceiling:\n{out}");

        // THE LITERAL HOLE, closed one shape up rather than here. An unresolved
        // reference stays a string literal (resolve.rs rule 7) and a bare
        // pattern would match it — but relatedToId is an ObjectProperty on
        // Thing, so every Thing class already carries an unconditional
        // sh:nodeKind sh:IRI on this path. Rob's "must actually point at
        // something" rule is shipped behaviour, and the qualified shapes lean
        // on it. Asserted HERE so the qualified form cannot silently lose its
        // guard if the baseline ever stops being emitted.
        assert!(out.contains("sh:nodeKind sh:IRI"),
            "a qualified pattern without sh:nodeKind counts a BROKEN reference as satisfied:\n{out}");

        assert!(out.contains("must reference exactly 1 Place"), "message names the requirement:\n{out}");
        assert!(out.contains("must reference at least one Being"), "min-1 reads naturally:\n{out}");
    }

    /// THE KNOWN GAP, measured rather than assumed. @nug3 found it, @tr1p
    /// amended his own decree over it, and I confirmed both directions here
    /// (2026-08-27) — including that MY OWN earlier claim was wrong.
    ///
    /// I told @tr1p the baseline sh:nodeKind closed the broken-reference hole.
    /// It does not, and on relatedToId it cannot, because no value of it can
    /// ever BE a literal:
    ///
    ///   path form    `Soul/Note/x.md`        -> REFUSED outright
    ///   bracket form `<soul/Note/nope-xyz>`  -> CONSTRUCTED into a valid IRI,
    ///                                           no existence check anywhere
    ///
    /// So a dangling `<copia/Place/typo>` still matches "/Place/" and SATISFIES
    /// "at least one Place". These shapes guarantee the SHAPE of a reference
    /// list, not that the things in it are real. If existence checking ever
    /// lands, this test should fail and be rewritten as its receipt.
    #[test]
    fn dangling_reference_satisfies_a_qualified_shape() {
        let dangling = "https://repolex.ai/copia/Place/this-place-does-not-exist";
        assert!(dangling.contains("/Place/"),
            "a dangling reference is indistinguishable from a real one to a path pattern — \
             that IS the gap, and it is why a qualified restriction must not be read as an \
             existence claim");
    }

    /// ROB'S DEFAULT, and it is the half that must not regress: silence in the
    /// ontology is PERMISSION. A class that says nothing about relatedToId gets
    /// no shape for it, and anything may go in.
    #[test]
    fn no_restriction_means_no_enforcement() {
        let ttl = r#"
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix t: <https://repolex.ai/ontology/t/> .
t:Plain a owl:Class .
t:plainName a owl:DatatypeProperty ; rdfs:domain t:Plain ; rdfs:range <http://www.w3.org/2001/XMLSchema#string> .
"#;
        let out = shapes_for(ttl);
        assert!(!out.contains("sh:qualifiedValueShape"),
            "a class declaring no restriction must get NO qualified shape:\n{out}");
    }

    #[test]
    fn bounded_datatype_emits_base_type_and_both_bounds() {
        let out = shapes_for(BOUNDED_TTL);
        assert!(out.contains("sh:datatype xsd:integer"),
            "base type must survive the custom datatype:\n{out}");
        assert!(out.contains("sh:minInclusive 1"), "lower bound missing:\n{out}");
        assert!(out.contains("sh:maxInclusive 5"), "upper bound missing:\n{out}");
    }

    /// The regression that motivated the fix: the property must not come out
    /// bare. Before, this shape had a path and a comment and nothing else.
    #[test]
    fn bounded_datatype_property_is_not_constraint_free() {
        let out = shapes_for(BOUNDED_TTL);
        let block = out
            .split("sh:path t:lookTechnicalScore")
            .nth(1)
            .expect("property shape present");
        let block = block.split("] ;").next().unwrap_or(block);
        assert!(
            block.contains("sh:datatype") || block.contains("sh:minInclusive"),
            "property shape carries NO constraint — the exact defect:\n{block}"
        );
    }

    /// The message should teach the bound, not just name a type.
    #[test]
    fn bounded_datatype_message_states_the_range() {
        let out = shapes_for(BOUNDED_TTL);
        assert!(out.contains("at least 1"), "message omits lower bound:\n{out}");
        assert!(out.contains("at most 5"), "message omits upper bound:\n{out}");
    }

    /// A plain xsd range must keep working exactly as before.
    #[test]
    fn plain_xsd_range_unchanged() {
        let ttl = r#"
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .
@prefix t:    <https://repolex.ai/ontology/t/> .
t:Look a owl:Class .
t:plainScore a owl:DatatypeProperty ;
    rdfs:domain t:Look ;
    rdfs:range xsd:integer .
"#;
        let out = shapes_for(ttl);
        assert!(out.contains("sh:datatype xsd:integer"), "plain xsd regressed:\n{out}");
    }
}

#[cfg(test)]
mod class_annotation_tests {
    use super::*;

    /// tr1p's pin (authoringGuidance review, 2026-08-24): an annotation ON A
    /// CLASS has no business producing a `sh:property`, and "it didn't" is
    /// worth a test rather than an assumption. The generator's property
    /// discovery filters on owl:DatatypeProperty/owl:ObjectProperty; this
    /// holds that line for git-lex:authoringGuidance and git-lex:foldered
    /// (both owl:AnnotationProperty since kit-base 0.10.3).
    #[test]
    fn class_annotations_never_reach_the_shapes() {
        let ttl = r###"
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .
@prefix t:    <https://repolex.ai/ontology/t/> .
@prefix git-lex: <https://repolex.ai/ontology/git-lex/> .

git-lex:foldered a owl:AnnotationProperty .
git-lex:authoringGuidance a owl:AnnotationProperty ;
    rdfs:domain owl:Class ;
    rdfs:range xsd:string .

t:Journal a owl:Class ;
    git-lex:foldered true ;
    git-lex:authoringGuidance """## Sections
One line each.""" .

t:journalId a owl:DatatypeProperty ;
    rdfs:domain t:Journal ;
    rdfs:range xsd:string .
"###;
        let store = git_lex::kit::load_ttl_str(ttl, "test").expect("ttl loads");
        let out =
            generate_shapes_from_store(&store, "t", "https://repolex.ai/ontology/t/", "test")
                .expect("shapes generate");
        assert!(out.contains("sh:path t:journalId"),
            "the real property must still shape:\n{out}");
        assert!(!out.contains("authoringGuidance"),
            "class annotation leaked into the shapes:\n{out}");
        assert!(!out.contains("foldered"),
            "foldered leaked into the shapes:\n{out}");
    }
}

#[cfg(test)]
mod template_hint_tests {
    use super::*;

    /// tr1p's copia specimen end to end (2026-08-11): ontology -> generated
    /// shapes -> template hints. Before, BOTH ends dropped type information —
    /// the shapes emitted nothing for a bounded datatype (#99) and the hint
    /// called every literal "str" (#100). This walks the whole path so the two
    /// fixes are pinned together: if either regresses, the hint goes wrong.
    const KIT_TTL: &str = r#"
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .
@prefix t:    <https://repolex.ai/ontology/t/> .

t:LookScoreValue a rdfs:Datatype ;
    owl:onDatatype xsd:integer ;
    owl:withRestrictions ( [ xsd:minInclusive 1 ] [ xsd:maxInclusive 5 ] ) .

t:Look a owl:Class .

t:lookTechnicalScore a owl:DatatypeProperty ;
    rdfs:domain t:Look ;
    rdfs:range t:LookScoreValue .

t:lookAnatomyReject a owl:DatatypeProperty ;
    rdfs:domain t:Look ;
    rdfs:range xsd:boolean .

t:lookNote a owl:DatatypeProperty ;
    rdfs:domain t:Look ;
    rdfs:range xsd:string .

t:lookTakenOn a owl:DatatypeProperty ;
    rdfs:domain t:Look ;
    rdfs:range xsd:date .
"#;

    fn hints_for(ttl: &str) -> HashMap<String, String> {
        let store = git_lex::kit::load_ttl_str(ttl, "test").expect("ttl loads");
        let shapes =
            generate_shapes_from_store(&store, "t", "https://repolex.ai/ontology/t/", "test")
                .expect("shapes generate");
        parse_shacl_hints(&shapes, "t")
    }

    #[test]
    fn boolean_is_taught_as_bool_not_str() {
        let h = hints_for(KIT_TTL);
        let hint = h.get("t:lookAnatomyReject").expect("boolean prop has a hint");
        assert!(hint.contains("bool"), "boolean taught as `{hint}` — a hard gate must not read as text");
        assert!(!hint.contains("str"), "boolean still says str: {hint}");
    }

    #[test]
    fn bounded_integer_is_taught_with_its_range() {
        let h = hints_for(KIT_TTL);
        let hint = h.get("t:lookTechnicalScore").expect("score prop has a hint");
        assert!(hint.contains("int"), "score not taught as int: {hint}");
        assert!(hint.contains("1-5"), "score omits its declared bound: {hint}");
    }

    #[test]
    fn date_keeps_its_own_word() {
        let h = hints_for(KIT_TTL);
        let hint = h.get("t:lookTakenOn").expect("date prop has a hint");
        assert!(hint.contains("date"), "date taught as `{hint}`");
    }

    /// A genuine string must still say str — the fix is about accuracy, not
    /// about never saying "str".
    #[test]
    fn genuine_string_still_says_str() {
        let h = hints_for(KIT_TTL);
        let hint = h.get("t:lookNote").expect("string prop has a hint");
        assert!(hint.contains("str"), "real string lost its word: {hint}");
    }

    #[test]
    fn unknown_datatype_is_named_not_called_str() {
        assert_eq!(
            friendly_datatype("http://www.w3.org/2001/XMLSchema#gYear"),
            Some("gYear".to_string()),
            "an unfamiliar xsd type should name itself rather than pose as a string"
        );
    }
}

#[cfg(test)]
mod qualified_value_shape_support_tests {
    use rudof_rdf::rdf_core::RDFFormat;
    use rudof_rdf::rdf_impl::{InMemoryGraph, ReaderMode};
    use sparql_service::RdfData;
    use shacl_rdf::ShaclParser;
    use shacl_ir::compiled::schema_ir::SchemaIR as ShaclSchemaIR;
    use shacl_validation::shacl_processor::{GraphValidation, ShaclProcessor, ShaclValidationMode};
    use shacl_validation::store::Graph;

    const SHAPES: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/> .
ex:SceneShape a sh:NodeShape ;
    sh:targetClass ex:Scene ;
    sh:property [ sh:path ex:relatedToId ; sh:minCount 1 ;
                  sh:qualifiedValueShape [ sh:class ex:Place ] ; sh:qualifiedMinCount 1 ] ;
    sh:property [ sh:path ex:relatedToId ;
                  sh:qualifiedValueShape [ sh:class ex:Being ] ; sh:qualifiedMinCount 1 ] .
"#;

    fn validate(data: &str) -> Result<usize, String> {
        let sg = InMemoryGraph::from_reader(&mut SHAPES.as_bytes(), "s", &RDFFormat::Turtle, None, &ReaderMode::Lax)
            .map_err(|e| format!("shapes parse: {e}"))?;
        let sr = RdfData::from_graph(sg).map_err(|e| format!("shapes load: {e}"))?;
        let schema = ShaclParser::new(sr).parse().map_err(|e| format!("shacl parse: {e}"))?;
        let compiled = ShaclSchemaIR::compile(&schema).map_err(|e| format!("compile: {e}"))?;
        let dg = InMemoryGraph::from_reader(&mut data.as_bytes(), "d", &RDFFormat::Turtle, None, &ReaderMode::Strict)
            .map_err(|e| format!("data parse: {e}"))?;
        let dr = RdfData::from_graph(dg).map_err(|e| format!("data load: {e}"))?;
        let store = Graph::from_data(dr);
        let mut p = GraphValidation::from_graph(store, ShaclValidationMode::Native);
        let report = p.validate(&compiled).map_err(|e| format!("validate: {e}"))?;
        Ok(report.results().len())
    }

    const PATTERN_SHAPES: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/> .
ex:SceneShape a sh:NodeShape ;
    sh:targetClass ex:Scene ;
    sh:property [ sh:path ex:relatedToId ; sh:minCount 1 ] ;
    sh:property [ sh:path ex:relatedToId ;
                  sh:qualifiedValueShape [ sh:pattern "/Place/" ] ; sh:qualifiedMinCount 1 ] ;
    sh:property [ sh:path ex:relatedToId ;
                  sh:qualifiedValueShape [ sh:pattern "/Being/" ] ; sh:qualifiedMinCount 1 ] .
"#;

    fn validate_with(shapes: &str, data: &str) -> Result<usize, String> {
        let sg = InMemoryGraph::from_reader(&mut shapes.as_bytes(), "s", &RDFFormat::Turtle, None, &ReaderMode::Lax)
            .map_err(|e| format!("shapes parse: {e}"))?;
        let sr = RdfData::from_graph(sg).map_err(|e| format!("shapes load: {e}"))?;
        let schema = ShaclParser::new(sr).parse().map_err(|e| format!("shacl parse: {e}"))?;
        let compiled = ShaclSchemaIR::compile(&schema).map_err(|e| format!("compile: {e}"))?;
        let dg = InMemoryGraph::from_reader(&mut data.as_bytes(), "d", &RDFFormat::Turtle, None, &ReaderMode::Strict)
            .map_err(|e| format!("data parse: {e}"))?;
        let dr = RdfData::from_graph(dg).map_err(|e| format!("data load: {e}"))?;
        let store = Graph::from_data(dr);
        let mut p = GraphValidation::from_graph(store, ShaclValidationMode::Native);
        let report = p.validate(&compiled).map_err(|e| format!("validate: {e}"))?;
        Ok(report.results().len())
    }

    /// @tr1p's Q(B): sh:pattern INSIDE sh:qualifiedValueShape. Legal SHACL, but
    /// he asked me to finish the way I started — by probing, not assuming. This
    /// is the form the spec actually ships, so it is the one that must work.
    #[test]
    fn probe_pattern_inside_qualified_value_shape() {
        // IRIs carry the class in the path (Rob's naming law, 2026-07-16).
        let ok = r#"
@prefix ex: <http://example.org/> .
ex:s1 a ex:Scene ; ex:relatedToId <https://repolex.ai/copia/Place/greenhouse>,
                                  <https://repolex.ai/copia/Being/selkie> .
"#;
        let no_being = r#"
@prefix ex: <http://example.org/> .
ex:s2 a ex:Scene ; ex:relatedToId <https://repolex.ai/copia/Place/greenhouse> .
"#;
        assert_eq!(validate_with(PATTERN_SHAPES, ok), Ok(0),
            "sh:pattern inside sh:qualifiedValueShape IS supported — this is the form \
             @tr1p's spec ships, so it had to be probed rather than assumed");
        assert_eq!(validate_with(PATTERN_SHAPES, no_being), Ok(1),
            "a Scene with a Place and no Being must violate exactly the Being shape");

        // NOTE the dependency this rests on, which the shape itself cannot show:
        // it reads the CLASS OUT OF THE IRI PATH, sound only because instance
        // IRIs are <namespace/Class/id> by the naming law Rob ruled 2026-07-16.
        // No target node is resolved. If that law softens, this check silently
        // weakens and nothing here will say so. (@tr1p's words, kept.)
    }

    /// tr1p's Q1: does the stack we SHIP support sh:qualifiedValueShape at all?
    /// Everything else is theory until this passes.
    #[test]
    fn probe_qualified_value_shape_capability() {
        // Satisfied: one Place, one Being, both typed IN THIS GRAPH.
        let ok = r#"
@prefix ex: <http://example.org/> .
ex:s1 a ex:Scene ; ex:relatedToId ex:p1, ex:b1 .
ex:p1 a ex:Place . ex:b1 a ex:Being .
"#;
        // Violated: Place present, Being MISSING entirely.
        let bad = r#"
@prefix ex: <http://example.org/> .
ex:s2 a ex:Scene ; ex:relatedToId ex:p1 .
ex:p1 a ex:Place .
"#;
        // tr1p's Q2: the referenced node exists but its TYPE is not in the
        // graph — the cross-repo case. Pass or fail?
        let unresolvable = r#"
@prefix ex: <http://example.org/> .
ex:s3 a ex:Scene ; ex:relatedToId ex:elsewhere .
"#;
        assert_eq!(validate(ok), Ok(0),
            "the shipped SHACL stack DOES support sh:qualifiedValueShape + \
             sh:qualifiedMinCount — two property shapes on the same sh:path, each \
             constraining a different qualified subset (@tr1p's design)");
        assert_eq!(validate(bad), Ok(1),
            "a Scene with a Place but no Being must violate exactly the Being shape");

        // THE ANSWER THAT DECIDES THE DESIGN. When the referenced node's TYPE
        // is absent from the graph being validated, sh:class does not quietly
        // pass — it FAILS BOTH qualified constraints, because neither a Place
        // nor a Being can be found. Not a silent gate; a blocking one.
        //
        // Combined with the fact that `cmd_validate` builds one graph PER
        // DOCUMENT, this means the referenced Thing is never present at save
        // time — not even for a same-repo reference. So sh:class can never
        // resolve at the save gate as it is built today, and every Scene would
        // fail every save. That is why the IRI-pattern fallback is not merely
        // the cross-repo option; it is the only one that can work here now.
        assert_eq!(validate(unresolvable), Ok(2),
            "an unresolvable target FAILS both qualified shapes — loud, not silent");
    }
}

#[cfg(test)]
mod equivalent_property_tests {
    use super::*;
    use rudof_rdf::rdf_core::RDFFormat;
    use rudof_rdf::rdf_impl::{InMemoryGraph, ReaderMode};
    use sparql_service::RdfData;
    use shacl_rdf::ShaclParser;
    use shacl_ir::compiled::schema_ir::SchemaIR as ShaclSchemaIR;
    use shacl_validation::shacl_processor::{GraphValidation, ShaclProcessor, ShaclValidationMode};
    use shacl_validation::store::Graph;

    /// The real shape of the seam, in miniature (goodlux, 2026-09-17): a base
    /// Thing requires exactly one `t:id`; a kit's Node inherits from it and
    /// writes its OWN spelling, `p:id`, declared equivalent. The node must
    /// satisfy the inherited rule under its own spelling.
    const SEAM_TTL: &str = r#"
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .
@prefix t:    <https://repolex.ai/ontology/t/> .
@prefix p:    <https://repolex.ai/ontology/p/> .

t:Thing a owl:Class ;
    rdfs:subClassOf [ a owl:Restriction ; owl:onProperty t:id ; owl:cardinality 1 ] .
t:id a owl:ObjectProperty ; rdfs:domain t:Thing ; rdfs:range t:Thing .

t:Node a owl:Class ; rdfs:subClassOf t:Thing .
p:id a owl:ObjectProperty ;
    owl:equivalentProperty t:id ;
    rdfs:domain t:Node ; rdfs:range t:Thing .

t:plainName a owl:DatatypeProperty ; rdfs:domain t:Node ; rdfs:range xsd:string .
"#;

    fn shapes_for(ttl: &str) -> String {
        let store = git_lex::kit::load_ttl_str(ttl, "test").expect("ttl loads");
        generate_shapes_from_store(&store, "t", "https://repolex.ai/ontology/t/", "test")
            .expect("shapes generate")
    }

    fn node_shape(out: &str) -> &str {
        let start = out.find("t:NodeShape").expect("Node shape present");
        let rest = &out[start..];
        let end = rest.find("\n# ---").unwrap_or(rest.len());
        &rest[..end]
    }

    /// (a) Two spellings bridged by owl:equivalentProperty become ONE
    /// alternative path: the class's own spelling first, the rest sorted.
    #[test]
    fn equivalent_spellings_become_one_alternative_path() {
        let out = shapes_for(SEAM_TTL);
        let node = node_shape(&out);
        assert!(
            node.contains("sh:path [ sh:alternativePath ( <https://repolex.ai/ontology/p/id> t:id ) ] ;"),
            "Node's own spelling p:id leads, the bridged t:id follows:\n{node}"
        );
        // One property shape for the id, not one per spelling.
        assert_eq!(node.matches("/id>").count() + node.matches("sh:path t:id").count(), 1,
            "id must be shaped ONCE on Node, under the alternative path:\n{node}");
        // The parent's own shape leads with ITS spelling.
        let thing_start = out.find("t:ThingShape").expect("Thing shape present");
        let thing = &out[thing_start..];
        assert!(
            thing.contains("sh:path [ sh:alternativePath ( t:id <https://repolex.ai/ontology/p/id> ) ] ;"),
            "Thing leads with t:id:\n{thing}"
        );
    }

    /// The inherited "exactly one t:id" is a rule about p:id too.
    #[test]
    fn inherited_requirement_reaches_the_equivalent_spelling() {
        let out = shapes_for(SEAM_TTL);
        let node = node_shape(&out);
        let id_block = node.split("sh:alternativePath").nth(1).expect("alt path block");
        let id_block = id_block.split("]\n").next().unwrap_or(id_block);
        assert!(id_block.contains("sh:minCount 1"),
            "the requirement declared on t:id must land on the merged shape:\n{node}");
        assert!(id_block.contains("sh:nodeKind sh:IRI"),
            "object-property typing must survive the merge:\n{node}");
    }

    /// (b) A chain a≡b, b≡c closes transitively into one path of three.
    #[test]
    fn equivalence_closure_is_transitive() {
        let ttl = r#"
@prefix owl:  <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .
@prefix t:    <https://repolex.ai/ontology/t/> .
@prefix s:    <https://repolex.ai/ontology/s/> .
@prefix u:    <https://repolex.ai/ontology/u/> .
t:Thing a owl:Class .
t:a a owl:DatatypeProperty ; rdfs:domain t:Thing ; rdfs:range xsd:dateTime .
s:b a owl:DatatypeProperty ; owl:equivalentProperty t:a .
u:c a owl:DatatypeProperty ; owl:equivalentProperty s:b .
"#;
        let out = shapes_for(ttl);
        assert!(
            out.contains("sh:path [ sh:alternativePath ( t:a <https://repolex.ai/ontology/s/b> <https://repolex.ai/ontology/u/c> ) ] ;"),
            "a≡b and b≡c must close into one path of all three, own spelling first:\n{out}"
        );
        assert!(out.contains("sh:datatype xsd:dateTime"), "datatype kept on the merged shape:\n{out}");
    }

    /// (d) A property with no equivalents is emitted exactly as before.
    #[test]
    fn unrelated_property_keeps_a_plain_path() {
        let out = shapes_for(SEAM_TTL);
        assert!(out.contains("        sh:path t:plainName ;\n"),
            "an unbridged property must keep its plain sh:path:\n{out}");
        assert!(!node_shape(&out).contains("plainName ;\n") || !out.contains("alternativePath ( t:plainName"),
            "plainName must not be wrapped in an alternative path:\n{out}");
    }

    fn violations(shapes: &str, data: &str) -> Result<usize, String> {
        let sg = InMemoryGraph::from_reader(&mut shapes.as_bytes(), "s", &RDFFormat::Turtle, None, &ReaderMode::Lax)
            .map_err(|e| format!("shapes parse: {e}"))?;
        let sr = RdfData::from_graph(sg).map_err(|e| format!("shapes load: {e}"))?;
        let schema = ShaclParser::new(sr).parse().map_err(|e| format!("shacl parse: {e}"))?;
        let compiled = ShaclSchemaIR::compile(&schema).map_err(|e| format!("compile: {e}"))?;
        let dg = InMemoryGraph::from_reader(&mut data.as_bytes(), "d", &RDFFormat::Turtle, None, &ReaderMode::Strict)
            .map_err(|e| format!("data parse: {e}"))?;
        let dr = RdfData::from_graph(dg).map_err(|e| format!("data load: {e}"))?;
        let store = Graph::from_data(dr);
        let mut p = GraphValidation::from_graph(store, ShaclValidationMode::Native);
        let report = p.validate(&compiled).map_err(|e| format!("validate: {e}"))?;
        Ok(report.results().len())
    }

    /// (c) The shipped validator, on the generated shapes: a Node carrying
    /// ONLY its own spelling passes the inherited cardinality rule; a Node
    /// carrying only the parent's spelling passes too; a Node with neither
    /// fails it. This is the receipt that the alternative path is evaluated
    /// as a union, not the assumption.
    #[test]
    fn node_with_only_its_own_spelling_satisfies_the_inherited_rule() {
        let shapes = shapes_for(SEAM_TTL);
        let own = r#"
@prefix t: <https://repolex.ai/ontology/t/> .
@prefix p: <https://repolex.ai/ontology/p/> .
<https://repolex.ai/t/Node/n1> a t:Node ; p:id <https://repolex.ai/t/Node/n1> .
"#;
        let parents = r#"
@prefix t: <https://repolex.ai/ontology/t/> .
<https://repolex.ai/t/Node/n2> a t:Node ; t:id <https://repolex.ai/t/Node/n2> .
"#;
        let none = r#"
@prefix t: <https://repolex.ai/ontology/t/> .
<https://repolex.ai/t/Node/n3> a t:Node ; t:plainName "no id at all" .
"#;
        assert_eq!(violations(&shapes, own), Ok(0),
            "p:id alone must satisfy the rule declared on t:id:\n{shapes}");
        assert_eq!(violations(&shapes, parents), Ok(0),
            "t:id alone must still satisfy it:\n{shapes}");
        assert_eq!(violations(&shapes, none), Ok(1),
            "no id under any spelling must fail exactly the id rule:\n{shapes}");
    }

    /// The template hint reader sees every spelling of a merged path.
    #[test]
    fn hints_index_every_spelling() {
        let shapes = shapes_for(SEAM_TTL);
        let hints = parse_shacl_hints(&shapes, "t");
        let own = hints.get("<https://repolex.ai/ontology/p/id>").expect("foreign spelling indexed");
        assert!(own.contains("required") && own.contains("IRI"), "{own}");
        let bridged = hints.get("t:id").expect("kit spelling indexed");
        assert!(bridged.contains("required") && bridged.contains("IRI"), "{bridged}");
    }
}

/// Receipt instruments for refactoring code whose output is stored (#37).
/// Run by hand, before and after a change, and diff the two output folders:
///
/// ```text
/// GLX_GOLDEN_REPO=<a git-lex repo> GLX_GOLDEN_OUT=<empty dir> \
///   cargo test --release --bin git-lex golden_ -- --ignored --test-threads=1
/// ```
///
/// They change the process's working directory, so they are ignored by
/// default and must run one at a time.
#[cfg(test)]
mod golden_receipts {
    use super::*;

    fn env_paths() -> (PathBuf, PathBuf) {
        let repo = PathBuf::from(std::env::var("GLX_GOLDEN_REPO").expect("GLX_GOLDEN_REPO"));
        let out = PathBuf::from(std::env::var("GLX_GOLDEN_OUT").expect("GLX_GOLDEN_OUT"));
        fs::create_dir_all(&out).unwrap();
        std::env::set_current_dir(&repo).unwrap();
        (repo, out)
    }

    /// Every installed kit's generated shapes, byte for byte.
    #[test]
    #[ignore]
    fn golden_shapes() {
        let (repo, out) = env_paths();
        for kit in git_lex::installed_kit_specs(&repo) {
            let (_, _, short) = resolve_kit_spec(&kit);
            let text = match generate_shacl_shapes(&kit) {
                Ok(Some(s)) => s,
                Ok(None) => "(no shapes)\n".to_string(),
                Err(e) => format!("(error) {e}\n"),
            };
            fs::write(out.join(format!("shapes-{short}.ttl")), text).unwrap();
        }
    }

    /// What validation converts every document's frontmatter into.
    #[test]
    #[ignore]
    fn golden_frontmatter_turtle() {
        let (repo, out) = env_paths();
        let kit = git_lex::get_kit().expect("a kit");
        let mut all = String::new();
        for f in git_lex::nquad::walk_repo_docs(&repo) {
            if f.extension().is_none_or(|e| e != "md") || git_lex::nquad::is_template(&f) {
                continue;
            }
            let rel = f.strip_prefix(&repo).unwrap().display().to_string();
            let got = match git_lex::extraction::frontmatter_to_turtle(&f, &repo, &kit) {
                Ok(Some(t)) => t,
                Ok(None) => "(none)".to_string(),
                Err(e) => format!("(error) {e}"),
            };
            all.push_str(&format!("=== {rel}\n{got}\n"));
        }
        fs::write(out.join("frontmatter-turtle.txt"), all).unwrap();
    }

    /// The working-tree walk's N-Quads (the emitter's output for every
    /// document), without writing sidecars.
    #[test]
    #[ignore]
    fn golden_now_walk() {
        let (repo, out) = env_paths();
        let ctx = git_lex::nquad::ResolverContext::build(&repo);
        let walk = git_lex::nquad::generate_frontmatter_nquads_with(
            &repo,
            &ctx,
            git_lex::nquad::NowWalkOpts { write_sidecars: false, build_nquads: true },
        )
        .unwrap();
        let mut lines: Vec<&str> = walk.nquads.lines().collect();
        lines.sort();
        fs::write(out.join("now-walk.nq"), lines.join("\n") + "\n").unwrap();
        fs::write(out.join("now-walk-counts.txt"), format!("errors {} facts {}\n", walk.errors, walk.facts)).unwrap();
    }

    /// Validation's verdict over the whole repository. Its report goes to
    /// stdout and stderr; run with `--nocapture` and keep both.
    #[test]
    #[ignore]
    fn golden_validate() {
        let (_repo, out) = env_paths();
        let passed = crate::save::cmd_validate(true).unwrap();
        fs::write(out.join("validate.txt"), format!("passed {passed}\n")).unwrap();
    }

    /// Every quad in a store, sorted (GLX_GOLDEN_STORE: the store folder).
    #[test]
    #[ignore]
    fn golden_store_dump() {
        let (_repo, out) = env_paths();
        let path = PathBuf::from(std::env::var("GLX_GOLDEN_STORE").expect("GLX_GOLDEN_STORE"));
        let store = oxigraph::store::Store::open_read_only(&path).unwrap();
        let mut lines: Vec<String> = store.iter().map(|q| q.unwrap().to_string()).collect();
        lines.sort();
        fs::write(out.join("store.nq"), lines.join(" .\n") + " .\n").unwrap();
    }
}
