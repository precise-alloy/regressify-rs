# Browser Runtime

Verified: 2026-12-23

- [Fetch](../../src/test/interception.rs) clears `Referer` with an empty value.
  Same-job redirects also need an explicit URL; CORS redirects can lack a prior
  Fetch ID. Retain both ID aliases across sessions (`request_overrides_` tests).
- [Script hooks](../../src/test/hooks.rs) run in Chromium without Node: document-start
  `onBeforeScript`, then CSS/`jsOnReadyPath`/`onReadyScript` once per selected
  document after readiness and before actions, even with an empty worker PATH.
- User files need classic expression evaluation, not `Page::evaluate`'s function
  heuristic, which invoked a leading declaration in a multi-statement script.
  DOM readiness, hooks, [screenshot preparation](../../src/test/page_stability.rs),
  [selector capture](../../src/test/capture.rs), and [storage capture](../../src/test/storage_state.rs)
  use [current-document evaluation](../../src/test/runtime.rs) without a cached
  context ID. `hooks_do_not_reuse_destroyed_execution_contexts` in
  [hook tests](../../src/test/hooks.rs) disables Runtime events during local
  navigation and verifies CSS, both scripts, settling, screenshot preparation,
  and storage capture on each new document.
- [Action viewport filters](../../src/test/test_scenario.rs) share one predicate
  across the executor, tab-tracker guard, and save inventory. Strict-subset
  [preflight](../../src/test/test_suites.rs) validates full consumer/prerequisite
  contexts, while legacy actions stay unset. String and array filters share
  `Selectors` with scenarios and normalize through a borrowed-slice accessor;
  serialization preserves either form. Case variants are membership only;
  blank strings fail validation and unnamed captures accept only unset/null/empty lists.
- The ignored scenario `filtered_reference_and_test_manifests_preserve_baselines`
  runs real `ref`/`test`/failing `ref` against loopback pages and cached Chromium.
  It verifies ordered manifests and pixels, all-skipped final captures, scoped
  placeholders, peer isolation, and unchanged historical references.
- [Capture selectors](../../src/test/capture.rs) keep `save.selector` independent
  from scenario `selector` and retain save/`FINAL` filenames. The last applicable
  own save stays pending through closing hooks and replaces `FINAL`, not explicit
  plural `selectors` or a consumer's final after prerequisite saves. The ignored
  `selector_saves_and_final_captures_match_pixels_and_inventory` regression in
  [scenario tests](../../src/test/test_scenario.rs) checks pixels, filtering,
  placeholders, scroll, and explicit approval before and after clearing pending PNG markers.
- The [browser fixtures](../../src/test/browser_tests.rs) cover mobile clicks,
  shifts and iframe selector swaps. [Frame projection](../../src/test/runtime.rs)
  and focus check the CDP owner bound in the isolated world, not just a selector.
  [Targeted keys](../../src/test/keyboard.rs) check the original focused node;
  `key` follows current focus. The selector fixture covers cancelled chooser and object cleanup.
- [Initial navigation](../../src/test/runtime.rs) uses a bounded 60000 ms default,
  matching the legacy Node/VS Code runner. Omitted or zero
  `engineOptions.gotoParameters.timeout` uses that default; positive values
  override it independently of `elementTimeout` (still 30000 ms by default).
  The `navigation_timeout` unit regressions verified the original 30-second
  mismatch before the fix and cover default, zero, and positive overrides.
- The [CDP client](../../src/test/cdp.rs) must receive the navigation budget for
  `Page.navigate`; other commands retain their 30-second deadline. The ignored
  `navigation_default_allows_slow_document_responses` browser fixture failed at
  that internal cutoff before the fix, then passed with a 31-second response
  and confirmed that an explicit short navigation timeout still fails.
- [Target URL reads](../../src/test/runtime.rs) use `Page.getFrameTree`, not
  JavaScript evaluation. Navigation can invalidate a cached execution context
  before its destruction event is consumed. The isolated browser regression
  `url_reads_do_not_require_a_live_execution_context` failed with the original
  missing-context error before the change and passes afterward.
- Frame metadata separates `url` and `urlFragment`; URL matching needs both.
  An out-of-process iframe is absent from its parent's frame tree, so URL reads
  fall back to the already-attached frame session and still match the frame ID.
- The [browser fixtures](../../src/test/browser_tests.rs) exercise delayed
  cross-origin redirects, subsequent visible-selector waits, SPA query/fragment
  changes, URL timeout expiry, and frame-scoped URL matching. Run their ignored
  tests with the managed Chromium cache; do not use real credentials or baselines.
- The [lazy-load pass](../../src/test/page_stability.rs) bypasses CSS smooth
  scrolling and checks both offsets for a quiet window at the top even with
  settling disabled. Browser fixtures cover delayed, interrupted and blocked returns.
- [Settling tests](../../src/test/page_stability.rs) reproduce new font cycles
  without DOM mutations and hidden lazy images that never load. Check the current
  font promise after layout; distinguish failed faces from pending resources.
- The lazy-load pass now holds visible native/deferred image and picture sources
  and common lazy-loader backgrounds until ready, rather than accepting decoded
  placeholders. Intersections exclude clipped slides; growing page height is
  rechecked. The slow-image pixel fixture failed before the fix; delayed loopback
  resource, clipping, timeout-cleanup, and scenario-hover regressions pass.
  `lazyLoadScrollDelay` (250 ms, zero allowed) and `lazyLoadTimeout` (20000 ms,
  positive) cascade through all three scopes; CLI and desktop tests cover them.
- [Timed main-document evaluation](../../src/test/runtime.rs) uses the active
  tab's scenario CDP client for lazy loading and screenshot settling. Chromiumoxide
  checks expired commands periodically; use the 61-second [browser regressions](../../src/test/page_stability.rs)
  to cross two ticks, not a 31-second wait that may finish between checks.
- [Screenshot preparation](../../src/test/page_stability.rs) is shared by `save`
  and final captures: resolved delay, freeze, bounded settling, then freeze again
  for late animations. Initial animation stabilization also runs before lazy
  loading/actions; checkpoint preparation never repeats scrolling. `delay` resolves
  scenario -> workspace -> default, not through the suite; `postInteractionWait`
  remains final-only. The [save regression](../../src/test/test_action.rs) checks
  pixels, repeated checkpoints, opt-outs, and animations started by finish callbacks.
- [Caret suppression](../../src/test/page_stability.rs) runs even with freezing and
  settling disabled. Constructed sheets follow focus through same-origin frames
  and open shadow roots under strict CSP. Ignored caret fixtures verify sheet
  replacement, selection, focus, values and stable pixels across blink intervals.
- [Tab selection](../../src/test/tabs.rs) is explicit: `new` selects an unvisited
  direct popup of the active page (including iframe openers and `noopener`),
  `previous` steps through selection history, and `original` selects the initial
  page. [Tab actions](../../src/test/test_scenario.rs) recheck opener health before hooks, including returns via `closeTab`. URL filters share wait matching/replacements; multiple matches fail.
- Confirm `Fetch.enable` before resuming a popup. Batch Page and Network with
  resume; only the popup main frame with a matching Network ID may proceed
  before the Network reply (`rejected_fetch_setup_never_releases_a_protected_child`).
  Match launch emulation to the viewport: Chromiumoxide reapplies it to popups.
- [CDP](../../src/test/cdp.rs) records rejections before delivery. Basic Auth failures are tab-local; the original route outlives its listener to detect detach. Binary uploads can put unpaired surrogates in `request.postData`; recover the event without that preview (`request_overrides_preserve_binary_uploads`).
  [Tab confirmation](../../src/test/tabs.rs) drains selected Basic Auth traffic and checks detached frames by exact ID. Override jobs disable back/forward caching: cached frames retain detached targets.
- The [popup capture regression](../../src/test/test_scenario.rs) verifies actual
  `_blank` screenshot pixels, cross-origin Basic Auth and pre-script storage,
  persistence across tabs, once-per-document hooks, and return after popup closure.
- [Expanded actions](../../src/test/gestures.rs) use complete CDP gestures with
  owned input cleanup; the pinned bindings need explicit empty touchPoints and
  drag items arrays. Native HTML5 data and confined regular file drops are distinct.
  `pinch` releases an extra untracked touch ID before the final `touchEnd`/`touchCancel`
  because Chromium's `ForwardEmulatedTouchEvent` and `DispatchTouchEvent` both
  increment `active_touches_` on a second touch point, which otherwise leaves
  `touch_target_` locked and blocks subsequent OOPIF touch routing.
- [Touch setup](../../src/test/tabs.rs) sets `maxTouchPoints: 5` and pauses/configures
  OOPIF targets before first scripts, recursively, even in jobs without `switchTab`
  or `closeTab`.
- The ignored `expanded_actions_` [browser fixtures](../../src/test/browser_tests.rs)
  verify trusted events (`click`, `hover`, `drag`, `dropFiles`, `wheel`, `scroll`,
  `input`, `paste`, `selectText`, `focus`, `blur`, `tap`, `swipe`, `longPress`,
  `pinch`), cancellation, and strict dialogs/history across nested cross-origin frames.
