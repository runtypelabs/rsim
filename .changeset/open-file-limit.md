---
rsim: patch
---

`rsim` and `rsim-runner` now raise their own open-file limit at startup, up to 65,536 or the system's hard limit. Before, runs at high concurrency failed on machines with a low default, such as 256 on macOS or 1,024 on many Linux systems.
