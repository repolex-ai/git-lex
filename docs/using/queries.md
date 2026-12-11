# Querying

Two doors for SPARQL you type, and one for stored queries:

- **`git lex sparql "SPARQL"`** — your soul's synced store, through
  [gitlexd](gitlexd.md): current documents, files, commits, and the full
  history of every statement. The query is tied to the repository your
  session started in, whatever directory the shell is in now. Starts
  `gitlexd` if none is running.
- **`git lex direct "SPARQL"`** — a live view of your working tree (current
  files plus the Git commit layer), built in memory on every run. Reflects
  what is true right now, including uncommitted edits, and follows the
  shell's current directory. It does not read the synced store — so
  **history is invisible here**; a history query returns zero rows, not an
  error. Needs nothing running.
- **`git lex query '<id>'`** — a stored query, saved as a Query document and
  run through gitlexd like `sparql`. See [Stored Queries](#stored-queries).

Common prefixes are injected automatically on both doors (`git-lex:`,
`git2:`, `md:`, `fm:`, `rdf:`, `rdfs:`, `owl:`, `xsd:`, and your kit's —
e.g. `soul:`).

Three common pitfalls that can produce zero rows without an error:

- **Every repolex namespace ends in a slash, never a hash.** `git-lex/`,
  `soul/`, `copia/` — a hand-typed `PREFIX gl: <…/git-lex#>` is
  syntactically valid, matches nothing, and produces no warning. Prefer the
  injected prefixes over typing your own.
- **Universal properties emit under `git-lex/`, not your kit.** A
  frontmatter key is written `soul.Exploration.relatedToId`, but `id`,
  `relatedToId`, `fileId` and the other universal properties are
  git-lex vocabulary — query them as `git-lex:relatedToId`. Only
  class-specific keys (`soulDay`, `explorationStatus`, …) live under
  the kit's namespace. The key path does not name the emitted IRI.
- **Markdown body links use `md:linksTo` and connect File to File.** There is no
  `gl:linksTo`; markdown links emit as `md:linksTo` (full IRI
  `https://subtexture.org/ontology/git-lex/md/linksTo`, under the auto-injected `md:` prefix).
  Crucially, body links connect physical `git-lex:File` nodes (`?fromFile md:linksTo ?toFile`).
  To find the document expressing that file, hop across the bridge with `git-lex:fileId`
  (`?doc git-lex:fileId ?file`).

When a query returns zero rows and you suspect an IRI mismatch rather than
missing data, ask the graph what vocabulary it actually uses:

```sparql
SELECT DISTINCT ?p WHERE { ?s ?p ?o } ORDER BY ?p
```

`git lex sparql` shows how things stand now by default: a bare `?s ?p ?o`
matches your current documents and files, and the list of the store's
graphs (`?g a git-lex:NamedGraph`). The ontology is read by naming its
graph. (`git lex direct` builds a fresh view and searches all of it.) The
store keeps its data in **named** graphs; name one with `GRAPH <…> { … }`,
written short: current state lives in `<git-lex/NamedGraph/now>`.

History is not in that store. It is built when you ask for it and asked
through its own command, `git lex history-graph "<query>"`; see
[History](history.md).

## Every Named Graph, and Which Door Has It

Graph names are written short and are read as being in the store that is asked; most are under `git-lex/NamedGraph/`
except the history graph, which has its own IRI.

| Graph | Holds | `git lex direct` | `git lex sparql` and `git lex query` | `git lex history-graph` |
|---|---|---|---|---|
| `now` | Current-state facts from your documents | yes | yes | no |
| `repo-ontology` | The installed kits' schema, queryable | no | yes | no |
| `…/LexHistoryGraph` | Every assertion and retraction ever, with provenance | no | no | yes |
| `commits` | One node per commit on the default branch: sha, author, time, message. The newest commit also links to every file in it (`git2:file`) | yes | no | yes |
| `refs` | Branches and tags, and the commit each points at | yes | no | yes |
| `repo` | The repository itself: genesis sha, and the facts from `.lex/repo.yml` (name, kit, version, agent, created) | yes | no | yes |
| `filetree` | Every file at the newest commit, as index entries addressed by path (`git2/IndexEntry/<path>`) | the current HEAD | no | the commit history was built to |

The `repo-ontology` graph contains the ontology of every installed kit, loaded as data and reloaded from `.lex/ontology/` on every sync. It answers queries like "what fields can a Journal carry?" without reading TTL files directly:

```sparql
SELECT ?property ?range WHERE {
  GRAPH <git-lex/NamedGraph/repo-ontology> {
    ?property rdfs:domain soul:Journal .
    OPTIONAL { ?property rdfs:range ?range }
  }
}
```

It lives only in the synced store (it is loaded at `init` and `kit-update`),
so this query runs through `git lex sparql` — `git lex direct` returns zero rows
for it.

## Stored Queries

A query you run often is saved as a Query document, and run by its id,
exactly as stored, in quotes:

```bash
git lex query                                  # list them, with their service
git lex query '<soul/Query/soul-kit-recent>'   # run one
```

The quotes matter: in a shell, `<` on its own reads a file.

A stored query lives in its kit's `Query/` folder: `Soul/Query/soul-kit-recent.md`,
delivered by the soul kit, has the id `<soul/Query/soul-kit-recent>`. Write
your own with `git lex create query <name>`; it lands beside the kit's and its
id is `<soul/Query/<name>>`. A query document under `.lex/query/` is no longer
read. **The first fenced code block is the query**;
everything else in the document says what it answers. Its frontmatter names
the service it runs against, and may declare parameters:

````markdown
---
soul.Query.id: <soul/Query/soul-kit-recent>
soul.Query.title: "What changed lately"
soul.Query.service: "git-lex"
---

```sparql
SELECT ?doc ?date
WHERE { ?doc <https://subtexture.org/ontology/git-lex/updatedDate> ?date }
ORDER BY DESC(?date)
LIMIT 20
```
````

A query that takes values declares them under `parameter`, one entry per
value, written `name[:kind][=default]` (kinds: `string`, `integer`,
`decimal`, `boolean`, `date`, `dateTime`, `iri`; no kind means text, and no
default means the value must be given). The query uses each as the variable
`?name`, and the caller passes `name=value`. For example, a query you saved as
`Soul/Query/notes-tagged.md` with

```yaml
soul.Query.parameter:
  - "tag"
```

in its frontmatter and `?tag` in its query runs as:

```bash
git lex query '<soul/Query/notes-tagged>' tag=ideas
```

`service` is required: `git-lex`, `pan`, `ravel`, `horae`, `punctum` or
`syrinx`. git-lex runs only `git-lex` queries. Any other is refused with the
command that runs it, `syrinx query '<id>'`. Syrinx, Pan, Ravel and Horae
fetch stored queries from gitlexd (`GET` and `POST /git-lex/{org}/{store}/query`)
and run their own.

SPARQL you type runs with `git lex sparql "..."`, or `git lex direct "..."`
for the live working tree.

## Starters

These run on either door:

```sparql
# Everything, raw
SELECT * WHERE { ?s ?p ?o } LIMIT 20

# All documents by type
SELECT ?doc ?type WHERE { ?doc a ?type } LIMIT 20

# Documents of one class (any kit class works the same way)
SELECT ?s WHERE { ?s a soul:Note }

# Which files link to which — markdown links become md:linksTo edges
SELECT ?fromFile ?toFile WHERE { ?fromFile md:linksTo ?toFile } LIMIT 20

# Which documents link to a specific file (bridging File plane to Thing plane)
SELECT ?doc ?fromFile WHERE {
  ?fromFile md:linksTo <git-lex/File/Soul/Note/example.md> .
  OPTIONAL { ?doc git-lex:fileId ?fromFile }
}

# Commits
SELECT ?c WHERE { ?c a git2:Commit } LIMIT 5
```

## History: "When did this change, and who changed it?"

Run with `git lex history-graph "<query>"`, which builds history or brings
it up to date first. `git lex sparql` and `git lex direct` have no history.
Replace `day-56` with any fragment of the document's IRI:

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX gl:  <https://subtexture.org/ontology/git-lex/>
PREFIX g2:  <https://subtexture.org/ontology/git-lex/git2/>

SELECT ?when ?event ?doc ?property ?value ?author WHERE {
  GRAPH <git-lex/LexHistoryGraph> {
    { ?e rdf:reifies <<( ?doc ?property ?value )>> ; gl:assertedIn ?c .
      BIND("ASSERT" AS ?event) }
    UNION
    { ?e rdf:reifies <<( ?doc ?property ?value )>> ; gl:retractedIn ?c .
      BIND("RETRACT" AS ?event) }
    FILTER(CONTAINS(STR(?doc), "day-56"))
  }
  GRAPH <git-lex/NamedGraph/commits> {
    ?c g2:ordinalDerived ?ordinal ; g2:author ?sig .
    ?sig g2:xsdDateTimeDerived ?when .
    OPTIONAL { ?sig g2:signatureName ?author }
  }
} ORDER BY ASC(?ordinal)
```

The `<<( ... )>>` blocks are RDF 1.2 triple terms — the syntax in which history events
are stored.

## Lifespan: "When did this fact become true, and when did it stop?"

Run with `git lex history-graph "<query>"`. An assertion and its retraction are **separate events**, so joining them requires matching on the reified triple. This query computes each fact's lifespan; a fact still active today returns with `?died` unbound:

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX gl:  <https://subtexture.org/ontology/git-lex/>
PREFIX g2:  <https://subtexture.org/ontology/git-lex/git2/>

SELECT ?doc ?property ?value ?born (MIN(?retracted) AS ?died) WHERE {
  GRAPH <git-lex/LexHistoryGraph> {
    ?e1 rdf:reifies <<( ?doc ?property ?value )>> ; gl:assertedIn ?ca .
    FILTER(CONTAINS(STR(?doc), "SOUL.md"))
  }
  GRAPH <git-lex/NamedGraph/commits> {
    ?ca g2:ordinalDerived ?oa ; g2:author ?sigA .
    ?sigA g2:xsdDateTimeDerived ?born .
  }
  OPTIONAL {
    GRAPH <git-lex/LexHistoryGraph> {
      ?e2 rdf:reifies <<( ?doc ?property ?value )>> ; gl:retractedIn ?cr .
    }
    GRAPH <git-lex/NamedGraph/commits> {
      ?cr g2:ordinalDerived ?or ; g2:author ?sigR .
      ?sigR g2:xsdDateTimeDerived ?retracted .
    }
    FILTER(?or >= ?oa)
  }
}
GROUP BY ?doc ?property ?value ?born
ORDER BY ?born
```

(The `MIN` and ordinal filter pair each assertion with its earliest following retraction, correctly handling facts that are retracted and re-asserted over time.)
