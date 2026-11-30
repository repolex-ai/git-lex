#!/usr/bin/env python3
"""Remove the bare `type:` line from every document's frontmatter.

git-lex no longer writes `type: <Class>` at the top of a document. Nothing
reads it: a document's class comes from the middle part of its
`kit.Class.property` keys. This takes the old line out.

A line is removed only when all of these hold:

  - it is inside the frontmatter, at the left margin, with the key `type`
  - the same frontmatter has at least one `kit.Class.property` key, so the
    file is a git-lex document and not some other tool's file that uses
    `type:` for its own purpose

Templates (__Class.md), dot folders and Harness/ are skipped.

    strip_type_line.py [--write] [<repo> ...]

Without --write it only reports what it would remove. With no repo named
it covers every repository in ~/.lex/repos.json that is set up for git-lex.
It never commits. Save the result on its own, with nothing else in the
working tree, so the documents' dates do not move:

    git lex save --mechanical "type: line removed"
"""
import json
import os
import re
import sys

TYPE = re.compile(r"^type\s*:")
KIT_KEY = re.compile(r"^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\s*:")
SKIP_DIRS = ("target", "node_modules", "Harness")


def strip(text):
    """The text without the line, and how many were removed."""
    lines = text.split("\n")
    if not lines or lines[0].rstrip() != "---":
        return text, 0
    close = next((i for i, line in enumerate(lines[1:], 1) if line.rstrip() == "---"), None)
    if close is None:  # frontmatter never closed: leave the file alone
        return text, 0
    front = lines[1:close]
    if not any(KIT_KEY.match(line) for line in front):
        return text, 0
    kept = [line for line in front if not TYPE.match(line)]
    removed = len(front) - len(kept)
    return "\n".join(lines[:1] + kept + lines[close:]), removed


def documents(repo):
    for folder, dirs, files in os.walk(repo):
        dirs[:] = sorted(d for d in dirs if not d.startswith(".") and d not in SKIP_DIRS)
        for name in sorted(files):
            if name.endswith(".md") and not name.startswith("__"):
                yield os.path.join(folder, name)


def registered():
    """Every repository in the machine list that is set up for git-lex."""
    path = os.path.expanduser("~/.lex/repos.json")
    try:
        rows = json.load(open(path)).get("repos", [])
    except (OSError, ValueError) as e:
        sys.exit("cannot read %s: %s" % (path, e))
    return [r["path"] for r in rows
            if os.path.isfile(os.path.join(r.get("path", ""), ".lex", "repo.yml"))]


def main():
    args = sys.argv[1:]
    if "-h" in args or "--help" in args:
        sys.exit(__doc__)
    write = "--write" in args
    repos = [a for a in args if a != "--write"] or registered()
    total = 0
    for repo in repos:
        files = 0
        for path in documents(repo):
            try:
                text = open(path, encoding="utf-8").read()
            except (OSError, UnicodeDecodeError):
                continue
            new, removed = strip(text)
            if not removed:
                continue
            files += 1
            if write:
                with open(path, "w", encoding="utf-8") as f:
                    f.write(new)
        total += files
        print("%s: %d document(s) %s" % (repo, files, "changed" if write else "would change"))
    print("total: %d document(s)%s" % (total, "" if write else " (nothing written; add --write)"))


if __name__ == "__main__":
    main()
