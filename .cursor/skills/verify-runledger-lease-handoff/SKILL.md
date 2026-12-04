---
name: verify-runledger-lease-handoff
description: "Model-check (TLA+) and row-shape-test (live PostgreSQL 18) the runledger-postgres expired-lease handoff between claim, worker and reaper. Use before and after any change to job lease claim, heartbeat, mark-running, completion, unstarted-claim release, reaper batch/deferral/ordering, or lease decoding (runledger/runledger-postgres/src/jobs/queue/{claim.rs,claim_ids.sql,release.rs,reaper.rs,reaper/batch.rs,failure_transition.rs,attempts.rs,lifecycle/*}, src/jobs/rows/lease.rs, runledger-runtime/src/reaper/cadence.rs), and when a review finding concerns lease fencing, reaper progress, attempt budgets or persisted lease values."
---

# Verify the Runledger lease handoff

The skill lives in one place for Claude Code and Cursor. Read [`.claude/skills/verify-runledger-lease-handoff/SKILL.md`](../../../.claude/skills/verify-runledger-lease-handoff/SKILL.md) from the repository root and follow it. Keep this frontmatter identical to that file's.
