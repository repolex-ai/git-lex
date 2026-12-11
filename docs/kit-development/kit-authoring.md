# Kit Authoring Guide

This guide is for people **building or maintaining kits** — not for agents using
them. It covers the kit layout, the file-ownership rules, and (in the most
detail) hooks: how they're named, how they're registered, how to develop one,
and how to ship it.

---

## What a Kit Is

A kit is a GitHub repo (e.g. `subtexture-org/git-lex-kit-soul`) that ships four
kinds of things:

| Layer      | Folder in the kit repo      | Installs to (agent repo)         | What it is |
|------------|-----------------------------|----------------------------------|------------|
| Ontology   | `ontology/<kit>/`           | `.lex/ontology/<kit>/`           | The kit's vocabulary: classes, properties (`.ttl`). |
| Content    | `content/`                  | repo root                        | Class folders, document templates, starter docs. |
| Harness    | `harness/`                  | repo root (`.claude/…`, `.agents/…`, `AGENTS.md`, …) | Substrate wiring: hooks, skills, agent instructions. See [Harness-Specific Kit Features](harness-specific-features.md). |
| Www        | `www/`                      | `.lex/www/`                      | Static site assets (GitHub Pages). |
| Reference  | `reference/`                | *ships, does not install*        | Material that must travel with the kit and stay current, but must never enter a repo's graph or root. |

**The `reference/` layer is the odd one.** Only `ontology/<kit>/` is mirrored
into `.lex/ontology/`, so anything outside it rides along in
`.lex/kit/<org>/<repo>/` without being loaded, scaffolded, or validated. That
buys automatic freshness — every `kit-update` refetches it — with no risk of
polluting the graph.

kit-base uses it for the ontology-authoring standard:

- `reference/EXAMPLE-KIT.ttl` — how to write a kit ontology, as a **working
  Turtle file** rather than a snippet, so it parses and can be tested and cannot
  rot into something invalid unnoticed. Versioned separately, with its own
  changelog.
- `reference/check-kit-ontology.py` — runs the mechanical half of that
  standard's checklist against any kit TTL.

If you are writing or changing a kit ontology, start there.

The ontology path is a pinned contract: a kit ships
`ontology/<kit>/<kit>.ttl` and it lands at `.lex/ontology/<kit>/<kit>.ttl`,
where downstream consumers may rely on it by that path alone. (An older
`scaffold/` layer installing to the repo root is still accepted for
pre-migration kits; see "The shape every kit follows" below.)

The kit's **short name** comes from the repo name: `git-lex-kit-soul` → `soul`.
Its SPARQL prefix and namespace come from the prefix declaration in its own
TTL. A short name given on the command line (`git lex kit-add copia`) means
the repo `subtexture-org/git-lex-kit-<name>`; a kit kept anywhere else is named
as `org/repo`.

A kit is installed from its GitHub repository: at its newest release (the
highest tag of the form `v1.2.3`) when it has one, and from the tip of `main`
when it has none. A repository that follows `main` gets every push to `main`
at its next `kit-update`, and `kit-update` overwrites the files a kit ships.
Develop on a branch, merge when it is ready, and tag a release when
repositories should move to it. See [Kits](../using/kits.md) for how a
repository holds a kit at a ref.

`kit.yml` at the kit root declares the fields git-lex reads:

- `name:` — the kit's short name (`soul`): lowercase letters, digits and
  single dashes. It names the kit's folder under `.lex/ontology/` and the
  first part of every key in its documents, whatever the repository is
  called. A fork keeps it.
- `scope:` — `base`, `domain`, or `optional`. Missing means `domain`.
  `kit-add` only accepts `optional`; base and domain kits install via
  `git lex init`.
- `requires:` — the kits this kit builds on, by name: one name, or a list.
  `kit-add` refuses the kit in a repository that lacks one of them, and
  `kit-remove` refuses to remove a kit another installed kit requires.
  `extends:` is read the same way.
- `folder base:` — the repo-root folder that holds the kit's class folders
  (e.g. `Soul`). Without it, class folders land at the repo root (`Query/`,
  not `Canon/Query/`) and the folder audit is skipped. **Every kit should set
  it.**
- `install folders: true` — make the kit's class folders at init. A folder is
  made only for a class the ontology marks `git-lex:foldered true`; the switch
  alone makes none. (The older key `createTypeFolders` is still read but
  retired; write `install folders`.)
- `init_prompts:` — variable names `git lex init` prompts the user for.

### Check a kit before you release it

`git lex kit-check` (from the kit's folder, or `git lex kit-check <folder>`)
checks everything in "The shape every kit follows" and "Stored queries in a
kit" that a machine can check, and says each problem in one sentence. It reads
only. Run it before every push of a kit.

### The shape every kit follows

Kits written at different times took different shapes. A new kit, or one
being brought up to date, follows this one:

- **Layout:** `ontology/<kit>/<kit>.ttl`, `content/`, `harness/`, `www/`.
  `scaffold/` is the pre-migration layer: it still installs, so an old kit can
  add `content/` beside it, but put nothing new in `scaffold/`.
- **Namespace:** `https://subtexture.org/ontology/<kit>/`. A query has to write
  the same namespace in its `PREFIX`, and nothing checks it: a wrong one
  returns no rows, with no error. (Canon still uses the older
  `https://subtexture.org/ontology/kit/canon/`.)
- **Classes** subclass `git-lex:Thing` (prefix `git-lex:`,
  `https://subtexture.org/ontology/git-lex/`), and are marked `git-lex:foldered
  true` when documents of the class live in a folder.
- **A Query class**, under both `git-lex:Query` and `git-lex:Thing` (see
  [Stored queries in a kit](#stored-queries-in-a-kit)).
- **Frontmatter keys** are `<kit>.<Class>.<property>`, with the class written
  exactly as in the ontology: `canon.Query.service`, `soul.Journal.soulDay`.
- **Authoring guidance is not inherited.** A class that carries its own
  `git-lex:authoringGuidance` shows that text, and only that text, when
  someone creates a document. When the guidance on a parent class changes
  (as `git-lex:Query`'s did for `service`), every kit's copy has to change
  with it.
- **Versions** are written in `owl:versionInfo`, with the change written at
  the top of the file. There is no rule yet for what earns a minor or a patch
  number.
- **When a command a kit's skills use changes**, sweep the kit's skills and
  README for it. `git lex query` changing to stored queries only broke two
  kits' skills this way.

## File Ownership: What kit-update Does to Your Files

**Every file a kit ships converges to the kit's version on `git lex
kit-update`.** The rules, in full:

- File missing locally → installed.
- File identical to the kit's → nothing happens.
- File differs from the kit's → **the kit's version is put in place.** No
  backup file — these are tracked files in a Git repo, and Git history *is*
  the backup. You are told exactly which files this happened to.
- `SOUL.md` → **never overwritten.** Identity belongs to the agent, not the
  kit. (If it's *missing*, the kit's scaffold restores it, and kit-update
  self-heals its `soulId` from the repo's genesis commit.)

- A document that says `kitManaged: true` and that **no installed kit ships
  any more** → **deleted**, and its path is printed. This is how a kit takes
  back a skill or query it renamed or dropped. A document without that line
  is never deleted, whatever its name or folder.

### Documents a kit delivers: skills, queries and the rest

A kit delivers a document by shipping it under `content/` at the path it
should have in the repository: `content/Soul/Skill/soul-kit-journal.md` in the
soul kit lands at `Soul/Skill/soul-kit-journal.md`; a Copia skill ships at
`content/Copia/Skill/copia-kit-<name>.md`. Three rules, all of them the kit
author's to keep (goodlux, 2026-11-22):

1. **The file name starts with `<kit>-kit-`**: `soul-kit-journal.md`,
   `copia-kit-make-a-scene.md`. Someone looking at a folder can tell at a
   glance which files came from a kit. The name is for readers; git-lex does
   not act on it.
2. **The frontmatter says `kitManaged: true`**, spelled with the class like
   any other key (`soul.Skill.kitManaged: true`). This line is what git-lex
   acts on when it deletes. Never put it in a document an agent wrote.
3. **The body opens by saying so**: that the kit delivers this file, that
   every `git lex kit-update` replaces it, and that a changed version belongs
   in a new file under another name.

Deliver what explains the kit and its tools to someone on their first day.
A kit-delivered document that has gone out of date is worse than none, so
drop it from the kit when nobody keeps it current; the next kit-update removes
it everywhere.

There is no `--force`, no drift sidecar, no `.bak` stash for kit-shipped
files. Any `<file>.bak` left beside a kit-owned path by the retired backup
mechanism is swept on the next kit-update. (The one place a `.bak` is still
written deliberately is the hook reap — §3.6 — because a reaped personal hook
may be uncommitted work that Git history cannot cover.) If a *directory* sits where the kit ships a file, git-lex
refuses loudly and leaves it untouched. And if two installed kits ship the
same path, kit-update warns — that's a kit-lane bug; exactly one kit should
own a file.

**Consequence for kit authors:** do not ship a file you expect agents to
customize. If agents need a customization point, give them a separate file
that the kit does *not* ship (like `settings.local.json`, or `SOUL.md`).

### Stored queries in a kit

A kit that ships queries gives agents one line to run instead of SPARQL to
copy: `syrinx query '<copia/Query/copia-kit-waiting>'`. Every kit ontology
should have a Query class, so its queries can be shipped this way (goodlux,
2026-11-28).

**The class.** `<kit>:Query rdfs:subClassOf git-lex:Query`, in the kit's
folder (`Copia/Query/`). It inherits `sparql`, `parameter` and the required
`service` from `git-lex:Query`; do not redeclare them. If the class carries
its own `git-lex:authoringGuidance`, that text is what an author sees, so it
must say to set `service` (copy git-lex's wording).

**The document.** `content/<Folder>/Query/<kit>-kit-<name>.md`:

````markdown
---
copia.Query.id: <copia/Query/copia-kit-image>
copia.Query.title: "Everything Pan knows about one image"
copia.Query.service: "pan"
copia.Query.parameter: "image:iri"
copia.Query.kitManaged: true
---

# Everything Pan knows about one image

> **Delivered by the copia kit.** `git lex kit-update` replaces this file, so
> do not edit it. To change it, copy it to a new name of your own.

```sparql
PREFIX pan: <https://subtexture.org/ontology/pan/>
SELECT ?p ?o WHERE { ?image ?p ?o }
```
````

Things that are easy to get wrong:

- **The id is the name.** A query is run by its id exactly as stored, in
  quotes on the command line: `git lex query '<soul/Query/soul-kit-recent>'`.
  The id uses the kit's lowercase name (`soul`), not the folder (`Soul`).
- **`service` is required** and says which daemon runs it: `git-lex`, `pan`,
  `ravel`, `horae`, `punctum`, or `syrinx`. Each tool runs only its own
  service and names `syrinx query` for the rest. `syrinx` means the query
  joins several stores; only then does the text use `SERVICE` blocks. A query
  for one store is written as plain triples, with no `SERVICE` wrapper.
- **Declare every prefix you use that is not a kit prefix in the soul.**
  gitlexd reads and fills in a query before anyone runs it, and it knows only
  the prefixes of kits installed in that soul. `pan:`, `horae:`, `ravel:` and
  `punctum:` must be declared in the query.
- **An `iri` parameter takes a relative id.** `image=pan/Image/abc12345` is
  resolved against the caller's own store, the same base Pan and the other
  daemons use.
- **`.lex/query/` is gone.** git-lex no longer reads it; a query there is
  found by nothing.
- **Check it:** `git lex query` lists the soul's stored queries with their
  service; then run yours through the tool its service names.

### A Shared Working Tree Is a Shared Commit

The rules above are about the kit overwriting *you*. This one is about your
co-tenant, and it surprises people because nothing goes wrong.

**`git lex save` commits the whole working tree.** So when two agents work in the
same repo, **whoever saves first sweeps up the other's uncommitted work** — under
their own name, inside a commit message about something else entirely.

Nothing fails. No conflict, no warning, no lost code, clean tree afterwards. What
you lose is attribution and traceability: the history says someone authored a
change they have never seen, and `git log -S` on that file leads to a commit
about an unrelated subject. That combination — correct outcome, wrong record, no
error — is why it can run for weeks unnoticed.

**If you share a repo:** commit your own work before stepping away from it, and
read what `save` reports it staged rather than assuming it staged yours. The
per-file collision people worry about is the easy case — this is the one that
doesn't announce itself.

## Hooks

### Where Hooks Live in the Kit

```
<kit-repo>/harness/.claude/hooks/<Event>-<kit>-<purpose>.sh
```

kit-update copies them to `.claude/hooks/` in the agent repo and registers
them in `.claude/settings.json` automatically. You never hand-edit
registrations for kit hooks.

### Naming: `<Event>-<kit>-<purpose>.sh`

- `<Event>` is a real Claude Code hook event, exact CamelCase:
  `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `Stop`,
  `PreCompact`, `SessionEnd`, … (the registrar carries the full documented
  list; a misspelled event is a **hard error** at kit-update — git-lex refuses
  to register a hook that would never fire).
- `<kit>` is your kit's short name. Its job is to make the filename unique so
  several kits can ship hooks for the same event.
- `<purpose>` is a short word for what it does.

Examples that ship today: `SessionEnd-soul-save.sh`,
`UserPromptSubmit-soul-recall.sh`, `Stop-pool-moment.sh`.

**Multiple kits, same event — yes, this works and is the normal case.**
git-lex splits the filename on the first `-` to find the event (Claude Code
events never contain a hyphen, so this is unambiguous), and registers each
file under it. `UserPromptSubmit-soul-recall.sh` and
`UserPromptSubmit-pool-share.sh` both fire on `UserPromptSubmit`; Claude Code
runs all registered entries for an event.

### `.sh` Only

**A hook must be a `.sh` file. Nothing else registers.** A `.py` (or anything
else) placed in `hooks/` is copied but silently never fires — git-lex's
registrar only parses `*.sh`.

If your hook logic is Python: ship the `.py` alongside and call it from a
thin `.sh` wrapper. The `.sh` is the hook; the `.py` is a helper.

One consequence of the naming rule: you cannot put a shared library like
`hook-common.sh` in `.claude/hooks/` — its leading segment isn't an event, so
kit-update hard-errors. Inline any shared logic into each hook script.

### settings.json vs settings.local.json

| | `.claude/settings.json` | `.claude/settings.local.json` |
|---|---|---|
| Git | **committed** (travels with the repo) | **gitignored** (this machine only) |
| Owner | **git-lex** — rewritten/converged on every kit-update | **you** — git-lex never writes it |
| Contains | hook registrations + Git identity env (+ auto-memory dir in soul repos) | personal overrides, `soul.disabledHooks` |

Claude Code merges both at load (hooks from both files all fire; for
conflicting scalar settings, local wins). Hand-edits to the managed blocks of
`settings.json` are reverted on the next kit-update — that's the convergence
working as designed.

### The Hook Development Flow

**Step 1 — develop as a local hook.** In your own repo:

1. Write `.claude/hooks/<Event>-local-<purpose>.sh` (the literal word `local`
   as the second segment).
2. Run `git lex kit-update` — it registers **every** valid hook file in
   `.claude/hooks/` under its event in `settings.json`, `-local-` ones
   included. No hand-registration needed (hand-registering the same script in
   `settings.local.json` too would make it fire twice).
3. Iterate freely. `-local-` hooks are protected: kit-update never removes,
   overwrites, or reaps them.

**Step 2 — promote to the kit** when it's proven:

1. Rename: `-local-` → `-<kit>-` (e.g. `UserPromptSubmit-local-mything.sh` →
   `UserPromptSubmit-pool-mything.sh`).
2. Add the file to the kit repo at `harness/.claude/hooks/`.
3. Delete your local copy — its now-dangling registration is pruned
   automatically on the next kit-update.
4. Every agent's next `git lex kit-update` installs and registers it. Done —
   no per-agent setup, ever.

**To disable a kit hook on one machine** (without forking the kit): add its
basename to `soul.disabledHooks` in `settings.local.json`:
```json
{ "soul": { "disabledHooks": ["UserPromptSubmit-soul-recall"] } }
```
The hook stays registered but no-ops locally. This survives every kit-update.

### What kit-update Enforces (The Reap)

After installing all kits, kit-update removes any `.claude/hooks/*.sh` that is
**neither shipped by an installed kit nor named `-local-`** (old copy kept as
`<file>.bak` — a reaped personal hook may be uncommitted work, the one case
Git history can't cover — and its registration pruned). This is what cleans up
renamed and retired hooks automatically. If any installed kit's install dir is
missing, the reap is skipped loudly rather than guessed from a partial set.
The rule to remember:

> A hook file is either **kit-shipped** or **`-local-`**. Anything else gets
> removed on the next kit-update.

## Skills and Agent Instructions

Same convergence rules as everything else. Kits ship skills under
`harness/.claude/skills/` (and `Skill/`), agent instructions as `AGENTS.md` /
`.claude/CLAUDE.md`. All of it converges to the kit's version on kit-update
(the old bytes live in Git history). An agent wanting a custom skill creates
a **new** skill file the kit doesn't ship, rather than editing a kit-shipped
one (the edit would be reverted).

### Skill Naming

A kit-delivered skill follows the same rule as every document a kit delivers:
`<kit>-kit-<name>` (`soul-kit-journal`, `copia-kit-make-a-scene`). The file
name, the skill's `id`, and every documented invocation (`/soul-kit-journal
read`) must match. A skill whose id and invocation disagree is worse than one
with a poor name, because the failure shows up at call time rather than at read
time.

## kit-update, End to End

`git lex kit-update` refreshes every installed kit, and so does `git lex
kit-update <kit>`: naming a kit no longer narrows anything (kits depend
on the base kit's ontology, and refreshing one alone left souls failing
the base kit's newer rules, 2026-11-28). Derived artifacts are always
regenerated for every installed kit, because the ontology mirror rewrite
deletes every kit's generated shapes on every run.

One run does, in order:

1. **Fetch** each kit in the fetch scope fresh from GitHub — bails hard if any
   fetch fails (never operates on a partial set).
2. **Install/converge** each fetched kit's files per the file ownership rules (and sweep
   retired `.bak` files).
3. **Reap** hook files no kit ships, and sweep debris from retired
   mechanisms (`*.kit-latest`, legacy `.env`, retired repo.yml keys).
4. **Reconcile the substrate**: prune registrations pointing at deleted hook
   files, register every current hook file under its event, re-assert the Git
   identity env block.
5. **Mirror the ontology**: converge `.lex/ontology/` to exactly what the
   installed kits ship — orphaned kit dirs are reaped, generated
   `*-shapes.ttl` are deleted with the rest.
6. **Regenerate derived artifacts for every installed kit**: SHACL shapes,
   class folders + `__ClassName.md` templates, and the folder-vs-ontology
   audit (missing/extra folder warnings, a reap of retired class folders that
   hold nothing but scaffold, and a receipt naming deprecated-class folders
   still on disk — content is never deleted).
7. **Converge the Git pre-commit hook** and self-heal `SOUL.md`'s `soulId`.
   The store's `repo-ontology` graph picks up the new ontologies on the next
   sync, which reloads it every time.
