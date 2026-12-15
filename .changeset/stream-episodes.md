---
rsim: patch
---

Large runs use much less memory. `rsim run` now writes each episode to disk as it finishes instead of holding every transcript until the end. If a run is killed, its finished episodes stay in `episodes.<run id>.partial.jsonl` in the output directory. A completed run writes the same files as before.
