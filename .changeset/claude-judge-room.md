---
rsim: patch
---

Give Claude judges 8,192 output tokens instead of 1,024. Models that think before they answer could use up the old limit on a long conversation, and the check then failed to score.
