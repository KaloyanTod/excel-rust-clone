## Codebase exploration

Use codebase-memory-mcp as the primary tool for understanding this repository.

Before reading files broadly:

1. Check whether the repository is indexed.
2. Use `get_architecture` for repository-level understanding.
3. Use `search_graph` to locate symbols and modules.
4. Use `trace_path` to inspect callers and callees.
5. Use `get_code_snippet` only after locating the exact symbol.
6. Use `detect_changes` after modifications to assess the affected code.

Use ordinary file search or grep only when the graph cannot answer the question.
Always specify the current project when multiple repositories are indexed.

## Documentation

`docs/README.md` is the index, with one page per module in `docs/modules`. Keep it in step with the
code: `python tools/check_docs.py` must pass.

## Current work

Before starting, read `docs/NEXT_SESSION.md`: it describes the project state, the user's goals,
the next stage, and how to build, test, run and commit.
