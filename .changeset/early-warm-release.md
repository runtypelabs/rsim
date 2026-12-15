---
rsim: patch
---

Live runs start sooner. With `wave_cache_warming`, each variant's other episodes now start as soon as the model begins its first reply. Before, every variant waited for the first episodes to finish. rsim streams that one call upstream and returns the same complete reply to the agent. If a provider rejects the streamed request with HTTP 400 or 422, rsim sends it again without streaming. Agents whose model calls don't go through rsim still release the run when their first episode ends.
