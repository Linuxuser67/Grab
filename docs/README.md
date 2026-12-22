# Docs map

Everything under `docs/` is filed by the question it answers, not by file type.
Three levels deep is the limit; anything deeper becomes a filename problem.

```
docs/
  index.html      → the project page; stays at the root (GitHub Pages serves this directory)
  adr/            → "why is it like this?"  one immutable record per decision, numbered, never edited after merge
  guides/         → "how do I do this?"     task docs for users and contributors
  roadmap/        → "what is planned?"      forward-looking plans; superseded ones move to _archive/
  screenshots/    → every repository screenshot: README and index.html both reference these
                    (the page cannot reach above docs/)
  _inbox/         → "no idea yet"           anything undecided; drained at every release
  _archive/       → superseded docs, read-only, kept for history
```

## Rules

- Place a doc in the first folder whose question it answers; if none fits, `_inbox/`.
- `_archive/` is read-only: never edit an archived doc, write a new one.
- Naming: lowercase-kebab-case, subject first (`dash-multi-period-live.md`), no
  personal prefixes, no dates in active docs (dates live inside ADR headers).
- `adr/` numbers are never reused; a rejected ADR stays with its outcome recorded.
- When in doubt: `_inbox/`, never `misc/`. The `_inbox/` drain is a ten-minute
  pass at release time (owner: maintainer): file it, archive it, or delete it.
- Search is fine for history; browsing only has to work for what is current.
