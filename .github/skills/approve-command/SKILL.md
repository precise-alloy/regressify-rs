---
name: approve-command
description: 'Use when changing regressify approve, scenario-scoped baseline promotion, explicit run selection, error marker gating, or preservation of unselected references.'
---

# Approve References

## Start Here

[Approve routing](../../../src/compare/actions.rs), [scenario and viewport promotion](../../../src/compare/report_gen.rs), and [atomic copying](../../../src/helpers/io.rs).

## Procedure and Invariants

1. Resolve the requested suite/run (validating explicit `run_id` portability) and validate capture inventory (including `.report-urls.json` when present) before mutation. Explicit run selection must not silently fall back to a different capture run.
1. Scenario-scoped approval needs trustworthy scenario capture metadata; refuse legacy/missing metadata rather than approving more than the user selected.
1. Skip failed capture placeholders, including malformed error markers. Preflight all non-error-marked candidate PNGs as regular valid images before mutating `bitmaps_reference`; promote complete files atomically and preserve good and unselected references.
1. Explicit run selection can reach an interrupted run. A valid PNG may still have a pending `.error.json` sidecar. Skip it like any failed capture; only [capture confirmation](../../../src/test/test_scenario.rs) can clear that marker.
1. Clear stale reference error markers only after a successful replacement. Report failed I/O as a process error, not an approved visual result.
1. After successful image replacement, preserve its original capture-log link through `promote_capture_log`, including the capture's recorded image simplification setting; a capture without one leaves the reference unrecorded, never inheriting the replaced reference's setting. Diagnostic-link failures warn without changing image results; image-digest checks must reject stale links. Approval creates no new capture execution or capture journal; its separate command journal records promotions/skips without replacing provenance.
1. Results approval pins one scenario and a capture key from the reviewed run. Match exact scenario metadata before deriving its viewport; promote only that viewport's reviewed captures. Preflight all selected PNGs before any promotion.
1. Recalculate the original report scope with saved thresholds/order/metadata after viewport approval. Keep failed siblings and unapproved viewports visible; ordinary CLI/Runs approval does not recompare the approved run.
1. Approval from a completed partial run, by viewport or CLI/Runs, then merges its approved non-failed captures into the latest older full-suite run and recalculates that run's existing report without progress events (`merge_approved_into_full_run`). Only keys the full run already has merge; a newer scoped source is never replaced. Validate everything before writing, including the full run's capture/manifest inventory (with or without a report), that every full-run report row names a distinct capture of that run with in-range thresholds and covers the inventory when marked complete, that reused scoped rows match their scenario, and that threshold manifests parse. Record each displaced capture journal in `pendingLogs` before replacing its link, and recompare with `DEFAULT_ASYNC_COMPARE_LIMIT` workers; a merge error after promotion says references were approved. See the [retention skill](../run-retention/SKILL.md).

## Checks

```sh
cargo test --lib compare::report_gen::tests
cargo test --lib compare::actions::tests
```

Use temporary output trees. Cover partial selection, failed/malformed markers, missing inventory, explicit run IDs, and copy failures without touching real baselines.

## Maintain

Update [command docs](../../../docs/commands.md), relevant desktop approval docs, and this skill. Keep comments and tests explaining why promotion is gated.
