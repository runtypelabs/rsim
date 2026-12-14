---
rsim: minor
---

Wire `PricingArgs` (`--pricing-file`, `--pricing-source`, `--no-pricing-fetch`) into `rsim regrade`, surface missing decision-model pricing explicitly in `--plan` and receipts instead of a generic scoring failure, clarify `--plan` budget output as a configured cap rather than a spend estimate, and include failing child check labels on `all`/`any`/`not` combinators in regrade receipts.
