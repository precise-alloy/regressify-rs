---
name: product-analytics
description: 'Use when changing global PostHog tracking, analytics events or properties, event namespacing, telemetry opt-out, silent failures, or deployment analytics.'
---

# Product Analytics

## Start Here

[Shared analytics](../../../src/analytics.rs), [deployment orchestration](../../../src/desktop/deployment.rs), and [deployment docs](../../../docs/desktop.md#deploy-reports).

## Procedure And Invariants

1. Use `analytics::capture(object, verb, properties).await` from either CLI or desktop code. The shared client constructs `regressify_[object]_[verb]`; object and verb contain only nonempty ASCII letters, digits, and underscores. Properties must be a JSON object. Do not introduce unnamespaced SDK calls.
1. Keep PostHog initialization lazy and process-wide. Use the configured US Cloud project ingestion token, never deployment credentials or personal API keys. Do not store tokens in guidance or shared memory. Other apps sharing the project must remain distinguishable by the event namespace.
1. Capture anonymous events and disable person profiles and GeoIP enrichment. Opt-out is `DO_NOT_TRACK=1` or any entry at the marker `regressify/analytics-disabled` beside the outbox under `directories`' `data_local_dir` (a lookup error other than NotFound also opts out); it skips capture and purges at launch. `capture` rechecks it under the queue lock (`Outbox::push_unless`), which purge also takes, so an enqueue racing an opt-out is dropped rather than delivered. Dispatch rechecks the marker under that lock too (`with_opt_out_marker`, set only on the real queue), independently of purge success; a blocked sender retries the purge and idles. `Outbox::opt_out` writes the marker and purges inside one queue-lock scope, so no dispatch that checked before the marker existed can commit after opt-out returns. The marker is the only stored choice: the [About toggle](../../../src/desktop/ui/usage_data.rs) creates/removes it off the UI thread through `set_opt_out`, which also purges the queue when opting out (never in unit tests), and rereads it on open (GUI tests inject `UsageDataSource`, never the real path). [Windows setup](../../../installer/regressify.iss) uses `UsePreviousTasks=no`, starts its `analytics` task from the marker, never removes it during silent setup or in-app updates, and removes it on uninstall; [install.sh](../../../website/public/install.sh) writes it only with `DO_NOT_TRACK=1` and never removes it. Keep all three paths in sync. Opt-out is forward-only: never add a client call that deletes already-delivered events (anonymous IDs cannot identify them, and it would contact the network after opt-out); site removal is a manual maintainer action on request. Review properties at the caller: no credentials, browser state, local paths, target names, or report contents.
1. Await only the durable local enqueue. The [outbox](../../../src/analytics/outbox.rs) is per user, outside workspaces: cap at 100 records, evict oldest first, and expire at 30 days. Keep the event UUID, anonymous identity, properties and occurrence time stable across replays. Do not add delivery branches for new event types.
1. CLI/Desktop startup resumes delivery without collecting an event. An opted-out launch must purge committed and staged payloads without waiting for HTTP. Do not start detached processes, block the UI on requests, or couple delivery to the producer's Tokio runtime.
1. Only one sender at a time may issue an immediate SDK request across processes. Serialize the dispatch decision with purge/eviction; release the queue lock before waiting on the network. Acknowledge by UUID against current disk state; never resurrect removed records. Retry network/408/429/5xx failures with backoff, three attempts per round, 30 seconds per request. Persist retry eligibility; a delayed event must not block others.
1. Keep SDK setup, requests, timeout and cleanup silent. Do not return tracking errors or emit UI/progress/log messages. Do not enable panic capture, feature flags, or automatic exception tracking.
1. Emit `regressify_site_deployed` only at the shared provider-completion boundary for successful, validated public URLs. `file_count` and `total_bytes` come from final provider inventories, after optimization, while `original_bytes` records the pre-optimization byte count from the initial preparation inventory (equal to `total_bytes` when no optimization runs), without an extra file scan. Include cached paths and files kept on the site from an earlier deployment (counted by their recorded sizes); bytes exclude archive/transport overhead. Measure `duration_ms` before analytics delivery. Preserve original deployment results.
1. Unit tests must never initialize the production client. Test delivery using loopback servers and synthetic tokens. Set `REGRESSIFY_TEST_NO_ANALYTICS=1` on fixture CLI/Desktop processes so they cannot send **or purge** the real queue; `DO_NOT_TRACK=1` alone would delete it. Live publication or production analytics checks require explicit authorization.

## Checks

```sh
cargo test --lib analytics:: -- --include-ignored
cargo test --features desktop --lib desktop::deployment::
cargo fmt --all -- --check
```

The analytics filter includes one 33-second loopback test that measures the actual retry schedule and production request deadline. Cover interrupted sender replay, competing writers/senders, retention, opt-out, missing runtimes, permanent and transient failures, and successful/failing/private deployment gating. Keep exact inventory assertions in the existing provider fixtures. Then run the affected [Rust feature gates](../rust-feature-checks/SKILL.md).

## Maintain

Update [desktop docs](../../../docs/desktop.md), [install docs](../../../website/src/content/docs/docs/desktop-app/install.md), [AGENTS.md](../../../AGENTS.md), and [publishing memory](../../../.ai/memory/desktop-publishing.md) when event contracts or lifecycle behavior change.
