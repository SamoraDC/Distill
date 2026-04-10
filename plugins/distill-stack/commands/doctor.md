---
description: Explain how to audit the distill stack and avoid hook conflicts.
---

Audit the current Claude Code optimization stack for overlap between:
- semantic search tools,
- shell output rewriters,
- long-session compression,
- context auditing,
- usage analytics tools,
- and the local `distill statusline` fallback.

Warn clearly if more than one shell rewriter appears active.
