# ADR-019: Dual Session Storage (SQLite + Markdown)

## Status
Accepted and implemented.

## Context
Sessions were stored only in SQLite (`data/sessions.db`). Users wanted human-readable copies for version control, sharing, and manual inspection.

A bidirectional sync (SQLite ↔ Markdown) was considered but creates a class of edge cases: conflicts, missing files, parsing errors, and divergence.

## Decision
SQLite remains the **single source of truth**. After each `save()` call, `SessionStorage` automatically exports the session to a Markdown file as a **derived, read-only export**:

```text
data/sessions/YYYY/MM/YYYY-MM-DDTHHMMSS-title-sanitized.md
```

Format:
```markdown
---
id: session-1
title: Kernel debugging
created: 2026-07-26T15:42:18Z
mode: chat
---

# Kernel debugging

## User
...

## Assistant
...
```

## Consequences
- No import from `.md` — eliminates a whole sync problem space
- Directory structure (`YYYY/MM/`) enables browsing by date
- `.gitignore` excludes `data/sessions/` (derived data)
- Metadata preserved in YAML front matter
