# recs

Read DESIGN.md first: it is the spec, the build order and the rules. Section 14 has the notes for Claude Code.

- Work one milestone at a time (DESIGN.md section 11) and stop at its "done when".
- `just` lists the local dev commands. `just check` runs what CI runs.
- Stash is read-only. The recs binary has no write path, and its GraphQL client refuses mutations. `dev/stash_fixture.py` (local compose Stash only) is the one exception, and it is not part of recs.
- Never log titles or viewing history above debug level.
