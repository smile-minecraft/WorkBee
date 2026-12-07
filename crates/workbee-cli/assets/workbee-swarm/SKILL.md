---
name: workbee-swarm
description: Dispatch parallel WorkBee bees (bee_spawn) for wide exploration, independent parallel edits, and multi-angle review — and when to just do the work yourself instead.
---

# WorkBee swarm dispatch guide

WorkBee is a parallel worker-bee layer under you (the main agent), exposed as the
`workbee mcp` tools: `bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`.
You keep the global picture, plan the decomposition, review every result, and merge.
Bees execute; you decide.

## When to dispatch bees

- **Wide exploration of an unfamiliar codebase.** Several `scout` bees mapping
  different subsystems in parallel (entry points, data flow, tests, build config)
  answer in the time one sequential pass would take. Give each scout a narrow
  question and disjoint scopePaths.
- **Independent parallel edits.** Changes in different modules with separate files
  and interfaces: one `editor` bee per module, each with its own scopePaths and
  branch. They cannot conflict if the scopes truly do not overlap.
- **Multi-angle review of the same diff.** Run `verifier` bees concurrently with
  different lenses (correctness, security, tests, performance) over one diff, then
  synthesize — do not just concatenate their outputs.
- **Long or repetitive verification.** Test suites, lint/typecheck sweeps, and
  log archaeology across many files are cheap to fan out and tedious serially.

## When to do it yourself

- **One- or two-line changes.** Spawning a bee costs more than the edit.
- **Design judgment that needs the whole picture.** Architecture calls, API-shape
  decisions, and anything where the right answer depends on context the bee will
  not have unless you paste it in — by then you have already done the thinking.
- **Tightly coupled edits.** If three files must change atomically to stay
  consistent, one careful pass beats three bees stepping on each other's assumptions.
- **Secrets, credentials, or production operations.** Never put key values in a bee
  task; bees name key variables, they do not receive key material.

## How to dispatch well

- **Decompose first, then spawn in one batch.** Parallel bees only pay off when
  they start together; spawning one, waiting, then spawning the next serializes
  the swarm. Write each task self-contained: objective, what not to touch,
  acceptance criteria, and the exact scopePaths globs it may write.
- **Pick the profile by job, not by habit.** `scout` for read-only mapping,
  `editor` for scoped writes in its own worktree, `verifier` for strict
  read-only checks. Profiles are also how `[llm.profiles.*]` picks the model,
  so a cheap scout model keeps exploration nearly free.
- **Bound every editor with scopePaths.** A bee that can only write its module
  cannot break another bee's work. Overlapping scopes between concurrent editors
  are a planning bug — fix the decomposition, not the bees.
- **Wait with convergence, not hope.** Use `bee_status` with wait mode `all`
  when you need every result before deciding, or `any` when the first finished
  bee unblocks you. Poll sparingly; let the wait block.
- **Review before you trust.** Read each bee's diff yourself, re-run its
  verification, and keep only changes you can explain. A bee's "done" is a claim,
  not evidence — the changed files and test output are the evidence.
- **Cancel stragglers decisively.** If a bee is redundant or stuck, `bee_cancel`
  it rather than letting it burn quota; note what you learned from its partial
  work first.

## A 60-second first swarm

In a fresh repository, spawn three `scout` bees in one batch — "map the entry
points", "map the test layout", "map the build/config" — each scoped to a
different part of the tree, then wait for all three and stitch their maps into
one overview. That is the whole pattern: decompose, fan out, converge, review.
