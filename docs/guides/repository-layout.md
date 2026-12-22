# Repository layout

Every file is filed by the question it answers. Three levels deep is the
limit; anything deeper becomes a filename problem.

```
Grab/
  src/        → Rust source: one module per file; a domain that outgrows a
                file becomes a directory module (download/, manifest_runner/)
  tests/      → integration tests, their fixtures (tests/fixtures/) and the
                local test servers
  test/       → only the URL-candidates fixture shared with the browser
                extension: its CI fetches this exact path from main
  data/       → everything installed with the app: icons, GSettings schema,
                desktop/metainfo, licenses, AppData screenshots
  po/         → translations (gettext)
  docs/       → documentation, filed by question (see docs/README.md)
  assets/     → repository-only media: the README badges
  build-aux/  → build and release helpers: Flatpak manifest, vendored cargo
                sources, Python checks
  .github/    → CI workflows, PR/issue templates, dependabot, CODEOWNERS
```

## Placement rules

- **New Rust module** → `src/`, flat, unless its domain already has a
  directory module. Architecture and coupling are guarded by
  `.sentrux/rules.toml`; don't pre-create folders for a domain of one file.
- **Test support** (fixture manifest, fake server) → `tests/`, fixtures in
  `tests/fixtures/` with attribution in its README. The one exception is
  `test/fixtures/manifest-url-candidates.json`: it is a cross-repo interface
  (the extension's CI downloads it from this path), so it is not moved
  without changing the extension in the same release.
- **Anything shipped or installed** → `data/` (and wire it in `data/meson.build`).
- **Anything a human reads** → `docs/`, by the question it answers:
  `adr/` (why), `guides/` (how), `roadmap/` (what's next).
- **Repo-only media** → `assets/` for badges and brand files,
  `docs/screenshots/` for screen captures referenced by the README or page.
- **Build/release automation** → `build-aux/`; CI workflows → `.github/workflows/`.
- **Tool configuration** → root, named after the tool (`clippy.toml`,
  `deny.toml`, `.gitleaks.toml`, `.sentrux/`, `.cargo/`).
- **The root holds project metadata only** (Cargo/meson/build files, README,
  CONTRIBUTING, LICENSE). Scratch files never land there; `.gitignore` lists
  the banned patterns.

## Conventions

- Undecided documents go to `docs/_inbox/` (drained at each release), never
  a `misc/` folder. `docs/_archive/` is read-only history; code history is
  git, so `src/` has no archive folder.
- Naming: Rust modules are `snake_case` (language rule); every other file is
  `lowercase-kebab-case`, subject first, no personal prefixes and no dates in
  active documents (dates live inside ADR headers).
- Platform-mandated layouts (`data/icons/hicolor`, `po/`) are exempt from the
  depth rule: the consumer dictates their shape.
- Migration is freeze-and-drain, not big-bang: a folder moves when it is
  touched for another reason. This document was written with the one-time
  root `screenshots/` → `docs/screenshots/` consolidation and the
  `tests/fixtures/` filing of the DASH fixtures; nothing else moves without
  such a reason.
