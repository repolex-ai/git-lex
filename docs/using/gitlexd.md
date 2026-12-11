# gitlexd

`gitlexd` is the git-lex service. One runs per machine. It holds the synced
store of every git-lex repository the machine knows, keeps each store in
step with its repository's commits, and answers SPARQL over HTTP on
localhost. `git lex query` is its client.

Nothing has to be started by hand: `git lex query` starts gitlexd when
nothing answers on its port, detached from the terminal that ran the
query (its only output is its log), and waits for it to come up. The commands below are for looking
at it, restarting it on a new build, and stopping it.

```bash
gitlexd           # run in the foreground; exits if one is already up
gitlexd status    # is one running, and what does it hold
gitlexd start     # stop any other gitlexd on this machine, then run in this terminal
gitlexd restart   # stop any other gitlexd on this machine, then run in this terminal
gitlexd stop      # stop every gitlexd on this machine
```

No flags and no configuration file. The repositories come from
`~/.lex/repos.json`, which every git-lex command writes for the repository
it runs in; the port is 7880; the log is `~/.lex/logs/gitlexd.log`. There
is no launchd job.

A repository listed in `~/.config/subtexture/stores.toml`, the list the
whole Subtexture stack shares, is held as well. `git lex init` adds the
repository to both lists, and `git lex uninit` takes it out of both.

There is never more than one. gitlexd takes its port before it opens any
store, and the operating system lets exactly one process listen on a port,
so a second copy, however it was started, exits at once with "gitlexd is
already running". Two `git lex query` commands that both find nothing
running both try to start one; one wins the port and both use it.

## What it does

Each repository is a *soul*, keyed by its first commit hash (the same value
`.lex/repo.yml` records as `genesis_sha`). The path is where the soul
happens to be; a clone or a move keeps the identity.

- **Owns the store.** gitlexd opens each soul's `.lex/_ignore/oxigraph`
  with the write lock and is the only writer while it runs.
- **Syncs when HEAD moves.** `git lex save` tells gitlexd after its commit
  (one request, no wait), and gitlexd also reads each repository's HEAD
  every two seconds, so a plain `git commit`, a `git pull`, or a save made
  while gitlexd was down all reach the graph. Each sync runs as a worker
  process of gitlexd with the soul as its working directory; souls sync in
  parallel, one sync per soul at a time. The daemon closes its handle on
  the store while the worker writes and reopens it after.
- **Queries wait for a sync in flight.** A query never reads a half-written
  store. A soul that has never been synced is synced first.
- **`git lex sync` hands over.** When gitlexd is running, `git lex sync`
  asks it to sync and waits for the result. Without gitlexd, the sync runs
  in that process as before.

## Which soul a query goes to

`git lex query` is tied to the repository the session started in. It reads
nothing from a flag, a setting or the shell's current directory: under
Claude Code it takes the harness process's working directory (`CLAUDE_PID`);
at a plain terminal, the terminal's. From there: the git root, then the
first commit hash. `git lex direct`, by contrast, follows the shell's
current directory and needs no gitlexd.

A repository initialized after gitlexd started joins on the first save,
sync, or query that names it: `git lex init` registers it, and a request
for a repository gitlexd does not hold makes it read the registry again.
No restart.

## HTTP interface

All under `http://127.0.0.1:7880`. A store is named by the two names in its
repository's `.lex/repo.yml`: `squad` and `username`. A repository without
them is listed but cannot be addressed until it has both.

| Method and path | What it does |
|:---|:---|
| `GET` / `POST /git-lex/<squad>/<username>/sparql` | The W3C SPARQL 1.1 protocol over that store (SPARQL 1.2 triple terms included). `application/sparql-query`, form `query=`, or JSON `{"query": …}`. SELECT/ASK answer `application/sparql-results+json`; CONSTRUCT/DESCRIBE `application/n-triples`. A pattern with no GRAPH clause sees the store's current data. |
| `GET /git-lex/<squad>/<username>/info` | Synced-to commit, whether a sync is in flight, quad count, the graph inventory, kits. |
| `POST /git-lex/<squad>/<username>/sync` | Ask for a sync. Returns `202` at once; with `?wait=1` returns when the sync is done, with the store's state. |
| `GET /git-lex/<squad>/<username>/commits` | The commits of the default branch up to the synced one, oldest first, read from git: `[{"id": "<sha>", "ord": 1, "when": "<author date with its offset>"}]`. `ord` counts from the first commit. |
| `GET /git-lex/<squad>/<username>/paths` | Every file at the synced commit, read from git: `[{"path": "Notes/x.md", "born": 12, "commits": 3}]`. `born` is the `ord` of the first commit that touched the path and `commits` how many did. Renames are not followed: a moved file is born at its new path. |
| `GET /git-lex/<squad>/<username>/link-birthdays` | Every link between two things the repository has held, with the `ord` of the commit it first appeared in: `[{"from": "<iri>", "predicate": "<iri>", "target": "<iri>", "born": 12}]`. Read from the history graph, which gitlexd builds the first time this is asked; until it is ready the answer is `202 {"building": true}`, so ask again. |
| `DELETE /git-lex/<squad>/<username>` | Drop the store: close it and stop watching the repository. `git lex nuke` sends this before deleting `.lex/`. A store whose `.lex/` vanishes by any other hand is dropped by the watcher on its own. |
| `GET /git-lex/stores` | Every store gitlexd holds, as a JSON list with one object per store: `org` and `store` (the squad and username it is addressed by), `base` (the address everything in the store starts with), `folder`, `as_of`, and its sync state and errors. |
| `GET /git-lex/health` | gitlexd is up; uptime, pid, number of stores. |
| `GET /git-lex/whoami` | Who gitlexd takes the caller to be, from the `Authorization: Bearer` token it sent (the one `git lex identity token` prints). `git lex query` sends it on every query. `enforcing` says whether the answer decides what the caller may do; see "Who may ask". |

```bash
curl -X POST http://127.0.0.1:7880/git-lex/mysquad/alice/sparql \
  -H "Content-Type: application/sparql-query" \
  --data "SELECT * WHERE { ?s ?p ?o } LIMIT 10"
```

`commits`, `paths` and `link-birthdays` carry the commit they were read at in the
`X-Git-Lex-Head` header, and answer `409` for a store that has never been
synced.

gitlexd answers for its own stores only. A query that names a `SERVICE`
gets an error; a question across stores (pan, ravel) is for syrinxd.

### Web pages on this machine

A web page served from this machine can query gitlexd straight from the
browser: any page whose address is `http://localhost:<port>`,
`http://127.0.0.1:<port>` or `http://[::1]:<port>` (https too). gitlexd
answers the browser's permission check and marks its replies readable by
that page. Serve the page from a local web server (`python3 -m http.server`
is enough); a page opened straight from disk is refused, because a browser
reports its origin as `null`, the same as a sandboxed frame on any website.

Everything else is refused with `403` before any route runs:

- a page from any other website, so a site on the internet cannot read a
  soul or start a sync through your browser;
- a request addressed to any name other than `127.0.0.1:7880`,
  `localhost:7880` or `[::1]:7880`, which stops an outside domain that
  points itself at 127.0.0.1.

Programs that are not browsers (curl, `git lex query`, git-lex-ui's server)
send no origin and are unaffected.

## Who may ask

gitlexd reads the mode the whole Subtexture stack shares: `auth_mode` in
`~/.config/subtexture/config.toml`, or the `SUBTEXTURE_AUTH_MODE`
environment variable. A change is picked up within two seconds, with no
restart. `GET /git-lex/health` reports it as `authMode`.

- **permissive** (the default, and what you have with no such file): a
  request with no token may read and sync any store. A token that is sent
  must be good, and a sync or delete made with one must be to the caller's
  own store, or come from the person the machine belongs to.
- **enforced**: every request that names a store needs
  `Authorization: Bearer <token>`. A store is synced or deleted only by its
  owner or the machine's owner. It is read by them, and by whoever its
  graph is shared with.

A setting that cannot be read is treated as enforced.

Sharing is declared in the store's own `.lex/repo.yml`:

```yaml
visibility: shared        # private (the default), shared or public
readable_by:
  - https://subtexture.org/mysquad
```

`GET /git-lex/stores` lists every named store to any caller, token or not:
it is the directory other services read to learn which stores exist and who
may read each. Each row carries `org`, `store` and `graphs`: one entry for
the now view, with its `owner`, `visibility` and `readableBy`. Once
enforced, `folder` and the last errors are given only to the store's owner
and the machine's owner.

A service acting for someone needs the scope `git-lex:read` to read and
`git-lex:write` to sync or delete.
