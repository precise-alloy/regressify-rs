---
name: browser-storage-state
description: 'Use when changing persist/restore, cookies, origin-scoped localStorage, state-name validation, authentication, or environment-specific browser state files.'
---

# Browser Storage State

## Start Here

[Origin tracking](../../../src/test/storage_state.rs), [state paths and files](../../../src/test/capture.rs), and [request interception and authentication](../../../src/test/interception.rs).

## Procedure and Invariants

1. Validate portable state names before filesystem access. Use the active output directory's states folder, including site-env/custom-output isolation.
1. Validate cookies and exact HTTP(S) origins before browser injection. Keep each origin's localStorage isolated and restore it at the correct document lifecycle.
1. Preserve legacy-state compatibility deliberately; do not assign another origin's values to the current page during navigation or multi-origin capture.
1. Surface state-stream overflow/closure, malformed files, and write failures. Keep tracker shutdown tied to browser/scenario ownership.
1. Share origin tracking across a scenario's tabs. Install the tracker for Basic Auth even without tab or touch actions: page scripts can open a popup. Seed popup document scripts from live tracked state, register storage/auth listeners before resuming the target, and preserve origins from other tabs when persisting the selected page.
1. Close an owned popup after failed Fetch setup or listener loss, including Basic Auth alone. Queue handler exit and first overflow on the target tracker even without session detachment. Confirm target absence before accepting captures. Ignore unrelated sessions and preserve frame replacement. Without overrides, drain and recheck only the selected tab's Fetch queue, not healthy background traffic.
1. A checkpoint covers a fixed backlog. Check queued popup loss and in-progress cleanup under the same tab-state lock before confirming a capture. Never remove the listener and then await target lookup without publishing its cleanup state.
1. Keep each Basic Auth popup's failure latch alive by target through detach and destruction. A rejected continuation can arrive before or after listener removal; check the selected target only. Verify both continuation commands with `child_continuation_errors_survive_popup_removal`.
1. Use the same selected-tab rule for original listener errors during actions, queue draining and confirmation. Recheck the opener after `switchTab` and `closeTab` update selection, before applying ready hooks. Keep the original CDP registration alive after its listener stops: original session loss and override failures remain capture-wide.
1. Treat state, cookies, and Basic Auth as secrets. Never log their contents or place real account data in fixtures, reports, examples, or completion help.

## Checks

```sh
cargo test --lib test::storage_state::tests
cargo test --lib test::capture::tests
cargo test --lib config::basic_auth::tests
cargo test --lib basic_auth_popup_failures_are_contained -- --ignored
cargo test --lib basic_auth_tracks_script_popups_without_tab_actions -- --ignored
cargo test --lib original_auth_rejection_is_local -- --ignored
```

Use synthetic state and local origins. Cover legacy/new formats, multiple origins, invalid origin/path/name, environment isolation, navigation, and tracker failures. Run ignored live-browser tests explicitly only after checking prerequisites.

## Maintain

Update persist/restore sections in [action docs](../../../docs/create-action.md), [scenario docs](../../../docs/create-scenario.md), and this skill. Explain origin and restoration-order security decisions with concise comments.
