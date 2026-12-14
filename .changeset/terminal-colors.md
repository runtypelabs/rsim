---
rsim: patch
---

Add TTY-aware semantic ANSI terminal colors to `rsim run`, `rsim fork`, `rsim diff`, and the pre-run `plan:` notice (respecting `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, and `TERM=dumb`, while keeping piped and `--json` output plain text).
