---
name: chromiumoxide-patterns
description: 'Use when changing Chromium launch, CDP commands, request interception, browser handler polling, page ownership, debug/headless behavior, or browser cleanup.'
---

# Chromium and CDP

## Start Here

- [Browser lifecycle](../../../src/test/browsers.rs): launch options and managed cache.
- [Scenario ownership](../../../src/test/test_scenario.rs): browser/page cleanup.
- [Tab ownership](../../../src/test/tabs.rs): popup initialization and selection.
- [Actionability helpers](../../../src/test/actionability.rs): CDP input helpers.
- [Selector/frame runtime](../../../src/test/runtime.rs): isolated contexts and targets.
- [Browser fixtures](../../../src/test/browser_tests.rs): isolated loopback tests.

## Procedure and Invariants

1. Reuse launch helpers and the pinned chromiumoxide API. Chromium is the only supported engine; reject unsupported browser settings before starting work.
1. Keep the CDP handler stream polled while using the browser. Retain ownership of the browser, handler task, and temporary profile through success and failure.
1. Preserve CI headless behavior even when suite/global debug is enabled. Do not add display workarounds or weaken sandbox settings to hide a launch failure.
1. `Page::find_element` is not an existence wait or an actionability guarantee. Use project helpers before interacting; inspect the pinned implementation instead of assuming what high-level click/hover methods dispatch.
1. Construct typed CDP parameters with their builders. Decode evaluation results to the expected type and propagate protocol, timeout, and JS execution errors.
   Register session cleanup before enabling chooser interception or acquiring remote object groups. Cancellation may drop a command future after Chromium received it but before its reply arrived.
1. Keep profile isolation and bounded launch/navigation shutdown. Distinguish a browser fetch/launch infrastructure failure from a failing website scenario.
1. Initial scenario navigation defaults to 60000 ms, independently of `elementTimeout`. Preserve positive `engineOptions.gotoParameters.timeout` overrides; omitted or zero values use the bounded default. Pass the navigation budget through CDP `Page.navigate` so the ordinary 30-second command timeout cannot shorten it. The overall scenario timeout still applies.
1. Read wait URLs from CDP frame metadata, not `location.href` evaluation: redirects can destroy cached execution contexts before invalidation arrives. Preserve query/fragment matching, target frame identity, and out-of-process frame session routing.
1. DOM readiness and document hooks use `runtime::evaluate_main_document`, which sends typed `Runtime.evaluate` without a cached context ID. Let Chromium select its current main document; `Page::evaluate` and `Page::evaluate_expression` can retain destroyed contexts during navigation. Preserve promise awaiting and JavaScript exception propagation, not blanket error retries.
1. Long lazy-load evaluation uses `Runtime::evaluate_main_document_with_timeout` on the existing scenario client with the resolved budget. Chromiumoxide evicts expired commands periodically, so a 31-second success does not prove support beyond its ordinary 30-second timeout. The ignored `lazy_loading_honors_timeouts_beyond_the_cdp_default` fixture waits 61 seconds to cross that interval.
1. Track popup targets before triggering actions. Use CDP opener identity even when `window.opener` is null. Confirm Fetch setup before resuming a protected target. Batch popup `Page.enable`, `Network.enable` and storage setup with `Runtime.runIfWaitingForDebugger`; awaiting renderer-dependent replies first can deadlock. Never resume an unprotected target after override setup fails.
1. Keep launch-time emulation aligned with the capture viewport: chromiumoxide applies it to every new page and can overwrite a separately configured popup. Disable `chromiumoxide`'s automatic `session_recovery` and child-target domain initialization (`disable_session_recovery().disable_child_target_init()`) so closing popup tabs or loading cross-origin iframes never triggers background CDP sessions against Regressify's per-session state.
1. Touch capability does not propagate to OOPIF targets. Touch jobs install the tab tracker even without switchTab; recursively pause/configure iframe targets before scripts, including popup children. Keep failed setup visible through tracker health rather than enabling touch only when an action starts.
1. [Interception](../../../src/test/interception.rs) shares one Fetch listener per session for Basic Auth and request overrides. Enable Network on every covered target for CORS redirect IDs. Carry filtering across sessions and preserve preflight fields. Clearing `Referer` requires an explicit empty value and reasserting the URL on same-job redirects. Test what the server receives, not just the CDP payload.
1. Chromium can emit unpaired UTF-16 escapes in the optional `request.postData` preview. Recover only affected Fetch and Network request events, keep routing metadata strict, and never log the raw message. Leave the body with Chromium; `request_overrides_preserve_binary_uploads` checks the received bytes and subsequent requests.
1. Gate popup requests until setup succeeds. The initial main document can block the Network reply; require its `Network.requestWillBeSent` ID and the popup target ID as `frameId` on both events. An iframe can be the first Document in a blank popup. Test a held reply separately from a withheld command. Track redirects under both Network and Fetch IDs; retire both aliases together.
1. Route interception events on the [connection task](../../../src/test/cdp.rs) before buffering in bounded session queues. Record overflow at enqueue time, shared across override sessions but local to each Basic Auth-only listener. Keep target setup separate and preserve general navigation events. Never evict a live redirect policy: Fetch-only chains may lack a terminal event, so fail at the shared capture limit.
1. Distinguish original, popup and frame Fetch sessions. The scenario owns the original route so the connection task observes detach before tab tracking starts and after listener failure. Popup and frame routes follow their listeners. Rendering has a separate session; allow unrelated detaches and iframe replacement.
1. Keep a detached override frame pending, including session loss during setup, until destruction, exact `Target.getTargetInfo` absence, or a prepared replacement. `Target.getTargets` can omit a live paused iframe. Never block the event tracker waiting for a replacement.
1. Disable the back/forward cache only for jobs with resolved request overrides. Cached pages can retain detached iframe targets across navigations. Verify navigation away and back with `prior_document_frame_does_not_block_captures_after_navigation`.
1. Latch non-cancellation Fetch rejections on the connection task before reply delivery, even for unmatched requests and auth challenges. Keep local validation and timeout errors sticky too. Test an independently closed child with a real rejected reply withheld from its listener.
1. Track outstanding continuation replies through listener retirement. A target checkpoint does not prove that earlier commands on other sessions have settled. Check the original deadline before CDP submission, on reply and on pruning. A queued command can outlive its caller. Only timely cancellation is benign. Test delayed settlement separately from delayed listener delivery.
1. Before confirming a capture, checkpoint the serial target tracker and then the Fetch listeners. Recheck the tracker for replacement sessions after each drain. Drain each session once within one deadline, not until network idle.

The runtime uses a vendored selector engine for CSS/text/XPath/shadow DOM and CDP contexts for cross-origin frames. Preserve that contract rather than substituting raw querySelector. All user scripts execute inside Chromium; do not launch Node or attach Playwright. Use explicit expression evaluation for classic scripts rather than implicit function-call detection.

## Checks

```sh
cargo test --lib test::browsers::tests
cargo test --lib test::actionability::tests
cargo test --lib test::runtime::tests
cargo test --lib test::interception::tests
cargo test --lib test::cdp::tests
cargo test --lib expired_queued_continuations_leave_requests_paused -- --ignored
cargo test --lib test::browser_tests::request_overrides_ -- --ignored
cargo test --lib rejected_fetch_setup_never_releases -- --ignored
cargo test --lib protected_popup_detach_and_overflow -- --ignored
cargo test --lib child_continuation_errors_survive_popup_removal -- --ignored
cargo test --lib retired_override_sessions_wait -- --ignored
cargo test --lib original_fetch_detach_invalidates -- --ignored
cargo test --lib live_frame_session_loss_blocks -- --ignored
cargo test --lib capture_waits_for_in_flight_and_queued -- --ignored
cargo test --lib -- --ignored popup_document_can_bootstrap capture_waits_for_replacement_frame
```

Run `cargo test --lib test::browser_tests::navigation_ -- --ignored` with managed Chromium to cover a 31-second document response, explicit timeout expiry, full load, and network idle. The slow-document fixture must cross the ordinary CDP command deadline; do not shorten its delay below 30 seconds.

For live browser changes inspect the relevant ignored fixture and its managed Chromium prerequisite. Verify headed local behavior, headless CI, launch failure, and cleanup after action error/cancellation; never use a personal browser profile.

For URL reads, explicitly run `url_reads_do_not_require_a_live_execution_context` and `url_waits_follow_delayed_redirects_and_same_document_navigation` with `--ignored`. Run the frame interaction fixture as well; the main frame tree does not include out-of-process iframe URLs.

## Maintain

Update [command docs](../../../docs/commands.md), relevant [action docs](../../../docs/create-action.md), and this skill when launch or API contracts change. Explain lifecycle ownership and platform-specific flags in code.
