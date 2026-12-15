---
rsim: patch
---

Run trials concurrently in fixed-horizon runs. The `full` strategy no longer waits for every episode of one trial before starting the next, so runs with many trials and few scenarios now use the configured `concurrency`. Early stop, halving, pilot runs and shared entity guards still complete each trial first.
