# History: How Git-lex Remembers

Most databases overwrite data in place. Git-lex does not: every fact that ever entered or
left the graph is preserved as an event tied to the commit that caused it.

The store that `git lex sync` keeps holds how things stand now. History is
a much larger graph that few questions need, so it is built only when you
ask for it, with `git lex history-graph`. That walks your commits and
records each fact change as an **assert** event ("this fact became true")
or a **retract** event ("this fact stopped being true"), each pointing at
its Git commit, so every event carries an author and a time.

Renaming or moving a file does not churn its facts: a document's identity
is its `id`, not its path, so a pure move records only the document-to-file
link changing.

## Where History Answers: `git lex history-graph`

```bash
git lex history-graph                 # build it, or bring it up to date
git lex history-graph "SELECT ..."    # bring it up to date, then ask it
```

History lives in a store of its own, under `.lex/_ignore/history/`. The
first run reads every commit; later runs add only the new ones. Neither
`git lex sparql` nor `git lex direct` reads it.

In that store, history sits in one named graph,
`<git-lex/LexHistoryGraph>`, and git's own commits, refs and files sit
beside it in `<git-lex/NamedGraph/commits>`, `refs`, `repo` and `filetree`.
A history pattern goes inside `GRAPH <git-lex/LexHistoryGraph> { ... }`.

## The Event Model and Joins

Each event is one node carrying three facts: its class, the statement it
chronicles (an RDF 1.2 triple term), and its commit:

```
<event> a gl:SpoEvent .
<event> rdf:reifies <<( ?s ?p ?o )>> .
<event> gl:assertedIn <.../git2/Commit/sha> .   # or gl:retractedIn
```

(`git-lex:` is auto-injected as `https://subtexture.org/ontology/git-lex/`, so you can write `git-lex:SpoEvent` and `git-lex:assertedIn` without declaring anything. If you prefer `gl:`, declare `PREFIX gl: <https://subtexture.org/ontology/git-lex/>` in your query.)

**Assertion and retraction are separate reified nodes** — one event carries
`git-lex:assertedIn`, a different event carries `git-lex:retractedIn`. To query lifespans, join on the *reified triple*, not on the event:

```sparql
# Matching assertions and retractions
?e1 rdf:reifies <<( ?s ?p ?o )>> ; git-lex:assertedIn ?a .
?e2 rdf:reifies <<( ?s ?p ?o )>> ; git-lex:retractedIn ?r .
```

What is true right now is in the main store as plain triples, so
`git lex sparql` answers current questions without any of this.

## History Tracks the Main Branch

Git-lex records the semantic history of the project as a whole: the
default branch (`main`). Running `sync` or `history-graph` on a feature branch is refused. Branch experiments
belong to Git; they enter the knowledge graph's history when they merge into `main`,
providing a single, unified timeline of repository state.

## Rebuilding

Both stores are derived, never the source of truth. `git lex sync --rebuild`
builds the main store again from the files. To build history again from the
first commit, delete `.lex/_ignore/history/` and run `git lex history-graph`.
