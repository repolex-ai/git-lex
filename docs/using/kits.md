# Vocabulary Kits

A kit is a vocabulary package. It defines your workspace's document types (classes), metadata properties, and graph validation constraints. 

Under the hood, these are defined using a standard Web Ontology Language (OWL) ontology along with SHACL (Shapes Constraint Language) shapes. 

---

## Kit Hierarchy

Git-lex supports three tiers of vocabulary scope:
1. **Base Kit (`git-lex-kit-base`):** Declares system-wide schemas, File/Thing duality properties, and baseline graph validation. This is always installed automatically.
2. **Domain Kit (e.g., `soul`):** Defines the primary focus of your workspace (e.g., Journal, Note, Query document templates). At most one domain kit is active, and it is set with `git lex init --kit`.
3. **Optional Kits (e.g., `copia`):** Layered vocabularies added with `git lex kit-add` to extend the workspace for specific workflows.

---

## Where a Kit Comes From

A kit is a GitHub repository. You name it either by its short name or as
`org/repo`:

- A short name such as `soul` means the repository
  `subtexture-org/git-lex-kit-soul`: the org defaults to `subtexture-org` and the
  repository is named `git-lex-kit-<name>`.
- `org/repo` names any other repository, for example a kit you publish
  yourself as `your-org/git-lex-kit-yourkit`. Its short name is the repository
  name without the `git-lex-kit-` prefix.

git-lex downloads the kit from GitHub at the tip of its `main` branch, at
`init`, at `kit-add`, and again at every `kit-update`. Nothing is bundled into
the binary, so installing a kit needs network access to GitHub.

`git lex kit-update` downloads every installed kit again and overwrites the
files the kits ship with the kits' current versions. A kit-shipped file you
edited locally is replaced; the old bytes stay in your Git history
(`git log -p -- <file>`). If you had not saved the edit, there is no copy in
history, so `kit-update` stores the old file as a Git object first and prints
its id beside the file (`git cat-file -p <id>` shows it; Git may clear such
an object away after two weeks). `SOUL.md` is the one file it never overwrites. Your
own documents are not touched. Each update prints, per kit, the commit it
moved from and to, or that it was already current (or that it could not tell,
when GitHub could not be asked), and records the commit it installed in
`.lex/kit/<org>/<repo>/.kit-sha`.

`git lex init` and `git lex kit-add` install a kit at its newest release:
the highest tag of the form `v1.2.3` in the kit's repository. The release is
written into `.lex/repo.yml` as `<kit>@<tag>`, and the kit stays there until
you move it. Name a ref yourself to choose another (`--kit soul@v0.3.0`,
`kit-add copia@main`). A kit with no release yet is installed from `main`
and written with no ref.

A kit with no ref follows `main`: a push to its `main` branch reaches the
repository at its next `kit-update`. To hold a kit where it is, give it a
ref: `git lex kit-update <kit> --to <tag, branch or commit>` checks that the
kit's repository has it, writes `<kit>@<ref>` into `.lex/repo.yml`, and
installs it. A kit held at a tag or commit is not fetched again until you
move it; `--to main` follows `main` again.

The base kit is not listed in `.lex/repo.yml` unless you say otherwise: it
is `subtexture-org/git-lex-kit-base`, following `main`. `git lex kit-update base
--to <ref>` holds it at a ref by adding a `base_kit:` line, and a
`base_kit: your-org/your-fork` line makes a fork of the base kit this
repository's base kit.

---

## Command Reference

```bash
git lex init --kit soul      # Install a domain kit during repository setup
git lex kit-add copia        # Layer an optional kit onto the repository
git lex kit-update           # Fetch every installed kit again from the tip of its main branch
git lex kit-update copia     # Same as above: every kit is refreshed, so they stay in step
git lex kit-update copia --to v0.2.0   # Hold copia at a tag, branch or commit, and say so in .lex/repo.yml
git lex kit-update copia --to main     # Follow copia's main branch again
git lex kit-remove copia     # Remove an optional kit from the repository
```

* **`kit-add`** works only for kits declared optional (`scope: optional` in the kit's `kit.yml` configuration). It registers the kit in `.lex/repo.yml`, scaffolds class folders, and deploys document templates.
* **`kit-remove`** prompts you before deleting class content folders to prevent data loss. You can bypass the verification prompt with `--force`.

---

## How Kits Land in Your Workspace

When you install or update a kit, `git-lex` mirrors the vocabulary layout under the hidden `.lex/` folder:

```
.lex/
├── repo.yml                  # Tracks the domain kit and optional kits
├── kit/
│   └── <org>/<repo>/         # The kit as downloaded, with .kit-sha
└── ontology/
    ├── git-lex/              # Base kit ontology
    └── <kit-name>/
        ├── <kit-name>.ttl        # The kit's ontology
        └── <kit-name>-shapes.ttl # Generated SHACL validation shapes
```

During `git lex kit-update`, `git-lex` synchronizes this folder. It removes orphaned ontologies, mirrors the freshly fetched Turtle files, and regenerates the SHACL shapes used to validate your commits, so the repository validates against what each kit's `main` branch holds now.

> [!TIP]
> Because kits share standardized ontologies, repositories utilizing the same kit speak the exact same metadata language. This allows you to run distributed SPARQL queries across different repositories out-of-the-box.

---

## Changing a Kit: Fork It

`git lex kit-update` overwrites the files a kit ships, so an edit made in
place does not last. To change a kit, fork its repository and point your
repository at the fork:

1. Fork the kit on GitHub. The fork may have any name.
2. Keep `name:` in the fork's `kit.yml` as it is. That name, not the
   repository's, is what the kit is: it names the kit's folder under
   `.lex/ontology/` and the first part of every key in its documents.
3. In `.lex/repo.yml`, write the fork in place of the kit, as
   `kit: your-org/your-fork` or as the entry under `optional_kits:`.
4. Run `git lex kit-update`. Tag a release in the fork and run
   `git lex kit-update your-org/your-fork --to <tag>` to hold it there.

To add a file of your own beside a kit's files, give it a name the kit
does not use; `kit-update` only touches the paths a kit ships.

## Custom Kit Development

If you want to build your own vocabulary kit rather than consuming an existing one, see the [Kit Development Guide](../kit-development/kit-authoring.md) for details on ontology design, naming conventions, and hooks.
