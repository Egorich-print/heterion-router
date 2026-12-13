# Intelligence fixtures

**Every file here is synthetic.** None of them is a captured Artificial Analysis
or LMArena page: the tree has no real capture yet, and inventing one would be
fabricating provenance.

Why they exist: the parsers need a red-first contract that runs offline in CI.
The fixture text mirrors the wording recorded in plan §7
("scores N on the Artificial Analysis Intelligence Index") plus the fields the
snapshot record needs, so a changed expectation fails a test instead of silently
producing a wrong score.

Rules:

- a real page, when it is first captured by `scrape.py --confirm`, goes to
  `../raw/<date>/<source>/<slug>.txt` with its sha256 — never here;
- fixtures are addressed with a `synthetic:` source_url, and `import_snapshot.py`
  refuses synthetic records unless `--allow-synthetic` is passed for tests;
- when a fixture changes, change the test that pins it — a fixture is a contract,
  not sample data.
