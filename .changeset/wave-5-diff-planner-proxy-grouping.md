---
rsim: patch
---

Stop `rsim diff` planning advice from recommending hundreds of sources after a loss below the decision threshold (such as a one-trial loss under default `diff` or past `--margin`), and partition `rsim proxy` captures by message-prefix continuity and tool-surface/system-prompt compatibility so repeated trials become distinct trace seeds and auxiliary no-tools calls do not overwrite a tool-using conversation's final output.
