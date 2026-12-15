- See @README.md for the core ideas of this application.
- Follow the imperative shell, functional core approach from Boundaries, by Gary Bernhardt.
- Leverage Anki's rslib religiously.
- Use the "LLM generated notes" section for any further notes you want to create. However, only add notes if it isn't obvious within the code itself. Use references to the code if you're making a note, rather than copying anything from the codebase.
- Do not modify README.md.
- Keep documentation to a minimum.

## LLM generated notes

Rationale for individual decisions lives in doc comments and tests beside the
code; read those first. These notes cover what no single file shows.

### Building
- `anki`/`anki_proto` come from git, pinned by `rev` in `Cargo.toml`; rslib
  has no semver guarantees. Keep `rust-toolchain.toml` at or above the pinned
  anki rev's own toolchain.
- rslib's `workspace = true` deps only carry the features the anki workspace
  needs. Unresolved imports from inside `rslib/src/...` after a bump mean a
  direct dependency here needs the missing feature (as `tokio`'s `io-util`).
- Needs `protoc`. HTTPS needs the `anki` crate's `rustls` feature; without
  it everything compiles but every request fails at runtime.

### Bumping the anki pin
Several modules copy desktop (Python/TS) behaviour, not rslib, so check them
against the named upstream files: `render.rs` (`aqt/browser/previewer.py`,
`reviewer.scss`), `render.rs`'s card list (`aqt/clayout.py`), `media.rs`
(editor's `filenameToLink`), `card_info.rs` (`ts/routes/card-info/`),
`prefs.rs` (`qt/aqt/profiles.py` key names). Re-vendor `vendor/mathjax/` if
anki's `yarn.lock` changes MathJax's version, and recompile
`vendor/anki/root-vars.css` (`npx sass --no-source-map
ts/lib/sass/_root-vars.scss out.css` in an anki checkout, with the sass
version from its `yarn.lock`).

### Design rules
- Behaviour matches desktop Anki: call the rslib function desktop calls,
  rather than reimplementing it.
- Prefer an error to a silent fallback. Don't auto-create decks, notetypes
  or collections from a typo. Don't delete notes that are missing from a sync
  file. Don't pick a direction for a full sync. Validate a whole batch before
  writing any of it.
- Tests that pin rslib behaviour against a real in-memory collection (e.g.
  `indents_nested_decks_by_level`,
  `template_and_css_edits_and_clones_leave_the_schema_unmodified`) are
  authoritative. Trust them over re-deriving rslib semantics from its source.
- Only `ankiweb.rs`'s test may touch the environment (`SYNC_USER1`).
