# Outstanding Issues

Current verification gaps and dated resolution history. Entries marked resolved
are historical evidence, not open implementation tasks.

## Desktop suite deletion and scenario selection (2026-12-23)

- Resolved: [Scenarios](src/desktop/ui/navigation.rs) keyed selection, log, and
  reference lookups by `displayName`, so suites with one never highlighted
  multi-selected rows and kept per-scenario Run Test disabled. Lookups now use
  the suite file name; the [GUI regression](src/desktop/ui/tests.rs) covers it.
- Resolved: Test suites context Delete could not remove several checked suites.
  [Bulk deletion](src/desktop/ui/files.rs) snapshots every target before
  confirming, refuses suites changed or reloaded meanwhile, reports unreadable
  targets per suite, and saves activity once. Known limit: any unparseable
  suite still blocks deletion because artifact ownership cannot be verified.
- Resolved: a shadowed suite file (same stem, lower-priority format) could join
  the name-keyed [suite selection](src/desktop/ui/navigation.rs) and put the
  winning suite into a bulk deletion. Only exact catalog paths are selectable now.
- Open: [bulk deletion](src/desktop/workspace.rs) verifies artifact ownership
  and stages shared report snapshots per target, so deleting N suites rescans
  the remaining suites and snapshot tree N times. Batching ownership checks
  and staging must keep per-suite conflict checks and rollback.

## Cloudflare Worker-scoped deployments (2026-12-23)

- Resolved: a public Worker with preserved routing still required
  account-wide subdomain access. The [client](src/desktop/deployment/cloudflare.rs)
  now handles HTTP 403/code 10000 by checking the selected Worker's own URL.
  A live Worker Edit token reproduced that denial, then successfully published
  a synthetic report and a cached redeployment without changing routing.

## Browser request overrides (2026-12-23)

- Resolved: Chromium's binary POST preview could break [CDP decoding](src/test/cdp.rs),
  causing navigation timeouts or `CDP connection closed` even for unmatched
  requests. The [loopback regression](src/test/browser_tests.rs) checks exact
  upload bytes, a rewrite, a subsequent request and screenshot confirmation.

## Browser request overrides (2026-12-22)

- Resolved: [staging owner writes](src/helpers/io.rs) retain the temporary
  filename pattern recognized by older Desktop versions after an interruption.
- Resolved: [terminal saves](src/test/test_scenario.rs) could be promoted
  before a closing hook triggered an interception failure. The final
  checkpoint now runs before confirmation without delaying earlier saves.
- Resolved: [queued Fetch commands](src/test/cdp.rs) could resume a request
  or answer an authentication challenge after timing out. The connection now
  checks expiry before submission; both pause IDs remain usable in Chromium.
- Resolved: [tab actions](src/test/test_scenario.rs) could run hooks on a
  failed Basic Auth opener or hide its failure by immediately switching
  away. Both switch and close now check the destination before hooks.
- Resolved: a late success or cancellation could retire an expired Fetch
  command before the next timeout check. [CDP](src/test/cdp.rs) now records
  expiry before releasing the pending entry on both reply and pruning.
- Resolved: [confirmation](src/test/tabs.rs) could finish while a continuation
  from a removed popup or frame was still outstanding. A controlled late-reply
  fixture now covers rejection and normal cancellation for both targets.
- Resolved: [scenario health checks](src/test/test_scenario.rs) no longer
  reject a healthy selected popup for a Basic Auth request error on its
  opener. The original Fetch session remains monitored after listener exit.
- Resolved: [atomic writes](src/helpers/io.rs) could exceed the filename
  limit when adding a temporary suffix to a valid screenshot marker. Short
  temporary names now support long saves without changing published filenames.
- Resolved: Chromium kept detached frames from a previous page alive in its
  back/forward cache, blocking the next capture. [Override jobs](src/test/browsers.rs)
  now reload history entries; the navigation fixture verifies a new frame session.
- Resolved: explicit approval could promote an interrupted run's last PNG
  before confirmation. [Capture](src/test/capture.rs) now writes a pending
  error sidecar before every PNG; only successful confirmation clears it.
- Resolved: [frame confirmation](src/test/tabs.rs) keeps session loss pending
  through replacement or confirmed absence, even during setup. Chromium's
  target list omitted a live paused iframe; an exact target lookup found it.
- Resolved: [Basic Auth capture confirmation](src/test/tabs.rs) now drains
  the selected tab's queued and in-flight continuations before rechecking
  health, without waiting on healthy background tabs.
- Resolved: a blank popup's first iframe document could bypass setup.
  [Fetch](src/test/interception.rs) now checks both the main frame and
  request ID before allowing an initial document through early.
- Resolved: [YAML Data](src/helpers/unique_json.rs) no longer treats nested
  keys named `requestOverrides` as configuration. Same-format saves retain
  non-finite values in these mappings and lists. JSON conversion rejects
  them rather than turning an invalid header into a removal.
- Resolved: a screenshot could succeed after the original page lost Fetch.
  The [CDP router](src/test/cdp.rs) now records the exact session loss even
  before tab tracking starts. The pending capture stays invalid.
- Resolved: a [selected popup](src/test/tabs.rs) could lose a Basic Auth
  continuation error on closure. The failure now stays with that target
  without invalidating a healthy opener.
- Resolved: [YAML data saves](src/desktop/workspace.rs) again preserve
  non-finite numbers on unrelated edits. Duplicate keys and non-finite
  override values still fail validation.
- Resolved: [JSON Source](src/desktop/document.rs) now distinguishes syntax
  errors inside request overrides from redacted duplicate-key diagnostics.
- Resolved: [tab confirmation](src/test/tabs.rs) could miss popup handler loss
  just after a checkpoint or during a target lookup. The selected popup now
  fails immediately; the opener waits for confirmed cleanup with Basic Auth alone.
- Resolved: a popup could close between Chromium rejecting a continuation
  and the listener reading its reply. The [CDP connection](src/test/cdp.rs)
  now records the rejection first, including for authentication challenges.
- Resolved: [scenario setup](src/test/test_scenario.rs) now tracks script-opened
  popups for Basic Auth even without tab or touch actions. A loopback challenge
  verifies credentials reach the popup without an authenticated opener.
- Resolved: [YAML Source](src/desktop/document.rs) could show a clean draft
  for a repeated destination or header that Save rejected. Source now reports
  duplicates before schema validation without rewriting the draft.
- Resolved: a stopped Basic Auth handler could leave a background popup paused
  without detaching. The [tab tracker](src/test/tabs.rs) now closes it on
  handler exit or overflow and checks that it is gone before accepting the opener.
- Resolved: [Fetch](src/test/interception.rs) now retains failures to continue
  unmatched requests and auth challenges across child removal when overrides
  are enabled. `child_continuation_errors_survive_popup_removal` covers both.
- Resolved: [child request queues](src/test/cdp.rs) now record overflow before
  a closing target can discard the failure. [Popup tracking](src/test/tabs.rs)
  verifies closure if the installed interception session detaches. The
  `protected_popup_detach_and_overflow` fixture covers normal closure,
  unrelated sessions, live popup detachment and Basic Auth isolation.
- Resolved: [Fields](src/desktop/schema.rs) and [profile script output](src/config/replacements.rs)
  could discard duplicate headers. Both now reject repeated keys without
  printing rejected override data.
- Resolved: [popup setup](src/test/tabs.rs) now distinguishes lost sessions
  from closed targets. Basic Auth captures wait for cleanup. Per-session
  [request queues](src/test/cdp.rs) isolate busy peers, and
  [redirect tracking](src/test/interception.rs) fails at capacity rather
  than retaining Fetch-only chains without a bound.
- Resolved: a redirect losing its Network ID could also lose header filtering.
  [Interception](src/test/interception.rs) now indexes the active policy by
  both IDs. [Tab confirmation](src/test/tabs.rs) drains replacement frame
  sessions within the original deadline and verifies popup disappearance
  before ignoring a failed close.
- Resolved: non-object rules and duplicate keys inside malformed header values
  could appear in CLI errors. [Rule parsing](src/types/regressify.rs) and the
  [suite pre-parse](src/helpers/unique_json.rs) reject both without echoing input.
- Resolved: [capture confirmation](src/test/test_scenario.rs) could succeed
  while setup for an unselected popup or a Fetch continuation was pending.
  Delayed-reply regressions now check queued and in-flight work before a
  screenshot can be promoted. [Popup cleanup](src/test/tabs.rs) closes failed
  Basic Auth popups instead of resuming them without a listener. A stopped
  background Basic Auth listener no longer vetoes the selected tab.
- Resolved: a failed override during a selector screenshot could leave a PNG
  that `ref` promoted and reported as passing. [Scenario capture](src/test/test_scenario.rs)
  now invalidates just the pending target. The `request_overrides_late_errors`
  regression covers terminal saves, finals, multiple selectors and prior baselines.
- Resolved: popup requests could continue without Network tracking, and a
  redirect gaining a Network ID could lose its previous Fetch-only policy.
  [Interception](src/test/interception.rs) now waits for tracking and checks
  the prior Fetch ID on a miss. Chromium restores `User-Agent` and
  `Accept-Language`, so preflight now rejects removal of these two headers.
- Resolved: [child setup](src/test/tabs.rs) could resume a popup or frame
  without confirming interception. A rejected `Fetch.enable` now fails the
  scenario without releasing that child. The iframe document redirect test
  also showed that a header-only change could leave `Referer` on the wire.
  Reasserting the redirect URL makes Chromium apply the referrer change.
- Resolved: [regex validation](src/config/request_overrides.rs) now accepts a
  trailing extended-mode comment, and [desktop validation](src/desktop/document.rs)
  no longer mistakes a `delay` request header for a numeric capture setting.
- Resolved during development: Chromium restored original custom headers on
  redirects after a cross-origin rewrite, and kept explicit referrers across
  hops. [Interception](src/test/interception.rs) now scopes overrides per hop
  and carries filtering by Network ID. The [loopback regression](src/test/browser_tests.rs)
  `request_overrides_filter_redirect_chains_and_preserve_preflights` reproduced
  the leak on 307 and 302 redirects inside a cross-site frame until Network
  was enabled on that frame before Fetch.

## Release build time (2026-12-21)

- All eight [v2.7.4 builds](https://github.com/precise-alloy/regressify-rs/actions/runs/50257225585)
  missed their Rust caches. The release caches alone occupied 5.16 GiB after
  warming, and one PR had another 3.68 GiB that tags could not use. Only
  `master` now saves Rust caches; the standalone GUI build and MCP catalog
  restore existing check caches instead of adding independent copies. Check
  the next hosted tag for reuse; the exact cause of eviction was not recorded.
- Resolved in source: Windows packaging waited another 12m31s for Intel macOS
  on that run. The [release workflow](.github/workflows/tuyen-release.yml)
  now gates packaging on the Windows payloads alone. Publication still waits
  for all platforms. Hosted scheduling and time savings remain unverified.

## Desktop Runs layout and scrolling (2026-12-21)

- Resolved: [Runs](src/desktop/ui/runs.rs) repeated every selected suite's
  inventory in a wrapping header above all tabs. Selection and refresh now sit
  inside the scrolling Suites checklist with the existing per-suite counts.
  `runs_large_selection_keeps_details_inside_suites` covers a live 24-suite
  selection at the minimum window size.
- Resolved: [Activity](src/desktop/ui/runs/activity.rs) built all expanded job
  controls on every frame and scanned the jobs separately for each suite.
  `activity_scroll_keeps_large_runs_bounded_and_targets_the_visible_job` covers
  1,200 interleaved jobs, variable heights, late suites, resizing, scroll
  position, failure filtering and the exact log opened from the last row.

## Browser action reliability (2026-12-18)

- Resolved: [actionability](src/test/actionability.rs) checked stability before
  scrolling. In Chromium a scroll handler hid and moved a button, but the
  transparent button still won the hit test and received an early click.
  Consecutive post-scroll samples now check visibility, the enabled state
  (including disabled button ancestors), geometry and frame coverage together.
  See `expanded_actions_wait_for_post_scroll_readiness` in the
  [browser fixtures](src/test/browser_tests.rs). The fixture also covers
  subpixel jitter, which exact geometry comparisons incorrectly rejected.
- Resolved: a `mousemove` handler moved a button and the following trusted
  mouse press hit the background. [Pointer actions](src/test/gestures.rs)
  recheck the target after movement without replaying presses. The
  `expanded_actions_` fixtures cover moving targets, disabled-on-entry
  controls, multi-click removal and cross-origin file choosers. Hover now
  distinguishes a modifier-triggered overlay from a preview shown after a
  trusted pointer event reached the target.
- Resolved: [hover](src/test/gestures.rs) could accept a target that moved
  offscreen after entry or reject a live hit when page listeners stopped
  event propagation. The `expanded_actions_` fixtures reproduce both cases.
  Clipped targets, including those displaced inside a scroll container,
  are reacquired; only covered or replaced previews require
  evidence of entry.
- Resolved: `expanded_actions_refuse_stale_presses` reproduced an invalid
  drag sending modifier and movement events, and stale mouse-downs after
  reading a drag endpoint or checkbox state. Both paths now revalidate the
  hit before pressing. The same fixture reproduced a button replacing the
  checkbox at identical coordinates. Check and uncheck now read state and
  test the hit on the same native control in one evaluation. File chooser
  interception precedes the final approach.
- Resolved: cancelling a [file chooser](src/test/runtime.rs) left interception
  active on the scenario connection. Each session now owns cleanup before
  enablement. The live selector fixture opens a separate intercepted chooser
  and verifies the cancelled session receives no event.
- Resolved: a paste handler could shift focus and cause a different field to be
  cleared and overwritten. [Targeted keys](src/test/keyboard.rs) now verify
  the original focused node before editing, including after page handlers,
  typing delays and modifier presses. Reproduced with synthetic fields in
  `action_keyboard_selection_and_navigation_work_in_frames`.
- Resolved: [frame focus checks](src/test/runtime.rs) could follow a sibling
  after an iframe selector changed. The cross-origin selector regression now
  checks the active frame owner's CDP ID, including after focus moves.
- Resolved: `expanded_actions_keep_the_resolved_frame_on_pointer_entry`
  reproduced mouse-down on a sibling that inherited the frame selector.
  Scroll and projection now check the resolved owner in the same evaluation.
  Focus checks no longer acquire remote object handles. Frame resolution
  uses cancellation-safe CDP object groups.
- Resolved: [select](src/test/test_action.rs) timed out when the page loaded
  options on focus. The same main-document and cross-origin fixture now
  verifies focus before option loading and during the change notification.
  Replacements delayed beyond `actionabilityTimeout` are now retried until
  the option deadline, including the last partial poll interval, without
  replaying a successful selection. Timeouts retain the last unmet condition.
- Resolved: [scroll](src/test/test_action.rs) centered the document before
  applying relative offsets to `body` and `html` and emitted an extra synthetic
  scroll event. Chromium now advances from the current scroll position and
  delivers its own events in the main document and frames. The optional event
  wait uses a Rust deadline so a throttled page timer cannot turn an
  acknowledged scroll into a failed action. The expanded browser fixture
  checks distinct warnings for a missing event and a failed observation,
  exact offsets without replay, and failure of the initial scroll command.

## First-run guidance (2026-12-17)

- Resolved: the [README](README.md#install) described the macOS/Linux script as
  CLI-only and implied that the piped scripts were verified before execution.
  The scripts verify the downloaded installer or archives, and both install
  Desktop and CLI by default. The [quickstart](website/src/content/docs/docs/getting-started.md)
  now distinguishes the desktop-only ZIPs from installation with the CLI and
  uses the actual starter suite instead of requiring Rust or a separate demo site.

## Screenshot Resource Settling (2026-12-17)

- Resolved: [settling](src/test/page_stability.rs) could capture fallback text
  during a new font load without a DOM mutation, or time out on hidden lazy
  images in hidden subtrees, including closed `details` panels that still
  report client rectangles. Both failures reproduced in managed Chromium.
  Settling now rechecks current font readiness, image sources and visibility
  within one deadline. Failed faces and timeout conditions are separate warnings.
  A timeout alone is not evidence of a font failure.
- Resolved: Chromiumoxide's ordinary request timeout ended a 70-second settle
  wait after about 31 seconds. Both checkpoints and finals now use the active
  tab's [timed evaluation](src/test/runtime.rs), as lazy loading already did.

## Dependency Update Checks (2026-12-02)

- Resolved 2026-12-17: `sha1` 0.11 digest output no longer implements
  `LowerHex`, breaking desktop builds. [Netlify](src/desktop/deployment/netlify.rs)
  now encodes each byte as two lowercase hex digits for manifest generation,
  upload verification and [incremental reuse](src/desktop/deployment/incremental.rs).
- Resolved: after the PostHog SDK upgrade, two loopback tests expected the old
  batch API and the sender relied on the SDK to reject future timestamps. The
  [delivery tests](src/analytics/delivery_tests.rs) now use the current capture
  endpoint and per-event acknowledgements; a clock rollback after queue
  selection leaves the event pending without sending or spending a retry.
- The website deploy stopped at `astro check` with TypeScript 7. The
  [website](website/package.json) stays on TypeScript 6; its frozen install
  also uses the patched `astro2tsx` binding with matching WASM runtime peers.
- GitHub launched an npm security update for `react-router` against the Bun-only
  frontend. Its [scheduled updater](.github/dependabot.yml) already uses Bun.
  The [frontend lockfile](frontend/bun.lock) and embedded report now use the
  patched router. No npm lockfile is needed there.
- Open, separate from those jobs: the Biome 2.6.9 bump leaves eight warnings
  in the frontend CSS and browser tests. `bun run lint` treats warnings as
  errors in the [snapshot asset workflow](.github/workflows/snapshot-assets.yml).

## Report Route Cache Policy (2026-11-27)

- Resolved: Netlify and Cloudflare match `_headers` against the requested path,
  also when `/suites/*` rewrites it to the entry page. The extension rules gave
  capture routes such as `/suites/<suite>/images/<capture>.png` the immutable
  one-year policy, so browsers and the CDN kept an old report page, and its old
  manifest, until a forced reload. Suite IDs containing dots could also receive a
  JSON Content-Type on the HTML page. Policies are now scoped by published directory.
  Azure applies the first route matching the requested path, also to
  `navigationFallback` responses, so its extension route had the same effect;
  unmatched report routes got Azure's default `public, must-revalidate, max-age=30`.
  Azure routes now match the same directories, and a `/suites/*` rewrite route gives
  report routes `no-cache`. The
  [hosting regression](src/snapshot/site.rs) models each host's rule matching.
  Live Cloudflare, Netlify and Azure deployments and the SWA emulator reproduced
  the old policy and verified the new one, including a full fixture report. A browser
  that already cached a capture route keeps that stale copy until a reload; Firefox
  honors `immutable` on ordinary reloads and may need a forced reload.

## Linux Lease Handoff (2026-11-26)

- Resolved: run-history, desktop update, Chromium install and analytics sender
  leases relied on closing their file to release ownership. A descriptor inherited
  during a concurrent fork could keep the lock held after normal lease teardown.
  These leases now explicitly unlock;
  live owners still reject conflicting requests immediately. The
  [regression](src/helpers/locks.rs) holds a duplicate open during handoff.

## Action and Screenshot Selectors (2026-11-19)

- Resolved: website-only deployment of the `v2.4.4` catalog failed because
  Worker tests required unreleased CSS guidance. Catalog tests now enforce the
  wording; the Worker tests verify delivery of the supplied release content.
- Resolved: `hide`/`remove` could report success for Playwright-only or
  shadow-only targets without styling any matching element. The actions now
  wait using native document CSS and add a rule to the document's inspector
  stylesheet. Inline styles can be blocked by CSP; action rules in a page's
  adopted stylesheet list disappeared when the page replaced that list.
  Verified computed styles after a theme switch under strict CSP in the main
  document and a cross-origin frame.
  Frame `save.selector` also uses native CSS, as main-document
  captures already did; `frame` itself still accepts action selectors.
  The two `css_only_selectors_in_` Chromium regressions reproduce the original
  failures and check the CSS-only boundary.
- Resolved: timing out an action after `CSS.enable` could leave stylesheet
  events on the scenario connection. Mask insertion now owns a separate CDP
  connection. A Chromium fixture cancels a pending command after both domains
  are enabled, changes a stylesheet, and checks the scenario event stream.

## Link Styles (2026-11-18)

- Resolved #18: snapshot and landing text links (breadcrumbs, back link, suite
  names, footer, capture URLs, landing site links, Markdown) share default,
  hover, and visited colors with an underline and pointer cursor, each at least
  4.5:1 on its surfaces. The `text links show` browser test and `landing.spec.ts`
  check colors, underline, and cursor on every converted link; `:visited` is
  checked through its declared rule (see the test).
- Resolved #19: desktop external links (About, deployed site URL, capture
  Reference/Test URLs) use `design::ExternalLink` with the snapshot report's
  link, hover, and visited colors; a URL turns visited only after it opened
  successfully this session. The in-app `outdated` filter keeps neutral colors. Visited state is not
  persisted. `external_links_open_` and the palette contrast test cover it; the
  native rendering was not inspected in a screenshot.

## Snapshot Frontend Tailwind Migration (2026-11-17)

- Resolved: the snapshot frontend's React components now use Tailwind utilities
  ([styling notes](frontend/README.md#styling)); `src/styles.css` dropped from
  2,131 to about 455 lines and keeps only tokens, element defaults, and the
  classes shared with the [Rust landing renderer](src/desktop/landing.rs) and
  Markdown subheadings. Computed styles of every element matched the previous
  dev build across 13 routes, five widths, both themes, and resting, hover,
  focus, Settings, suite-menu, and Info states (only sub-pixel viewer margins,
  which also vary between baseline runs, differ).
- Not covered by the computed-style comparison: the landing status widget and
  viewer interactions the harness does not open (panning, wipe drag, crosshair).
  They were converted rule by rule and are covered by the browser tests.
- Observed: `comparison images are centered without labels and oversized images
  stay reachable` (desktop and mobile) and `image viewer drags three fitted lanes
  together within their edges` (mobile) each failed once in a full run and passed
  on reruns, before and after the migration, so they may be timing-sensitive.

## Website Tailwind Adoption (2026-11-17)

- Resolved: the website's components, layouts, and pages now use Tailwind CSS v4
  utilities themed by the design tokens, with no `<style>` blocks
  ([styling notes](website/README.md#styling)). Computed styles of every rendered
  element matched the previous build on all nine routes, in light and dark, at
  1280px and 390px, in resting, hover, focus, and open states, for offline and
  release builds. Remaining differences were only equivalent serializations
  (background position, repeated transition lists).
- Open, pre-existing: the About page title renders at body size (16px). Its old
  rule used `--text-xxl` and `--leading-xxl`, which tokens.css does not define,
  so the size fell back to the inherited value. The conversion keeps that size
  (`text-md`); choosing a display size is a design decision.
- Not covered by the comparison: the blog post layout (no posts exist yet) and
  the image viewer while open. Both were converted rule by rule.

## Scenario-Scoped Run Approval (2026-12-18)

- Resolved: after a scenario-only Test, Activity Open Report showed the older
  full-suite report because selecting a scenario also selects its suite, which
  routed to the saved default. It now opens the executed run. Approving there
  merges approved captures into the latest full-suite run and recalculates its
  report (`scoped_` tests and `activity_open_report_opens_the_finished_scoped`).
- Resolved: a scenario-only run became unreachable after a later run of another
  scenario. Editor Open Scenario Report now opens the newest run that captured
  the selected scenario and lists only that scenario; leaving the Results tab
  returns to the full-suite reports (`editor_scenario_report_opens`,
  `scenario_report_shows_one_scenario_until_results_is_left`).
- Resolved (PR review): Open Scenario Report looked up the saved catalog by the
  draft's selection index, so an unsaved reorder opened another scenario's run.
  It now derives the selected draft scenario's stable ID and hides while Source
  checking is stale
  (`editor_scenario_report_follows_the_draft_scenario_after_an_unsaved_reorder`).
  The merge also validates the full-suite report's rows, its capture/manifest
  inventory, and its threshold manifests before writing (`scoped_approval_rejects_`).
  URL-only manifests from before `scenarioId` count as legacy metadata, so those
  runs open unfiltered (`run_scenario_ids_treat_url_only_manifests_as_legacy`).
  The merge refuses linked suite, run, and `html_report` directories before
  writing, as viewport approval does (`scoped_cli_approval_refuses_a_linked_html_report_before_merging`).
- Resolved (second PR review): the merge now records the full run's displaced capture
  journal in `pendingLogs` before replacing its link, and cleanup attributes copied
  links to their source run via `.merged-captures.json`
  (`cleanup_removes_journals_displaced_or_copied_by_a_scoped_merge`). It also checks
  full-run row thresholds, scoped rows' scenario IDs, the uncompared run's inventory,
  and complete-report coverage before writing, and recompares with the bounded
  default worker count. Restored Activity matches executed suites by membership,
  Results no longer rebuilds a scenario scope from the previous catalog while
  loading, and Open Scenario Report ignores Run name.
- Open (pre-existing): approval, test captures, and the scoped merge write artifacts
  under the shared artifact lease that snapshot/deploy readers also take, so a
  concurrent reader in another process can combine an old report with new captures.
  Desktop runs one command at a time; fixing it means an exclusive lease or staged
  atomic replacement for the whole approval flow.
- Open (pre-existing): CLI `compare` and the comparison inside `test`
  (`StagedSuiteComparison`) write `html_report/config.js` without refusing a
  linked `html_report`; only on-demand report generation and approvals check it.
- Declined (PR review, rare): CLI approval of a `--skip-compare` scoped run keeps
  the full report's previous pair metadata for merged captures; a run compared
  for only some captured scenarios can show an empty scenario-filtered list.
- Open: after a scenario-only Test, Results still follows the full-suite default
  until Open Report is used, as documented for capture completion.
- Open: Overview's Open Report always opens the suite report. Checked scenarios
  can come from different scoped runs, so it has no single run to open.
- Open: when a capture is not merged (no older full run, a key the full run lacks,
  or a newer scoped source), its reference is still promoted but the full-suite
  report is not recalculated, so that capture's status there can be stale until
  the next comparison. Approval never recalculated other runs' reports.
- Open: the merge is not crash-atomic. Images and manifests are replaced before
  the full-suite report is recalculated; an interruption between them leaves that
  report stale until it is compared again.

## Desktop Capture Results Refresh (2026-11-11)

- Resolved: after a successful Test or Reference, Results could retain a pinned
  report from an older run. Completion now drops the pins and follows the latest
  default in the completed request's output folder; partial runs remain available
  for explicit selection but do not replace the completed full-suite default.
  While Results is hidden the refresh reads saved reports only, so skipped
  comparisons are still generated only when Results is opened. GUI regressions
  cover full Test selection, partial Reference fallback, failed/cancelled
  retention, and hidden versus visible comparison generation.

## Admin Deployment Details Review (2026-11-09)

- Resolved in source: additional field names could amplify a bounded upstream
  response into an oversized JSON response. The [admin feed](website/src/lib/admin-api.ts)
  now serializes rows individually and enforces a 2 MiB UTF-8 output budget before
  joining them. Regression tests cover amplification, Unicode/escaping, the exact
  byte limit, and rejection one byte over with sanitized errors.
- Resolved: [detail formatting](website/src/lib/admin-table.ts) preserves fractional
  measurement suffixes and formats signed durations without changing core numeric
  validation. Regression cases cover negative, tiny fractional, and large values.
- Resolved: focus restoration falls back to search when a refreshed URL/timestamp
  identity is ambiguous, rather than choosing an unrelated first row. Tests cover
  duplicates, missing rows, reordered replacements, and null timestamps.

## Unchanged Report Deployments (2026-11-06)

- Resolved in source (GitHub issue #8): redeploying unchanged suites repeated all
  local and upload work. On a synthetic 3-suite, 360-image workspace, preview
  generation took about 4.4 s versus 0.5 s for copying and 0.45 s for hashing
  the generated files. [Snapshot](src/snapshot/preview_cache.rs) now reuses previews of
  byte-identical sources with the same thumbnail modes and build, so it stays
  correct after an approval within the same run. The worker
  [skips publication](src/desktop/deployment.rs) when the staged content and site
  settings match the target's last confirmed deployment, and offers Deploy anyway.
  The new `preview_cache` tests, plus `deployment_fingerprints_`,
  `report_fingerprints_`, `unchanged_deployments_`, `skipped_deployments_`, and
  the GUI test `skipped_deployment_reports_up_to_date_and_offers_deploy_anyway`,
  cover this. A Cloudflare deploy that changed nothing still spent 56 s locally
  in a debug build (213 MB, about five full hash passes) before skipping the
  upload. An early `inputFingerprint` check now skips generation in milliseconds,
  and the content fingerprint reads only unversioned files (14.5 s down to 16 ms).
  `input_fingerprints_` and `early_checks_` cover it. No live provider deployment
  was run after this change.
- Resolved in source: Update deployments keep every unselected suite on the site.
  They use the site-published `/_snapshot/deployment.json`, and the Deploy dialog
  and suite list scale to many suites with counts, review, an Outdated filter, and
  per-suite removal. The `site_state`, `incremental`, `preview`, `merged_staging`,
  `kept_*`, and `deploy_dialog_summarizes` tests cover it. A mocked Netlify
  end-to-end test covers update, keep, and remove. No live provider deployment was
  run.
- Open: concurrent deployments to one site are not detected (the last writer
  wins). Sites without a state file regenerate kept suites from current local
  results, which can publish newer runs than the site had. Azure updates re-upload
  kept suites from local copies verified against the site's hashes and regenerate
  only those whose copies are missing or differ (`whole_site_` tests cover it).
- Resolved in source: incremental stash, staging, and local recovery could merge
  distinct Windows 8.3 names and accept the wrong bytes. The `incremental_`
  regressions cover literal short filenames and directories, shared capture logs,
  and recovery without overwriting a different file.
- Open: Cloudflare sets no total content budget, so reports upload without image
  changes at any size and updates keep other suites by hash
  (`sites_above_two_gibibytes_deploy_without_a_content_budget`; evidence and the
  maintainers' agreement are in
  [shared memory](.ai/memory/deployment-cloudflare.md)). A future Cloudflare size
  limit has no known refusal contract, so none is detected. The budgeted path stays
  in source for it, exercised only by tests that set a budget
  ([deployment targets skill](.github/skills/deployment-targets/SKILL.md)). Known
  gaps there (code review, 2026-11-13): a shortfall above every kept suite's
  expected lossless saving brings them all back, skipping the spread at 85
  (`suites_to_optimize`); the first, early spreading batch records no
  `BudgetRetry::last_spread`, so the next batch starts from one suite; the cache is
  pruned only when opened, so one deployment can exceed 4 GiB. A loopback test
  now drives a refusal through retry, local reuse, and publication, but not
  regeneration from missing local copies.
- Resolved in the test-only Cloudflare budget path: a retry could publish
  optimized files, then fail to restore the local report because it checked the
  unoptimized files against the published hashes.
- Resolved in source: recovery after a rejected deployment could replace a
  regenerated shared log with stashed bytes. A mixed Cloudflare budget retry
  could also install a local index naming a remote-only suite. The shared-log
  and budget-retry regressions cover the local report after deployment returns.
- Resolved in source: stale shared-log URLs could survive staging when the
  provider hash already matched. All locally staged reports are now checked
  together, and a reused suite cannot contribute files its report does not
  reference. Local recovery preflights shared paths and attempts rollback if a
  later index write fails. Incomplete rollback now reports the affected paths
  and retains backups outside temporary staging.
- Open: `live_create_update_and_delete_temporary_worker` fetches the published
  assets once, right after publication and without the client's retries. A fresh
  workers.dev hostname intermittently answers "unavailable" or stale bytes there
  (1 of 4 runs on unmodified code, 2026-11-16), so a failure needs a rerun before it
  is read as a regression. Cleanup was confirmed after each failure.
- Resolved in source: Cloudflare uploads that need image optimization publish a
  site state rewritten for the optimized files instead of none
  (`optimized_uploads_publish_` covers it). Replace rebuilds every selected suite,
  so kept-content errors that advise it no longer recur, and the suite list and
  Deploy dialog compare suites by recorded inputs, so approvals without a new run
  show as changed (`verification_matches_`, `recorded_inputs_decide_`,
  `suite_statuses_follow_recorded_inputs`). No live provider deployment was run.
- Open: generating fewer suites still prunes the others' published previews, so
  generating them again regenerates them in full. This happens when deselecting a
  suite, alternating suite sets across targets that share an output, and on every
  Netlify or Cloudflare update for the suites it keeps. The preview index keeps
  their entries while their results remain (`generations_of_other_suites_keep_`),
  which only helps once the files are back, as Azure updates put them.
- Open: publication records are local to the workspace. A site changed from
  another workspace or machine can be reported as up to date when its state cannot
  be read (no URL, unreachable, or never published with one from here); Deploy
  anyway is the recovery. A readable site that no longer serves the state published
  there is published again (`SiteContent::Differs`), and a skip its own state
  confirms updates the local records. Azure still uploads the full package whenever anything changed.
- Open: deployment settings reject unknown fields, so an older desktop build
  cannot load settings that already contain `siteFingerprint`.

## Release Cache Runtime Isolation (2026-11-05)

- Resolved in source: manual Windows builds could seed the tagged static-runtime
  cache, causing warm-up to skip the required compilation. Both
  [release](.github/workflows/tuyen-release.yml) and
  [warm-up](.github/workflows/release-cache.yml) now include runtime mode in the
  shared key. `test_release_cache_separates_manual_windows_runtime` fails before
  the fix for CLI and desktop and passes after it. Hosted cache reuse remains
  unverified.
- Resolved: warm-up cancellation is now ref-scoped; a feature-branch dispatch
  cannot cancel the master run. The parity test rejects the old global group
  and missing or renamed cache IDs used by the build guards.

## Post-Run Snapshot Scope (2026-11-04)

- Resolved in source: `test`/`ref` always rebuilt the combined snapshot for every
  output directory. A one-scenario desktop run spent about 57 of 79 seconds on
  unrelated suites. [Orchestration](src/test/test_suites.rs) now rebuilds only
  after whole-workspace full runs. Partial CLI runs print a `regressify snapshot`
  reminder; the [desktop worker](src/desktop/worker.rs) always skips it. The
  default `desktop_capture_runs_skip_the_post_run_report_and_keep_their_operation`
  unit test guards the worker policy. Ignored cached-Chromium tests
  `cli_rebuilds_the_report_only_after_whole_workspace_full_runs`,
  `cli_partial_runs_succeed_beside_an_unloadable_unrelated_suite`, and
  `desktop_test_and_reference_runs_skip_the_post_run_report` cover scoped and
  single-scenario `ref`/`test`, including baseline promotion. The CLI tests fail
  with the old rebuild-always behavior; the desktop test fails when the worker uses
  the CLI policy.
- Removing the scoped rebuild also removed these verified defects for desktop and
  partial CLI runs. A broken or locked unrelated suite made a successful run exit
  non-zero after baseline promotion. Stop during the report phase reported a
  cancellation after promotion. Lock contention between concurrent processes
  failed otherwise successful runs. Only the unloadable-suite case has a direct
  regression test; desktop runs no longer have a report phase to cancel.
- Open: [`generate_site`](src/snapshot/site.rs) has no output-level lock around
  `publish_staged_files` and `prune_generated_files`. `.staging.lock` covers only
  staging creation ([staging](src/run_history/staging.rs)). Concurrent whole-workspace
  runs, `snapshot`, Build Report, or Deploy on one output can prune each other's
  assets.
- Open: publication overwrites stable paths without kill-safe recovery; rollback
  runs only on returned errors. A killed process can leave a torn site that makes
  later suite rename/delete fail until regeneration. Abandoned `.staging`
  payloads hold full image copies and are swept only before deployment.
- Open: one unloadable suite, including an orphan output folder, fails a
  whole-workspace rebuild instead of warning like the desktop
  [Results catalog](src/desktop/results.rs).
- Open: `progress::Event::Compared` has no run ID, and live progress keys captures
  by suite and capture ([progress](src/progress.rs)). On-demand comparison of an
  older run inside a worker could overwrite the current run's activity rows; desktop
  `test`/`ref` no longer trigger it, while Build Report and Deploy still can.
- Open: after a scenario-only `ref`, the snapshot and Results pair the new live
  reference ([`resolve_image_source`](src/snapshot/capture_report.rs)) with the
  old default run's test image, diff, and status, so that capture's card is
  internally inconsistent until a new full-suite run.
- By design, not a defect: scenario-only reruns never replace the latest
  completed full-suite default, so a rerun of one timed-out scenario reaches
  snapshot or deployment only after a new full-suite run.

## Landing Preview tiny_http Connection Starvation (2026-11-03)

- Open hypothesis: the desktop landing preview in
  [preview.rs](src/desktop/landing/preview.rs) uses tiny_http 0.12, whose pool
  can queue a newly accepted connection without waking a worker while its four
  workers hold idle keep-alive connections. The browser test fixture hung this way
  under parallel load and was replaced. The preview was not observed failing; a
  stalled asset would leave the preview partly loaded until the browser closes a
  connection.

## Stale Managed Chromium Worker Test (2026-11-03)

- Open: the opt-in `capture_workspaces_share_managed_chromium` test in
  [desktop_worker.rs](tests/desktop_worker.rs) fails when run alone, so the failure
  does not depend on parallel test runs. It asserts that the worker's output contains
  "Checking Chromium cache", "Shared Chromium cache:" and "Managed Chromium
  executable:". When diagnostics are active, [browser status](src/test/browsers.rs)
  now sends these as progress phases rather than printing them. The last two
  messages no longer exist anywhere in the source.
- The test needs to check progress phases and find the browser path some other way.
  Until then, opt-in runs skip it with `--skip capture_workspaces_share_managed_chromium`.

## Frontend Asset Build Race (2026-11-02)

- Open: [CodeQL alert 3](https://github.com/precise-alloy/regressify-rs/security/code-scanning/3)
  identifies a check/use race in [asset synchronization](frontend/scripts/sync-assets.ts).
  A process that can replace entries in the build tree concurrently can change a
  checked path before it is read. The symlink checks are not a security boundary
  against such a writer, and a cooperative lock would not prevent it.
- The supported mitigation is an isolated checkout where no other process can
  modify the build inputs or embedded asset destination. The
  [asset workflow](.github/workflows/snapshot-assets.yml) uses a separate checkout
  and concurrency group. This build-time issue is distinct from runtime test
  output. A cross-platform handle-relative, no-follow traversal has not been
  implemented or tested.

## Vendored Python Locator Escaping (2026-11-02)

- Open: [CodeQL alert 1](https://github.com/precise-alloy/regressify-rs/security/code-scanning/1)
  flags Python locator string generation in the vendored
  [injected script](src/test/vendor/injected.js). By source inspection, the
  [Regressify runtime](src/test/runtime.rs) configures the engine for JavaScript
  and uses selector parsing and querying, not the Python locator generator.
  Reachability and exploitability were not tested.
- The same escaping expression remains in the upstream `playwright-core` 1.64.1
  bundle. No local patch or vendor upgrade was made; revisit the alert when a
  suitable upstream fix is available or the integration exposes this generator.

## Website-Only Deploys (2026-10-29)

- Open: the [website deploy workflow](.github/workflows/website-deploy.yml) has
  not run on GitHub yet. It runs `python ci/test-release.py`, reuses the live
  `latest.txt`, and regenerates `/mcp` with that release's Linux CLI, so docs
  changes ship without an app release.
- Offline evidence: [release tests](ci/test-release.py) check the workflow's
  triggers, read-only permissions, Node/Bun setup, and secret scope. They also
  run its download steps with stubbed `curl` and `gh`: valid and CRLF manifests,
  missing, flag-shaped, or duplicate tags, a missing archive entry, a tag with no
  GitHub release, and a CLI zip whose SHA-256 is wrong. The step test needs
  Bash 4+ with `sha256sum` and `unzip`, so it runs in the Ubuntu release checks
  and on Windows with Git Bash, and skips on `macos-15` (Bash 3.2 only).
- Accepted risk: it shares no concurrency group with the release deploy. If a
  docs deploy reads the old feed and finishes after a release deploy, it restores
  the previous `latest.txt` until the next deploy.

## Test Comparisons Write No Command Journal Records (2026-10-27)

- Open: [`exec_test_suites`](src/test/test_suites.rs) finalizes each suite in
  `spawn_blocking` without the command's diagnostic context, which is
  task-local. [Comparison records](src/compare/report_gen.rs), both the
  per-pair `Compared` event and the image simplification settings warning, are
  therefore dropped during `test`; `compare` records them. Reports, console
  output, and desktop All run logs still show results and warnings.
- Verified with a temporary probe that ran `StagedSuiteComparison::finalize`
  as `exec_test_suites` does: 0 records without the context, 1 `Compared` and
  1 warning record with it. Passing the context with `runtime::in_scope` would
  fix it, but would add one record per pair to every `test` command journal,
  whose 64-record queue drops records under bursts; measure that first.

## Tall GPU Full-Page Captures Repeat Rows (2026-10-27)

- Open, confirmed: with GPU rasterization, a full-page capture taller than
  16384 px repeats row `y - 16384` for every row `y >= 16384`, so the lower part
  of the PNG shows the top of the page again. Seen in all 32 Allbirds captures
  during the image simplification experiments on Chromium 147 with Intel Arc
  through ANGLE Direct3D 11; software rendering was unaffected.
  [Launch flags](src/test/browsers.rs) keep GPU rasterization on purpose, and
  [full-page captures](src/test/capture.rs) take one `captureBeyondViewport`
  screenshot of the whole content size.
- Reproduced on 2026-10-26 with a temporary loopback probe using the same
  screenshot parameters: an 800x20000 page of 200 uniquely colored bands on
  Chromium 147.0.7693.0 (ANGLE, Intel Arc Pro 140T, Direct3D 11) returned all
  3616 rows from 16384 identical to row `y - 16384`. Not investigated: the cause,
  other GPUs and drivers, and fixes such as tiled captures or software rendering.

## Document CSS Under Strict CSP And In Frames (2026-10-27)

- Resolved for [caret hiding](src/test/page_stability.rs) on 2026-12-17:
  constructed stylesheets work under strict CSP and follow focus into same-origin
  iframes and open shadow roots. Cross-origin frames and closed roots remain
  out of reach. The Chromium regression also checks application sheet replacement.
- Open, confirmed: [document hooks](src/test/hooks.rs) inject the CSS override
  (`common/_override.css` or `cssOverridePath`) and the `hideSelectors` and
  `removeSelectors` rules as one `<style>` element. A strict `style-src` can
  silently block it unless `bypassCsp: true`. Image simplification is unaffected.
- The hook stylesheet reaches only the main document of the captured page (after each
  navigation and `switchTab`), never iframes. This limitation affects configured
  lists, not action-level `hide` and `remove`. The [scenario docs](docs/create-scenario.md),
  schema descriptions, and [MCP recipes](src/mcp/guides/recipes.md) now
  distinguish those cases.
- Verified on 2026-10-26 with a temporary loopback probe: under
  `default-src 'self'; style-src 'self'` both `<style>` elements were present but
  no rule applied (computed visibility, display, and caret color unchanged); with
  `Page.setBypassCSP`, which `bypassCsp: true` enables, every rule applied; a
  same-origin iframe received none in any case. The strict-CSP page of the
  [image simplification page fixture](src/test/browser_tests.rs) also asserts that
  its `hideSelectors` rule stays unapplied.

## Image Simplification Scope (2026-10-27)

- By design in the first release: `imageSimplification: pixelate` considers only
  `img`, `video`, and SVG `image` elements in the light DOM of the captured page's
  main document ([page library](src/test/image_simplification.js)). Images in
  iframes or shadow DOM, canvas drawings, and CSS background images stay sharp
  and are not counted in the capture log.
- Deferred: a "simplified" badge in web snapshots and desktop Results. Snapshot
  conversion and Results ignore recorded settings and
  `imageSimplificationWarning`; the warning appears only in `report.json`,
  console output, desktop All run logs, and `compare` command journals.

## Image Simplification Guard Blind Spots (2026-10-27)

- Open, by analysis only: the paint-order guard in
  [the page library](src/test/image_simplification.js) cannot see content inside
  closed shadow roots, has no box for generated `::before`/`::after` content of
  `display: contents` elements, and approximates in-flow generated content by its
  element's border box. An overlay drawn that way over an image could end up
  beneath a pixelated image. Positioned generated content uses resolved offsets;
  relative offsets and transforms move generated boxes (the transformed bounds,
  swept across the originating box for in-flow content), and sticky offsets or
  unresolvable transforms count as overlapping anything inside their clip. Text,
  generated text, and boxes include `text-shadow` and `drop-shadow()` reach, but
  descendants are not extended by a `drop-shadow()` on an ancestor other than a
  text node's parent.
  No affected page has been observed. The browser fixtures cover grid overlays,
  inline, positioned, translated, relatively offset, and generated badges,
  caption and drop shadows, clipped images, and sticky headers; none uses shadow
  DOM.

## Nested Scenario Field Reset (2026-10-27)

- Open: desktop Fields Reset cannot remove a scenario property unless it is the
  scenario mapping's last entry. [Lossless YAML edits](src/desktop/document.rs)
  reject the result with `Invalid generated YAML` and keep the draft unchanged,
  so the override remains and the field shows the error. No source is corrupted.
- Reproduced headlessly with `Document::apply_many` and
  `Edit::Set { parent: "/scenarios/0", value: None, .. }`: removing `delay`
  before `postInteractionWait` fails in both indentationless and indented
  scenario lists, with or without flow values such as `actions: []`. Root-level
  removals and removing the final scenario key (the earlier trailing-indent
  fix) succeed. Found while adding image simplification Fields; unrelated to
  those keys, whose native regression resets only trailing entries.

## GitHub Draft Asset URLs (2026-10-23)

- Resolved locally: [v2.0.6 publication](https://github.com/precise-alloy/regressify-rs/actions/runs/39873111082/job/120161484370)
  created the draft and uploaded all 34 assets, then rejected `latest.txt`.
  GitHub reports draft download URLs under `releases/download/untagged-.../`,
  but the validator required the final versioned path before publication.
- Read-only verification confirmed the uploaded manifest's bytes, size, and
  SHA-256 agree with its metadata and the other assets' recorded sizes/hashes.
  All 34 assets used the exact temporary path named by the draft's `html_url`.
- The [publisher](ci/release_feed.py) now validates that draft URL's HTTPS host,
  repository, and path before accepting its exact asset path. Names, uploaded
  state, sizes, hashes, and completeness remain mandatory. Published-release
  verification still rejects temporary URLs and requires the final tagged paths.
- [Regressions](ci/test-release.py) reproduce the failure and cover new/resumed
  drafts, malformed URLs, wrong draft identities, corrupt/incomplete assets, and
  rejection of temporary URLs after publication. All 51 offline tests pass.
  The live draft was left untouched; hosted publication/deployment remains pending.

## GitHub Draft Release Lookup (2026-10-23)

- Resolved locally: [v2.0.4 publication](https://github.com/precise-alloy/regressify-rs/actions/runs/39861369859/job/120126638235)
  staged all 34 files and created a draft, then failed with
  `GitHub returned an unexpected release`. The tag endpoint returns published
  releases only, so querying it again could not find the new draft. A read-only
  authenticated listing confirmed the draft existed with zero uploaded assets.
- [v2.0.5 publication](https://github.com/precise-alloy/regressify-rs/actions/runs/39868674393/job/120145137557)
  still failed the immediate follow-up lookup after creation. A later read found
  the correct tag and draft/prerelease flags, with no uploaded assets. The log does
  not establish whether caching or delayed visibility caused that lookup failure.
- The [publisher](ci/release_feed.py) now finds drafts through authenticated release
  listings before creation, matching the exact tag. Pages contain at most
  10 releases, with a 1000-release lookup limit; malformed, ambiguous, or incomplete
  listings fail closed. New drafts use the JSON create API's returned metadata
  directly after verifying the exact tag already exists. API reads request fresh
  responses, and failed writes never become missing-release results. Existing
  matching assets are preserved during resume.
  Complete asset verification before publication and strict published-release
  verification afterward remain mandatory.
- The corrected [fixture](ci/test-release.py) reproduces the original failure and
  covers new drafts hidden from listings, resumed drafts, missing uploads,
  published releases, pagination, tag guards, and JSON API failures. All 50
  offline release tests pass locally, including
  isolated native installer fixtures. The real draft was left untouched; a release
  containing this fix still needs hosted publication/deployment verification.

## Release Matrix Timeout Assertions (2026-10-23)

- Resolved locally: the [v2.0.3 Ubuntu offline checks](https://github.com/precise-alloy/regressify-rs/actions/runs/39856579256/job/120096235355)
  reported 32 `KeyError: 'timeout'` errors. The workflow intentionally removed
  custom job and matrix timeouts, but the desktop matrix test still required one.
- [Matrix tests](ci/test-release.py) now assert that the build job and generated
  rows omit custom timeouts, preserving GitHub Actions' default timeout behavior.
  All 48 application/platform selections pass, and the full offline suite passes
  all 45 tests locally with native installer fixtures enabled. No workflow changes
  or live publication were performed for this fix.
- A release containing the corrected tests is required; rerunning the unchanged
  v2.0.3 tag will still execute the stale assertion.

## Windows Release Uninstall Verification (2026-10-23)

- Resolved locally: the [v2.0.2 packaging job](https://github.com/precise-alloy/regressify-rs/actions/runs/39827230980/job/120003049237)
  passed its installer tests, compiled setup, and completed the installation smoke
  checks, then failed with `Cannot bind argument to parameter 'Path' because it is null.`
  A malformed `Join-Path` expression in the
  [uninstall license check](ci/build-installer.ps1) referenced nonexistent variables
  instead of the installation directory. PowerShell parsing alone did not catch it.
- The [regression](ci/test-release.py) executes the actual cleanup loop in temporary
  directories with spaces and literal brackets. It failed before the fix and now
  accepts removed licenses, rejects either leftover license, and preserves unrelated
  user files. All seven `InstallerTests` pass, including isolated native fixtures.
- Hosted end-to-end packaging/publication still needs a release containing this fix;
  rerunning the unchanged v2.0.2 tag will use the broken script. No real application
  installation or publication was performed locally.

## Musl Release Targets (2026-10-23)

- Confirmed in [v2.0.0 ARM64 Musl job](https://github.com/precise-alloy/regressify-rs/actions/runs/39821561437/job/119973968352)
  and its x64 Musl sibling: `openssl-sys` cannot find target OpenSSL and pkg-config
  is not configured for cross-compilation. `cargo tree --locked --no-default-features
  --target aarch64-unknown-linux-musl -i openssl-sys -e features` confirms the CLI's
  default reqwest TLS backend brings in native OpenSSL. The ARM64 build also used
  a glibc C compiler instead of a proper Musl toolchain.
- Musl compilation is technically possible with additional TLS/sysroot work, but
  that alone is not end-to-end support: [managed Chromium](src/test/browsers.rs)
  explicitly rejects Linux ARM64, and Musl needs a compatible browser runtime.
  Both Musl prebuilt targets are removed from CI, required assets, and website
  downloads. Terminal installation rejects unsupported Linux targets before
  downloading or modifying existing binaries.
- Retained: Windows x64, macOS Intel/Apple silicon, and Linux x64 glibc, for CLI
  and desktop. Eight parallel builds produce 16 archives and 16 sidecars; setup
  and `latest.txt` complete the 34-asset release. Full publication/deployment
  verification gates remain mandatory. A new tag containing the fix is required;
  rerunning v2.0.0 uses its unchanged workflow.

## GitHub Releases And Cloudflare Deployment (2026-10-22)

- Open: no hosted tag release or live Cloudflare deployment has verified the
  [new pipeline](docs/desktop.md#release-pipeline). Configure the repository's
  built-in release-token permissions and Cloudflare secrets/domain in
  `precise-alloy/regressify-rs`. Azure release publishing is removed.
- Resolved offline: partial inventories previously passed staging, and publication
  could overwrite assets. All required archives, sidecars, setup, and the manifest
  must match before a draft is published; a second public inventory gate blocks
  website builds/deploys until GitHub metadata matches every local file.
- The website hosts only metadata/install scripts/pages/MCP. GitHub retains
  versioned binaries, so Cloudflare's 25 MiB asset limit no longer constrains them.
  Windows uses a bootstrapper with baked payload hashes and background prepare-only
  mode. Local receipts cannot override feed hashes. Native regressions cover
  preparation while the app runs, stale receipts, and descendant cancellation.
- Offline evidence: all release/installer/script fixtures, updater model tests,
  website type checks/unit tests, and a production site build using a synthetic
  complete feed. Browser checks cover all archive links, OS-specific homepage
  buttons, and desktop/narrow layouts. Real Linux/macOS packaging and native
  application execution remain hosted-run gates, not claims from simulated targets.
  Real Windows application installation, directory migration, and uninstall smoke
  also remain release-CI checks; local tests used isolated synthetic fixtures only.
- Open: the final Tuyen Drive bridge is intentionally deferred until the maintainer
  confirms the new site. Start from `d066dc81a2befb9cb622762cbf3c7a21e8c198fc`,
  backport new updater support, retain old-feed-compatible naming, and require
  old < bridge < site versions. Old clients first install that bridge, then the
  website-selected version. See [Bridge Rollout](docs/desktop.md#bridge-rollout).
- The previously hosted `regressify-mcp` workers.dev Worker is no longer deployed
  by CI. `regressify init` migrates workspaces to `https://regressify.eshn.dev/mcp`;
  retire the old Worker once clients have moved. The root standalone deploy
  shortcut has been removed; publication now uses the website workflow.

## Third-Party Notices In Distributions (2026-10-22)

- Open: release archives, the Windows installer, and published reports ship
  third-party components without their license notices. Rust crates and frontend
  npm packages (MIT, Apache-2.0, BSD, ISC, MPL-2.0, and others) are compiled into
  the executables and report bundle, but no third-party notice file accompanies them.
- The subset report fonts in [frontend/src/assets/fonts](frontend/src/assets/fonts)
  are Roboto Flex and JetBrains Mono 2.304 (SIL OFL 1.1), identified from their
  `name` tables. Subsetting removed their license records, and no OFL text is
  distributed with reports or binaries.
- Regressify itself is AGPL-3.0-or-later ([LICENSING.md](LICENSING.md)); archives
  and the installer include `LICENSE` and `LICENSING.md`. Vendored Playwright assets
  keep their Apache-2.0 notices in [src/test/vendor](src/test/vendor/README.md).
  `cargo deny check licenses` verifies Rust license compatibility, not notice delivery.

## Local HTML Report Action (2026-10-21)

- Removed the unsupported Results **Open HTML report** button and its file-based
  launcher. The web snapshot requires HTTP hosting; root-relative assets and
  browser module/fetch restrictions prevent direct `file://` use. Native Results,
  artifact-folder access, snapshot generation, and published-site links remain.
- The [GUI regression](src/desktop/ui/reports.rs) failed before removal and now
  verifies that the action is absent with or without an output folder and while
  disabled, while Refresh reports and Open artifact directory remain visible.
  This supersedes the historical local HTML launch behavior recorded below.

## Mismatch Precision And Pixel Counts (2026-10-21)

- Resolved: web and desktop reports could display tiny positive mismatches as
  zero. [Web](frontend/src/data/report.ts) and
  [Rust](src/compare/image_compare.rs) formatting now adds precision only when
  needed, with scientific notation for extremely small values. Exact zero and
  ordinary two-decimal formatting remain unchanged.
- [Comparison reports](src/compare/report_gen.rs) store the unrounded floating-point
  percentage and exact integer `mismatchPixels`, without a formatted percentage
  string. Snapshot conversion preserves the numeric audit value. Desktop prefers
  the raw value over legacy rounded strings; web and desktop show exact counts
  without inferring absent legacy metadata. Comparison thresholds are unchanged.
- The web precision regression failed before the fix. One-pixel PNG comparisons,
  bit-exact JSON round trips, extreme positive values, legacy metadata, and native
  and browser display regressions cover the new behavior.

## GPUI Kit 0.10.0 Upgrade (2026-11-20)

- Resolved: Kit 0.10 toolbars switched to `min_h_12`, so padding-free toolbars using
  `h_auto` grew 16px and clipped the compact [Git](src/desktop/ui/git/view.rs) comparison
  rows; `ContentHeight` restores content sizing. Both Git layout tests failed before it.
- Resolved: the [Deploy dialog](src/desktop/ui/deployment.rs) body now really scrolls in
  0.10, and its always-visible scrollbar covered the Cloudflare options button; a
  trailing gutter fixes it. `cloudflare_target_fields_save_` failed before the fix.
- Resolved: GUI fixtures saw 0.10's still-mounted closing dialogs as the next dialog;
  fixtures now use reduced motion. Static-only `KeyBinding::new` and the `ScrollEvent`
  rename were adopted, and smart Home uses the new direction-aware selection API.
- Open (Kit 0.10): a pointer click on a stock [Capture Log](src/desktop/ui/reports/log.rs)
  source tab selects without focusing it, because Kit's `Tab` stops mouse-down propagation
  before GPUI's focus-on-click listener runs and keeps its focus handles private. Keyboard
  entry (Tab, arrows, Enter/Space) works and `results_capture_log_view_` covers it; native
  smoke focuses the tab through UIA. The updated
  [default flow](ci/desktop-smoke/flows/default.ps1) is not yet run natively.
- Open: `ToolbarFocus` stays because Kit 0.10 toolbars move focus on Ctrl/Alt arrows
  (`toolbar_dropdown_preserves_popup_and_modified_arrow_keys` fails without it).

## GPUI Kit 0.8.0 Upgrade (2026-10-21)

- Resolved: numeric Fields and Source font-size spinners had unnamed SpinButton
  nodes despite named outer groups. [Fields](src/desktop/ui/mod.rs) and
  [Source](src/desktop/ui/source.rs) now use Kit's `accessibility_label`.
  Both scoped role/name regressions failed before the fix; Windows default smoke
  also verifies the Source spinner's actual name, child editor and focus.
- Resolved: [default smoke](ci/desktop-smoke/flows/default.ps1) searched for Actions
  after Source reconciliation had selected the suite. It now explicitly opens
  Checkout before Fields. The full flow passes without a scrolling workaround.
- Resolved: the [zoom/pan test](src/desktop/ui/tests.rs) left Control held before
  plain scrolling. Kit 0.8.0 preserves modifiers, exposing that test defect;
  stock `change_modifiers` releases Control and the unchanged geometry assertions pass.

## Cloudflare Access Report Data (2026-10-20)

- Resolved: [report fetches](frontend/src/data/report.ts) omitted credentials, so
  Cloudflare Access redirected same-origin manifest, suite, and log requests to its
  cross-origin sign-in page and browsers reported CORS errors. They now send
  same-origin cookies; the unit and `access cookies` browser tests failed before the fix.
- By design: landing status stays anonymous and needs a path Bypass behind Access,
  and desktop public verification cannot pass Access.

## Source Editor Review (2026-10-19)

- Resolved (2026-11-19): Ctrl+C/Ctrl+X did nothing without a Source selection
  (Kit copies only selected text), and Ctrl+V always pasted inline. When no cursor
  selects text, [Source](src/desktop/ui/source.rs) now copies/cuts the active line
  with clipboard metadata, and pasting that line inserts it above the caret's line;
  any selected cursor keeps Kit's native copy. `source_line_clipboard_` native tests
  failed before the fix, including the additional-cursor selection case.
- Resolved (2026-11-19, PR #44 review): cutting the last Source line removed the line
  ending before it, dropping the final newline and making Ctrl+X, Ctrl+V reorder
  lines. Cut now keeps that ending; `source_line_clipboard_cut_` and the native
  LF/CRLF/trailing-line cut-paste checks failed before the fix.
- Known limit: Kit 0.10 exposes only the active cursor. Line copy/cut/paste with
  several empty cursors acts on the active one, and smart Home keeps only the active
  cursor (`source_line_navigation_` failed without that). Kit 0.10's direction-aware
  selection API resolved the earlier reversed Shift+Home multi-cursor limit.
- Resolved: [Source line commands](src/desktop/ui/source.rs) classified Unicode
  whitespace inconsistently, so uncommenting could slice a UTF-8 character or
  delete a form feed. Commenting and indentation now share ASCII-only indentation
  rules, and uncommenting removes only an actual comment prefix.
- Resolved: Source used UTF-16 columns with Kit 0.7.3's scalar-column API, corrupting
  completions and preventing issue navigation after emoji. Position conversion now
  matches `RopeExt`; new pure and native regressions failed before the fixes and
  pass afterward, including exact adjacent text and issue-navigation wraparound.
- Resolved: Source and document controls used independent undo histories. Accepted
  edits now share bounded document history with grouped typing/deletion and active
  selection restoration; native Source shortcuts, toolbar, and Fields edits agree.
  Focused Fields inputs retain local undo for unapplied drafts.
- Resolved: Source drafts above 4 MiB could evade unsaved guards, and deleting a
  scenario in Source left stale selection. Oversized drafts now remain dirty and
  undoable with explicit save/Fields rejection. Guards inspect pending native text;
  Source inspection reconciles selection. Native paste/cancel/undo/redo/recovery and
  mixed-history regressions pass.
- Resolved: JSON duplicate keys could look clean and be collapsed by Fields; raw
  parsing now rejects them with source locations. Desktop dependency checks no
  longer depend on action viewport filters or suppress independent viewport errors.
  Semantic diagnostics retain field pointers alongside schema errors, including
  scenario-level replacement rules. Missing-field underlines stop at the enclosing
  header, and multiline diagnostic Markdown no longer adds visible backslashes.
- Resolved: Source completion triggers omitted apostrophes and hyphens; native
  quoted viewport entry/acceptance is now covered. Shift+Tab dismisses an open menu
  without changing text, Find respects busy state, and non-schema/no-document
  transitions clear providers and overlays. Focus restoration includes workspace
  identity, preventing a same-relative-path switch from restoring stale focus.
- Resolved: per-keystroke Source inspection and redundant contextual re-inspection
  ran on the UI thread. Feedback now debounces 200 ms, permits one worker, waits
  for native/model acknowledgement, and rejects stale generation/scope/byte results.
  Tests verify 20-edit coalescing, single-flight and ABA freshness, immediate Save
  guards, indexed/memoized positions, retained catalog/diagnostic text, and plain
  text without configuration-value copies. Base/contextual checks share parsing
  and indexing; viewport completion reuses its original CST.
- Final automated verification passed all 1302 non-ignored GUI library tests
  (39 opt-in tests ignored), the GUI build, strict GUI/default CLI Clippy,
  formatting, and maintained-guidance checks.
- Native verification exposed two smoke-driver defects: its manually pumped
  temporary focus window could leave Alt latched, and diagnostic text dragging
  omitted compositor settlement before press/after release. An owned STA message
  loop and settled drag/clipboard-sequence checks fix those paths without changing
  application key handling or weakening assertions. Focused `-SourceFlows` passed
  twice and full `-SchemaFlows` passed, including exact diagnostic copying,
  Enter/Tab/Escape after Alt+Tab, line commands, saves, reload/conflict guards, and
  compact/large light/dark layouts. Preferences and clipboard were restored.

## Run Retention and Verification (2026-10-17)

- Resolved in source: [run tracking](src/run_history.rs) excludes interrupted and
  scenario-only runs from default Results, comparison, snapshot, and deployment.
  Suites finalize independently. [Cleanup](src/run_history/cleanup.rs) supports
  selective strict retention, preview confirmation, automatic policies, protected
  baselines/logs, and stale-preview checks. [Managed staging](src/run_history/staging.rs)
  preserves retry ownership after failed removal and is swept before deployment.
- Second review resolved a staging ownership race: claim and teardown now share
  the catalog lock through the final lock-file removal. Two regressions failed
  before the fix; all six staging ownership/recovery tests now pass.
- Second review resolved stale local HTML opening: Results regenerates the viewed
  output's latest completed full-suite snapshot in the background before opening.
  `latest_html_report_` verifies skipped-comparison freshness, custom output/title
  handling, interrupted-run exclusion, and the actual button's disabled guard.
- Second review resolved scoped-comparison reuse: raw reports atomically record
  capture-inventory coverage. Default Results, suite shortcuts, and snapshots
  no longer reuse a one-scenario comparison as the full run's report. Explicit
  partial review remains available; comparison and snapshot regressions pass.
- Resolved: the deployment diagnostic fixture
  `preparation_phases_and_resizing_record_readable_stage_diagnostics` in
  [deployment tests](src/desktop/deployment.rs) now uses a realistic 500 MiB
  budget and requires a complete diagnostic archive. The full desktop gate passes
  all 965 non-ignored tests; the fixture no longer needs an exclusion.
- Resolved: [image comparison](src/compare/image_compare.rs) reuses image views,
  pairs signature inputs, clamps sample counts, and iterates bounded signatures;
  [report generation](src/compare/report_gen.rs) boxes its internal comparison
  outcome. Comparison regressions and strict GUI Clippy pass without suppressions.
- Resolved: [.gitattributes](.gitattributes) pins frontend text to LF while
  preserving binary detection and exact generated bytes. A regression failed
  before the policy change and now passes with Git autocrlf enabled. Full frontend
  lint, all 29 unit tests, typechecking, and the production build pass.
- Resolved: smoke activation now targets the exact fixture window and avoids
  reactivating an already-focused editor. Cleanup preview summaries have explicit
  accessible names. Native Cleanup, Default, Comparison, Git, Deployment, and
  Artifact flows pass; compact/large light/dark screenshots were inspected.
- The final reviewed GUI/worker gate passes with no exclusions: 1266 library tests and
  11 worker tests, with 39 and 4 opt-in tests ignored respectively.
- Final CLI validation passes 605 tests with 30 opt-in cases ignored. The cached
  Chromium loopback test was also enabled explicitly and passed without downloads.
  Native capture/cancel/rerun and scenario-only smoke passed after the review fixes,
  preserving sibling references, saved source, clipboard data, and preferences.
- Resolved in the 2026-10-19 Source review: native Basic Auth Ctrl+Space and the
  existing Enter/Tab/Escape assertions now pass in both focused Source and full
  Schema smoke. The current editor and repaired smoke-driver lifecycle were
  verified without changing OS keyboard settings or toolkit source.

## Snapshot Frontend Contract, Performance, and Viewer Hardening (2026-10-15)

- Resolved in source: [report schemas](frontend/src/data/report.ts),
  [log chunk loading](frontend/src/data/logs.ts), and
  [suite store validation](frontend/src/data/store.tsx) now enforce Windows
  reserved-name/character/control rules on suite and capture IDs, reject
  `status: "pass"` captures with engine errors, validate log chunk ownership,
  uniqueness, non-empty chunks, and sequence boundaries, enforce exact
  `_snapshot/data/manifest.json` bootstrap paths and suite pass/fail/error
  consistency, and bound report/log requests with timeouts and immediate
  `AbortSignal` cancellation.
- Resolved in source: [ComparisonViewer](frontend/src/components/ComparisonViewer.tsx)
  deduplicates and aborts detached `Image` size probes on unmount and verifies
  `isLoaded` on the source lane before projecting crosshairs;
  [ImagePage](frontend/src/pages/ImagePage.tsx) scopes viewer and log component
  keys by `suiteId` as well as `capture.id`;
  [CaptureLog](frontend/src/components/CaptureLog.tsx),
  [ReviewNavigation](frontend/src/components/ReviewNavigation.tsx), and
  [OverviewPage](frontend/src/pages/OverviewPage.tsx) avoid redundant
  `TextEncoder`, `TextDecoder`, `Date`, and string formatting/lowercasing work;
  and [styles.css](frontend/src/styles.css) removes obsolete layout selectors
  and updates `@media print` toolbar rules.

## Compare Module Alignment, Performance, and Approval Hardening (2026-10-15)

- Resolved in source: [vertical gap alignment](src/compare/image_compare.rs)
  previously supported at most one shift capped at 512 rows, allowed unrelated
  top-of-page changes to pull `best_start` across intact sparse middle sections,
  rejected short or whitespace-padded footers below an insertion, skipped
  same-height viewport shifts, and disabled anti-aliasing detection whenever
  `ref_height != test_height`. It now supports single-band and multi-band
  vertical alignment (`referenceGaps`/`testGaps`), aligns middle insertions
  above 512 rows and same-height viewport shifts, penalizes breaking clean
  unshifted rows while capping unaligned row gain, evaluates contested tail
  support across whitespace-padded footers, and maps source rows for
  anti-aliasing checks. Both [desktop Results](src/desktop/ui/reports.rs) and
  the [web viewer](frontend/src/components/ComparisonViewer.tsx) map crosshairs
  across multi-band alignments.
- Resolved in source: the near-perfect-row requirement rejected supported
  multi-band shifts when part of every middle row changed, and half-row
  signatures ignored useful variation between otherwise uniform rows.
  [Anchor selection](src/compare/image_compare.rs) now accepts local informative
  signature matches as evidence for partially changed rows while retaining
  clean-row penalties, constant-background rejection, deterministic ranking,
  and bounded search. Regressions cover insertions/deletions, mixed and viewport
  shifts, 2-50% changed columns, and the minimum supported-row boundary.
- Resolved in source: [Save As](src/desktop/workspace.rs) classified the requested
  path before resolution, allowing Windows case aliases to bypass suite-name
  checks when the source was Data. Creation and file classification now use the
  resolved destination with Windows folder-case handling. Saving a Data template
  into a suite validates suite content and returns a Suite document; invalid
  destinations do not create files, and ordinary dot-prefixed helpers remain
  supported.
- Resolved in source: [PNG loading and diff rendering](src/compare/image_compare.rs)
  decoded each file after a separate header open, cloned the decoded `RGBA8`
  buffer, decoded both images even when raw bytes were identical, and evaluated
  per-pixel YIQ deltas across byte-identical rows. It now reads bounded bytes
  once, skips the second decode on byte-identical captures, short-circuits
  byte-identical prefix/row slices, and stages diff PNGs inside worker threads
  in [report generation](src/compare/report_gen.rs).
- Resolved in source: [report generation and approval](src/compare/report_gen.rs)
  used `replace(".png", "_diff.png")` (corrupting step names containing `.png`),
  did not bound manifest reads or preflight candidate PNGs in CLI/suite approval,
  did not share cached diagnostic archive states across `StagedSuiteComparison`
  jobs, and matched reserved directories in [suite selection](src/compare/actions.rs).
  All are resolved and covered by unit, snapshot, and desktop GUI tests.

## MCP Authoring Guidance and Frame Selector Capture (2026-10-15)

- Resolved in source: [selector capture](src/test/capture.rs) had `left: rect.left, top: rect.top`
  pasted into the `"invalid_selector"` match arm of `selector_capture_problem`
  instead of `selector_capture_script`, causing `save` actions with both `frame`
  and `selector` to fail with `returned no valid left coordinate` and invalid CSS
  screenshot selectors to lose their `InvalidData` diagnostic message. Both the
  script coordinates and the match arm are restored and covered by unit tests.
- Resolved in source: [managed agent instructions](src/init.rs) told consumer
  agents to read `topic: "hooks"` before writing "browser or Node lifecycle
  scripts" and omitted the browser-only hook rule, related-state `viewport`/full-page
  capture rule, and mandatory `regressify ref --test-suite <suite-name>` verification
  workflow. [Workspace schema help](src/config/mod.rs) also referred to
  `document/Node hooks`, and [action schema help](src/types/actions.rs) described
  preflight-checked `input` and `press` errors as runtime failures and omitted
  the `__` and `frame` rules on `save`.
- Resolved in source: [MCP startup instructions](src/mcp/catalog.rs) and
  [guides](src/mcp/guides/overview.md) now list all 32 `get_example` tasks by
  category and warn agents about first-match hidden responsive DOM duplicates
  (`:visible` / `>> visible=true` and `viewportNames`), native `<select>` /
  checkbox requirements versus custom `role="combobox"` / `role="switch"`
  `click` interactions, `save` `__` and `frame` rules, and non-CSS JS/video
  animations. Existing consumer workspaces need `init`/desktop folder open to
  refresh `AGENTS.md`, and hosted MCP Workers need regeneration and redeployment.

## Desktop and Log Hardening (2026-10-15)

- Resolved in source: [run polling](src/desktop/ui/runs.rs) redrew Activity every
  100 ms even without changes, and [hidden run logs](src/desktop/ui/runs/log.rs)
  rebuilt up to 2 MiB of editor text on changed ticks during capture. Polling
  remains at 100 ms, but UI/log updates coalesce over 500 ms, unchanged ticks
  redraw only for elapsed-second changes, and hidden capture logs load only when
  opened. Terminal updates bypass throttling; visible deployment logs and
  completion archive health remain intact. See the December 2026 Activity
  scrolling fix above for the separate cost of rendering expanded rows.
- Resolved in source: lossless [PNG optimization](src/optimizer/image_optimizer.rs)
  rewrote capture files without updating their `{image}.log.json` sidecar digests,
  turning optimized capture logs into `LoadingError` and erasing baseline log
  provenance on approval. Valid sidecars now refresh their bound SHA-256 digest
  while pre-existing mismatches remain flagged; [report](src/compare/report_gen.rs)
  and [log](src/desktop/logs.rs) readers cache archive verification by operation ID.
- Resolved in source: [file browsing](src/desktop/ui/files.rs) classified any
  `.tests.` path as `DocumentKind::Suite`, and `Refresh files` updated `entries`
  without refreshing `suites`. Both now share [workspace classification](src/desktop/workspace.rs)
  and update suite/effective state off the UI thread; in-memory edits, undo/redo,
  and selection changes reuse cached catalog and workspace values.
- Resolved in source: [scoped run logs](src/desktop/ui/runs/log.rs) exclude
  outer command journals and clear stale archive state on reset/start,
  [Capture Log](src/desktop/ui/reports/log.rs) retains viewport/attempt headings
  when filtered to terminal records, [published URL replacement](src/desktop/deployment.rs)
  normalizes host case and trailing slashes, [landing removal](src/desktop/landing.rs)
  stages locked definitions before credential deletion, and [post-Git reloads](src/desktop/ui/git.rs)
  use `Session::reload_workspace` without recreating discarded default files.

## MCP Deployment Verification (2026-10-14)

- The old standalone Worker export and its gated deploy shortcut have been
  removed. [Website deployment](ci/deploy-cloudflare.sh) checks the catalog
  version, MCP types and tests, and the combined Worker dry run before deploy.
- Open: `npm audit --audit-level=high` in [website/mcp](website/mcp/package.json)
  reports high advisories for `body-parser` and `undici` as of 2026-10-29. The
  website deploy currently does not gate on audit; review dependency fixes and
  restore a fail-closed audit gate without forcing unreviewed upgrades.
- [Worker tests](website/mcp/tests/worker.test.mjs) enforce exact direct pins and
  matching lockfile versions and exercise protocol behavior and bundle output.

## MCP Related-State Capture Coverage (2026-10-14)

- Resolved in source: navigation guidance recommended a header-only default
  capture, which could miss a menu incorrectly expanded outside the header
  before interaction. [MCP guides](src/mcp/guides/scenarios.md) and the
  [navigation example](src/mcp/catalog.rs) now recommend the same larger
  viewport/full-page context across related states, without forcing the initial
  state closed. Existing hosted MCP Workers need regeneration and redeployment.

## Desktop Scrollbar Clipping (2026-10-14)

- Resolved in source: Test suites, Scenarios, and Landing apps attached scrollbar
  overlays to their scrolling content, moving the tracks out of the viewport.
  [Navigation](src/desktop/ui/navigation.rs) and the
  [landing editor](src/desktop/ui/landing.rs) now attach them to stationary
  parents while preserving their existing scroll handles and row identities.
- The [navigator regression](src/desktop/ui/tests.rs) fails before the fix and
  passes afterward, covering wheel scrolling and thumb dragging in both themes
  at minimum/large window sizes. The landing test also checks dragging back from
  the last site. Other application scrollbar attachments use stationary parents
  or the toolkit's separate overflow wrapper.
- Focused interactive Windows checks passed for all three panes in light/dark
  minimum/large windows: wheel to the last item, drag back to the first, and
  inspect rendered screenshots. Preferences and publishing catalogs were
  restored afterward. The broader default smoke stopped separately on Windows
  clipboard restoration; it is not recorded as a complete pass.

## VS Code Workspace Launch (2026-10-13)

- Resolved in source: opening VS Code through its URI handler prompted for
  external access and could replace an unrelated workspace, interrupting its
  session. The [shared launcher](src/desktop/vscode.rs) now starts the installed
  editor directly with an explicit folder and `--new-window`.
- VS Code focuses a window already open on that folder; otherwise it opens a
  dedicated window. Git file actions include their repository root, and Windows
  verbatim paths normalize to the same folder identity. Regressify drafts and
  normal VS Code workspace-trust protection remain unchanged.
- Launcher unit tests cover discovery, literal arguments, path identity, missing
  installations and spawn errors. The existing native external-menu regression
  checks the launch contract and draft preservation without opening VS Code.

## Consumer Site Memory (2026-10-13)

- Resolved in source: generated agent guidance and MCP instructions did not tell
  agents to retain hard-won site knowledge, allowing repeated investigation and
  mistakes. They now require reading relevant consumer `.ai/memory/` notes before
  work and recording reusable lessons, failed approaches, verified fixes, and evidence.
- Each note covers one specific behavior or issue on one site and is at most 60
  lines, with a compact linked index. Agents split/update notes and exclude private
  data; initialization and the public MCP server do not manage the memory files.
- [Initialization](src/init.rs) and [catalog regressions](src/mcp/catalog.rs) check
  the policy; [Worker tests](website/mcp/tests/worker.test.mjs) exercise
  startup instructions, tools, resources, and prompts. Existing projects need
  initialization with an updated CLI or desktop build; hosted MCP content needs
  regeneration and redeployment.

## Image Viewer Parity (2026-10-13)

- Desktop Results and snapshot reports now center toolbar/keyboard zoom on the
  visible lanes. Snapshot reports handle direct touchscreen pan and pinch;
  native Results uses toolkit pinch and pan events (precision touchpads on Windows).
- Resolved (2026-11-25): Wipe follows the pointer between whole-percent slider
  stops at 25× in both viewers. Legacy error artwork, including file-backed Diff
  images, no longer receives pixel sampling or grid lines. Rendering is separate
  from capture status and approval. Unqualified legacy errors do not mark a
  valid peer as artwork. Slider endpoints commit even after fractional hover;
  desktop keyboard steps, Overlay accessibility and rendered opacity agree. A
  legacy Diff alias inherits the failed Test's artwork within its own capture,
  including Windows case variants. The native Diff retains file actions when
  showing marked Test artwork, but it has no crosshair coordinates. Windows DOS
  aliases resolve to the long name for marker lookup and publication; an output
  alias collision leaves the prior report readable, with the original spelling
  and bytes. Fresh snapshots, deployment staging and optimizer copies place
  literal short filenames and suite directories before long siblings. Deployment protects flagged
  images even without a capture-level error.
- Resolved in source: desktop lacked wipe/overlay; the web viewer lacked drag-pan,
  fit-to-window, pointer-anchored zoom, and scoped image keyboard controls. Both
  now offer six comparison modes, no-upscale fits, actual size, 25–10000% zoom steps,
  pan, modifier-wheel zoom, and double-click. Ordinary scrolling remains native.
- [Native tests](src/desktop/ui/reports.rs) cover blend controls and unavailable
  sources; [six-mode checks](src/desktop/ui/tests.rs) cover fit, pan, and anchoring.
  Native Comparison smoke verifies rendered wipe/overlay source pixels, both
  themes/window sizes, menus, crosshairs, and preference restoration.
- [Web tests](frontend/tests/report.spec.ts) cover fits, exact drag offsets,
  anchored wheel zoom, keyboard isolation, per-mode state, and gesture cleanup.
  Existing published snapshots need regeneration and redeployment, not recapture.
- Follow-up: pointer zoom now retains its pixel anchor across fit boundaries,
  captures modifier-wheel events in empty viewport space, and never hands zoom
  limits to the browser. Side-by-side uses full-span equal-width lanes and retains
  crosshairs without a Diff image. Browser regressions cover each lane, no-diff
  comparisons, source-size differences, and listener cleanup.
- Resolved oversized-image overflow: the name and controls no longer share the
  images' scroll surface. Side-by-side keeps two/three fixed-width lanes with
  separate native scrollbars, bounded height, and reachable image edges.
  Geometry and gesture regressions retain pixel anchoring through scrollbar
  transitions and verify stationary controls on desktop/mobile.
- Follow-up resolved in source (2026-10-14): side-by-side scrollbars now synchronize
  both axes from any lane, including drag and keyboard movement. Lanes share
  maximum-width/maximum-height canvas bounds, and zoom anchoring remains intact.
  Desktop/mobile browser regressions cover two/three lanes and unequal sizes.
- Follow-up resolved in source (2026-10-14): desktop and frontend crosshairs span
  the full corresponding visible lanes, including empty space around the shared
  canvas and small-image padding. Stationary overlays retain image-coordinate
  mapping without enlarging scroll ranges. Regression checks cover blank-lane
  hover, full-lane bounds, scrolling, diff bands, and unavailable images. The
  embedded frontend bundle is rebuilt; existing published reports need snapshot
  regeneration and redeployment, not recapture.
- Follow-up resolved in source (2026-10-14): both viewers allow synchronized
  horizontal and vertical dragging of fitted canvases, bounded by the widest or
  tallest image reaching a lane edge, without changing scale or creating overflow. GUI and
  browser regressions cover both edges, resize, fit reset, and pointer anchoring;
  native Comparison includes fitted dragging in both themes and window sizes.

## Snapshot Overview Mobile Layout (2026-10-13)

- Resolved in source: the overview table required horizontal scrolling on phones,
  and engine-error labels took a separate line below suite names. Suites now use
  stacked, labeled metrics at narrow widths, with all sorting options retained.
  Inline numeric error badges expose their full labels on hover, focus, and tap.
- Follow-up resolved in source (2026-10-14): mobile total/passed/failed counts now
  share a centered value column, stacked summary rows have a separator, and all
  summary values use bold text.
- Report content now uses the root scrollbar without a duplicate review gutter.
  The sidebar scrolls independently below the sticky header; breadcrumbs and page
  controls scroll normally. Empty root gutters retain a theme-aware track color.
- [Browser regressions](frontend/tests/report.spec.ts) failed before the fix and
  pass afterward, covering 320px through the table breakpoint, accessibility,
  themes, filters, the dated heading, and preserved review breadcrumbs/footers.
- Existing hosted snapshots need regeneration and redeployment; no recapture is
  required.

## Deferred Capture Resources (2026-10-13)

- Resolved in source: fast lazy-load scrolling could leave a decoded placeholder
  in place and later report successful settling. The slow-image
  [pixel regression](src/test/page_stability.rs) failed before resource-aware
  scrolling and passes afterward. Visible native/picture images and common
  lazy-loader states now finish before scrolling away; clipped slides are ignored.
- `lazyLoadScrollDelay` and `lazyLoadTimeout` support workspace, suite, and
  scenario overrides. Native Chromium tests cover delayed resources, background
  pixels, growing pages, deadline cleanup, long waits, and preserved action state;
  config and desktop tests cover inheritance and validation.
- Existing reference/test PNGs need recapture and review. Custom loaders without
  observable resource state and arbitrary CSS backgrounds can still require an
  awaited browser ready hook; this is not a global network-idle guarantee.

## Diff Band Crosshair Alignment (2026-10-13)

- Resolved in source: the comparer could align an inserted/deleted vertical band,
  but desktop and web crosshairs still used unaligned rows. The exact chosen gap
  now travels through saved comparison and snapshot metadata; both viewers map
  through diff coordinates and omit impossible target pixels within the band.
- [Browser regressions](frontend/tests/report.spec.ts) reproduced the row offset
  and extra guide before the fix. Native geometry and real generated-band pointer
  checks in [Results](src/desktop/ui/reports.rs) cover all source panes, both gap
  directions, zoom, padding, and reset. Legacy reports remain readable; rerun
  Compare for their saved run, then regenerate/redeploy snapshots. No recapture
  is required.

## Snapshot Image Layout Stability (2026-10-13)

- Resolved in source: report images omitted width/height attributes and comparison
  layout used placeholder dimensions until originals loaded. Images now have
  explicit dimensions, and [snapshot conversion](src/snapshot/capture_report.rs)
  publishes decoded per-source sizes before loading without another image decode.
- The delayed-load [browser regression](frontend/tests/report.spec.ts) failed before
  the fix and covers all comparison modes, unequal sizes, failed loads, and legacy
  reports on desktop and mobile. Preview bounds and lazy source loading are preserved.
- Existing hosted reports require regeneration and redeployment; no recapture is
  needed. Older payloads without size metadata retain runtime size discovery.

## Capture Log Source Traceability (2026-10-12)

- Resolved in source: capture logs obscured suite/scenario/viewport identities,
  selectors, URLs, artifact paths, and capture names with SHA-256 fingerprints.
  New captures retain readable, bounded source metadata in native and web logs;
  simulated free text such as `input.value` remains omitted and URL credentials
  remain redacted. Historical hashes cannot be reversed and remain unchanged.
- The [real CLI logging fixture](tests/desktop_worker.rs) verifies archived and
  published metadata, free-text/credential exclusion, quiet mode, and complete
  log linkage. Native reader tests and desktop/mobile web checks cover searching,
  legacy logs, downloads, safe text rendering, and layout.

## Browser Ready Hooks After Navigation (2026-10-12)

- Resolved in source: 0.88 could report `CSS override or browser ready script
  failed ... (Unknown)` after navigation, with local detail `Cannot find context
  with specified id`. DOM readiness and hook evaluation reused Chromiumoxide's
  cached execution-context ID after Chromium had destroyed that context.
- [Current-document evaluation](src/test/runtime.rs) now lets Chromium select
  the live main context without changing hook order, promises, errors, or bounds.
  The deterministic [hook regression](src/test/hooks.rs) failed before the fix
  and passes afterward, including once-only CSS and both ready scripts. The same
  18-capture live navigation probe went from 10 context failures to zero.

## Snapshot Failure Classification (2026-10-12)

- Resolved: snapshot conversion treated the legacy comparison report's
  `engineErrorMsg` as capture-only, labeling dimension mismatches, missing
  references, and comparison failures as engine errors. Comparison diagnostics
  now remain separate, while action/navigation failures and timeouts retain
  engine-error status even when an error placeholder image exists.
- [Converter regressions](src/snapshot/capture_report.rs) verify classification
  and published counts; [frontend regressions](frontend/tests/report.spec.ts)
  cover legacy payloads, filters, badges, and Info labels on desktop and mobile.

## Browser Script Runtime and Ready Timing (2026-10-09)

- Resolved: `onBeforeScript`/`onReadyScript` previously launched Node and required
  workspace Playwright; `onReadyScript` ran after actions, too late to dismiss a
  blocking banner. All scripts now execute directly in Chromium. Both ready
  settings run after readiness and before actions, once per selected document.
- [Hook regressions](src/test/hooks.rs) cover standard declarations, promises,
  errors, timeouts, CSP, navigation, and selected documents. The
  [reference/test fixture](src/test/browser_tests.rs) passes with an empty worker
  PATH, verifying banner removal, CSS, peer isolation, and preserved references.

## Stock Desktop Palette Contrast (2026-10-08)

- Task 019's uncommitted stock-theme pilot removes the custom palette, UI
  typography and radius overrides in [design.rs](src/desktop/ui/design.rs).
  Its unchanged `both_palettes_keep_text_readable_and_keyboard_focus_visible`
  test initially failed at light-theme secondary text: 4.35:1 versus the required 4.5:1.
  The pre-change palette passes the same test. Other pairs are not verified by
  this failed run; it stops at the first failure.
- Mitigated in the uncommitted [task 019](plan/gpui-component-reuse-tasks/019-stock-theme-sizing.md)
  candidate under the owner's contrast-only exception: failing foregrounds
  retain hue/saturation and adjust lightness; danger tints retain their stock
  visible colors. All original contrast pairs plus danger hover/active pass.
  No threshold, toolkit source or dependency change. Native minimum/large
  light/dark flows and the consolidated final Windows Rust gates pass.

## Comparison Fit-Width Pixel Rounding (2026-10-08)

- Task 019 normal sizing exposed aspect-ratio layout before pane-edge rounding:
  a side-by-side 300x1600 canvas painted 1379.5px high in a 259px-wide pane,
  versus 1381.33px required by the existing one-pixel assertion.
- The owner approved a bounded public measurement repair. FitWidth comparison
  panes now have device-pixel-aligned widths; fit-area/manual modes and all zoom
  policies remain unchanged. The failing regression and full `image_previews_`
  (3), side-by-side scrolling (1) and image menu (1) filters pass. Native
  Comparison also passes fit/pixel/gesture checks at minimum, compact and large
  sizes in both themes; no toolkit/private API change.

## Native Smoke Clipboard Restoration (2026-10-08)

- Unsupported clipboard formats can still block the default run by design.
  For a disposable clipboard, `-OverwriteClipboard` skips the original snapshot
  and clears test data at exit; it does not change the default backup policy.
- Resolved on 2026-10-17: the runner now materializes an owned clipboard backup
  before any test mutation and restores it in the outer `finally`, including
  initialization and flow failures. Text, mutable arrays, and streams no longer
  depend on a live clipboard provider. Unreadable user formats fail before writes;
  missing private formats may be discarded only inside the fixture-owned scope.
  Headless regressions and native Default/Comparison/Git/Deployment flows pass.
- Task 018's authorized adjacent repair moves Overview Details to the existing
  clipboard sequence-before-read helper. A new headless regression fails before
  the change and passes afterward; final full native Default and cleanup pass.
  The shared helper still retries only clipboard-open contention for two seconds
  and rethrows failures, now with data-free type/HRESULT/elapsed diagnostics.
  This passing run does not recover earlier failed backups or prove every
  historical restoration failure solved; the later ownership fix is recorded above.
- Task 018's rebuilt Default attempt failed at `default.ps1:20` reading the
  Overview Details clipboard. One unchanged retry reached all Overview/Command
  size/theme checks, then failed at `default.ps1:40` restoring its clipboard
  backup with `SetDataObject`. Both reported that the requested Clipboard
  operation did not succeed. Preferences were restored, but the retry's
  clipboard backup was not. Neither attempt reached the font-size checks;
  those attempts were blocked, with no relaxed clipboard assertions.
- Task 017 Default smoke passed its palette checks, then failed at
  [Results cleanup](ci/desktop-smoke/flows/results.ps1#L40): WinForms
  `Clipboard.SetDataObject` reported that the requested operation did not succeed.
  Preferences were restored; the clipboard backup from that attempt was not.
- A complete unchanged retry passed. Those earlier failed backups cannot be
  recovered from a later successful run. The owned-backup fix above addresses
  the current lifetime failure; no clipboard contents were logged.

## Git Tree Lifetime Compatibility (2026-10-08)

- Mitigated in the task 015 candidate: styled Kit Tree 0.7.1 retains its own
  TreeState through its stored context-menu renderer even with no menu configured.
  The mounted two-tree window-close regression reproduced the leak while GitPanel
  itself released. The owner approved public base Tree with the same styled
  ListItem/scrollbar; the unchanged lifecycle regression passes with that adapter.
- Keep the release test and adapter until a replacement passes ownership checks.
  All seven `git_tree_` cases and rebuilt native Git smoke pass. No dependency,
  toolkit source, private API or fork was introduced.

## Git Tree Checkbox Interaction (2026-10-08)

- Resolved in the task 015 candidate: Kit Tree expands a row on mouse-down,
  which can move an embedded folder checkbox before click completion. The
  existing conflict/submodule folder-selection test failed after migration and
  passes with local pointer isolation that focuses/selects by stable ID without
  changing expansion. All original selection and disabled-state assertions remain.
- Application guards, not disabled appearance, lock selection during operations.
  Focused regressions cover both trees, reviewed request identity, read-only
  browsing and obsolete diff completions. Native Git smoke passes on the final
  rebuilt candidate, retaining the separately approved header exception.

## Capture List Refresh Identity (2026-10-08)

- Resolved in the task 014 candidate: report refresh retained a numeric index,
  selecting another capture after rows were reordered. The new native-event
  regression failed with the prior logic and passes with unique-key restoration.
- The List pilot also reproduced duplicate-key row retargeting. Ambiguous rows
  now have catalog-scoped identities and stale click callbacks are rejected;
  the two `flat_collection_capture_` cases pass. Native migration acceptance
  remains tracked in the task bundle rather than implied by these regressions.

## Controlled Disclosure Keyboard Compatibility (2026-10-08)

- Mitigated locally: published Kit 0.7.1 AccordionTrigger lacks keyboard focus
  and activation. A new pointer-then-Space regression failed before the approved
  public label-focus adapter in [Fields](src/desktop/ui/mod.rs).
- Five `controlled_group_` cases cover raw/unsupported-choice errors, independent
  collapse preference, actual input, keyboard activation, filter identity and
  focus return. Native Schema verifies positive Fields/search state and exact
  source at both sizes/themes. Rich workspace/activity headers keep toolkit
  Buttons within Collapsible; no toolkit edits or new keyboard deferral remain.

## Compact Desktop Header (2026-10-08)

- Follow-up resolved 2026-10-15: the [native header regression](src/desktop/ui/tests.rs)
  now verifies that `workspace-path` is hidden at 1000px while controls fit the
  window-control reserve, and mounted with the expected path from 1400px, matching
  the [current title bar](src/desktop/ui/overview.rs).
- Resolved in the task 019 candidate: the application header is bounded by
  viewport width minus the pinned toolkit's native caption slots. A long
  workspace-name regression failed before that bound and now passes, preserving
  full accessible paths and normal controls. Window minimum remains 1000x640.
- Native Titlebar and Git pass theme switching without widening at that minimum
  and at 1600x1000, including long conflict status and all window-control bounds.
  Git's full tooltip has explicit plain-text accessibility and reads current
  status through a weak owner, avoiding a stale elapsed-time snapshot. Exact
  tooltip/update tests and native full-status checks pass.
- The earlier exception history follows; it no longer licenses wide-only theme
  workarounds. The approved consolidated final Windows Rust gates pass, including
  the original header assertion; the Linux baseline remains separately tracked.
- Task 015 native Git smoke reached the final compact conflict theme switch,
  then could not find Light because the appearance control was clipped. The
  owner extended wide-only theme selection to that Git step; both compact
  conflict captures and all assertions remain. Task 019 must remove it too.
- Task 014's integrated gate and an isolated `ad26ca0` baseline also fail
  `git_large_tree_and_status_fit_compact_and_wide_windows`: a long Git status
  pushes `open-workspace` beyond the window-control reserve. The owner retained
  the task 019 header exception; the assertion remains active and non-green.
- Confirmed during task 013 native Schema smoke: at requested 1000x720
  (1016x720 captured outer bounds), the title bar clips the appearance control
  and the next Dark menu choice is unavailable. Disclosure/focus/source checks
  passed in large and compact light mode before this failure.
- The owner approved wide-size theme selection for intermediate Schema/default
  body checks. [Task 019](plan/gpui-component-reuse-tasks/019-stock-theme-sizing.md)
  owns actual header fit, native theme switching at the approved minimum without
  widening, and removal of the workaround before final acceptance. This is not
  green compact-header evidence or permission to exceed the 1200x720 ceiling.

## GPUI Upgrade Baseline (2026-10-06)

- Resolved in the native test: the schema jump/hover/save-guard test clicked its
  third diagnostic without scrolling it into view. The retained GPUI Kit 0.6.1
  executable and the 0.7.1 candidate fail identically on invisible
  `source-diagnostic` 2. The authorized fixture repair scrolls before clicking;
  all existing cursor, hover, draft and save-guard assertions remain and pass.
- GPUI Kit 0.7.1 production compilation and the two new root-overlay lifecycle
  tests pass. Native Windows default, Artifact, Schema, Comparison, Git,
  Publishing and Deployment flows pass. Final GUI/library gate: 1,081 passed,
  32 ignored; worker gate: 11 passed, 4 ignored. Production lint and build pass.
  The owner approved forward-oriented selections after line commands because
  the release collapses reverse setter ranges. Exact selected text and native
  keyboard-created CRLF/Unicode repeat-toggle behavior are retained and tested.
  Git activity refresh no longer focuses its read-only log; a regression failed
  before the fix and passes for all three editable Git inputs. The
  [migration ledger](plan/gpui-component-reuse-tasks/README.md) tracks completion.

## GPUI Toolbar Focus Compatibility (2026-10-07)

- Mitigated locally: on Windows, published GPUI Kit 0.7.1 Toolbar backward
  wrapping failed in native input and a two-button public fixture, while Right
  and Shift+Tab worked. The owner-approved
  [ToolbarFocus adapter](src/desktop/ui/design.rs) uses bounded forward focus
  order and scoped destinations without changing toolkit sources.
- The adapter yields to active toolkit popups and child input handlers. Five
  `toolbar_` regressions cover wrapping, disabled/busy controls, menu/input
  isolation, dynamic children and owner release; native default, Schema, Git
  and Deployment flows pass. Keep the adapter until a replacement passes those
  checks. This is not a new unresolved task or a passing Linux gate.

## Managed Menu Focus Compatibility (2026-10-07)

- Mitigated locally: on Windows, GPUI Kit 0.7.1 ContextMenuExt could retain
  focus on its disappearing popup after Escape. The owner-approved shared
  [dismissal helper](src/desktop/ui/design.rs) uses a weak deferred callback to
  invalidate that generation and restore focus only while the old popup still
  owns it. A newly opened dialog or menu is not overridden.
- Suite/image lifecycle regressions cover identity, refresh/mode/visibility
  invalidation, focus and owner release. Native Artifact right-click/Escape/F2
  and full Comparison flows pass. No toolkit edit or new deferral is required;
  retain the helper until replacement behavior passes the same checks.

## Linux Baseline Verification (2026-10-06)

- Existing Ubuntu Git 2.34.1 reports usage errors in three remote rename/remove
  model tests. The browser installation complete-archive test times out on a
  zero-second cache-lock wait, and update scheduling/cache clock assertions vary.
- Current headless-model run: 859 passed, 6 failed, 31 ignored. An isolated
  pre-upgrade export at `278be67` reproduced the same categories: 858 passed,
  7 failed, 31 ignored. These are not established as GPUI upgrade regressions.
- The owner approved separately tracking this non-green local Linux baseline
  while Windows migration continues. Current Linux CI verification remains
  required before release; no system Git/toolchain upgrade or model repair was
  performed as part of the UI migration.

## MCP QA Findings (2026-10-06)

- Resolved in source: singular scenario `selector: viewport` and `save` with
  `selector: viewport` searched for a `<viewport>` element and failed, although
  `selectors: viewport` captured the viewport. All three now capture the visible
  viewport without scrolling; the first two keep their `FINAL` and `$<name>`
  file names. The cached-Chromium selector pixel fixture covers both.
- Resolved in source: agents captured `header` after opening navigation menus.
  Element captures are clipped to the element's border box, so dropdowns,
  drawers, and body-level panels outside it were cut off. A probe confirmed the
  clip and that `viewport` or the panel's own selector includes the opened
  layer. The scenarios guide, schema help, overview rules, a navigation recipe,
  and the `navigation-menus` example now explain targets for common opened
  layers.
- Remaining: schemas cannot tell whether a container holds its opened layers;
  agents must inspect markup or styles. The hosted Worker needs regeneration
  and redeployment to serve this guidance.

## MCP Knowledge Accuracy Review (2026-10-06)

- Resolved in source: MCP guides, examples, and schema help contradicted the
  runtime. `wait` with `url` was described as using the number as the URL
  timeout (the example slept 10 seconds after matching); troubleshooting cited a
  nonexistent `tests/<run-id>` capture folder; inherited `needs` saves were said
  to suppress final captures; `remove` was said to delete DOM nodes; CSS hooks,
  `delay`, `postInteractionWait`, and lazy-load scrolling had wrong timing.
- Added verified selector-engine limits, a parser-checked `recipes` topic, the
  setting scope matrix, report fields and messages, capture-record reading
  (`ActionIndex`, `Condition`, local SHA-256 matching), run-ID reuse/selection,
  literal action values, and viewport emulation limits. Catalog tests now parse
  and schema-check every guide YAML fence; the exported package checks pass.
- Resolved in source: page-level failures were reduced to a keyword category in
  reports, error markers, and progress (`Unknown failure` for a missing
  screenshot selector; Node hook output never surfaced; an unknown-field error
  printed `cause=Timeout` because its field list contains `readyTimeout`).
  Failure summaries now name the step, unmet condition, duration, and category
  from typed journal fields, such as
  `Action 1 (click): no element matched after 1539 ms (Timeout)`; a
  `scenarioTimeout` names the step still running. The console adds a sanitized
  local detail line that never enters archives or reports. Classification
  treats parse errors as `InvalidData` and matches `timeout` as a word.
  readySelector, Node hook phases, selector waits, URL waits, and screenshot
  selectors now record their conditions.
- Resolved in source: frame, legacy-shortcut, hide/remove selector, and initial
  navigation timeout docs in [create-action](docs/create-action.md) and
  [create-scenario](docs/create-scenario.md) matched the runtime.
- Resolved in source: schema-valid but unusable actions (`input` value/file and
  `select` value/label exclusivity, case-sensitive `press` keys, `persist`
  names, `switchTab.url` without `new`), missing upload files, and Playwright
  prefixes in screenshot selectors now fail preflight before browser launch.
  JSON Schemas still do not encode these rules; the actions guide lists them.
- Verified with unit tests and a cached-Chromium probe of missing, hidden,
  covered, URL, readySelector, screenshot-selector, key, and deadline failures.
  Node hook summaries were covered by unit tests only, without a Node hook
  browser run. The hosted Worker needs regeneration and redeployment to serve
  these guide changes.

## Windows Installer Smoke Completion (2026-10-06)

- Resolved in source: the smoke helper waited only for Inno's first-phase
  uninstaller, checking PATH ownership while second-phase cleanup was still running.
  It now waits for the complete process tree with a bounded deadline and retains
  the uninstall log. Installer payloads and PATH cleanup logic were unchanged.
- Native synthetic setup/uninstall and process fixtures reproduce the boundary
  and verify completion, exit-code propagation, proxy/argument preservation and
  timeout child cleanup. The 42-test release suite passes; a hosted release rerun
  remains separate from local verification.

## Standalone MCP Knowledge (2026-10-06)

- Resolved in source: added source-independent troubleshooting and hook guides,
  focused diagnostic commands and artifact paths, complete hook exports/arguments,
  lifecycle ordering, and tested script examples with companion suite wiring.
- Exported schemas now reject invalid zero workspace timeouts and empty/blank
  capture selectors without narrowing valid viewport selections. Shared selector
  help is neutral; every emitted property requires direct or referenced help.
- Corrected managed CLI/desktop initialization descriptions and the obsolete
  prohibition on documenting consumer `AGENTS.md`. Legacy `keyPress` help now
  describes literal text append, not keyboard events; explicit actions suppress
  shortcuts. Tool, prompt, and managed-agent guidance route diagnosis to the MCP.
- Standalone export/typecheck and local MCP/script tests pass without source or
  browser access. Existing deployed services need regeneration and redeployment;
  no publication is implied by the source changes or local dry-run checks.

## Desktop Agent Setup (2026-10-06)

- Resolved in source: desktop folder opening now creates or refreshes
  `.vscode/mcp.json` and the managed `## Regressify CMP` section in `AGENTS.md`
  using the same preservation and freshness helpers as CLI init.
- The local `v0.79.0` tag only invoked MCP setup from explicit CLI init. Installed
  v0.79 desktop binaries need a new build/release for automatic setup.
- Initialization and session regressions cover missing/deleted files, MCP URL
  updates, agent-section append/refresh/no-op behavior, retained project content,
  concurrent creation, and preserving the current workspace on setup failure.

## Desktop External Reload (2026-10-06)

- Resolved: the open desktop document now detects external saves in a background
  check and automatically reloads clean content. Unsaved Source/Fields drafts and
  pending native input are preserved behind an explicit reload confirmation.
- Model and native-event regressions cover stale reads, Source saves with hidden
  Fields controls, exact text, same-size edits, atomic replacements, invalid
  syntax, deletion, binary files, recovery, cursor/focus, and conflict choices.
  The Windows schema smoke passes external reload and conflict cancellation/
  confirmation, with compact/large light/dark screenshots inspected and preferences
  restored.

## Action Viewport Selection (2026-10-05)

- Implemented: all 16 actions accept `viewportNames`, with strict validation
  against each consumer's effective viewports, shared execution/inventory gates,
  filtered checkpoints, and desktop authoring that preserves invalid drafts.
  Cached-Chromium regressions verify skipped side effects, real reference/test
  manifests, scoped placeholders, and preserved historical baselines.
- Resolved: action `viewportNames` now accepts a single string as well as an
  array, matching scenario syntax. YAML/JSON round trips, generated schema,
  scalar/list Source completion, Fields saves, strict validation, and the local
  responsive browser fixture cover both forms; blank strings remain invalid.
- Accepted limitation: named `persist` output is shared across concurrent jobs;
  narrowing its writers does not order another scenario's `state`/`restore` load
  or guarantee freshness. No cross-scenario writer/reader analysis is performed.
  See [action guidance](docs/create-action.md#viewport-selection). Revisit this
  boundary if real incidents require static validation or scheduling changes.
- Resolved during native verification: contextual action validation initially
  duplicated Source syntax errors. A model regression and the unchanged Windows
  schema smoke now pass; invalid draft preservation remains enforced. A final
  regression also preserves the combined 50-issue limit when an existing semantic
  issue precedes contextual viewport errors.

## Diagnostic Retention Follow-up (2026-10-02)

- Resolved: command failures were retained at informational severity; non-capture
  commands lacked operation journals and desktop saved-log selection. Startup,
  command, and capture/deployment completion records now preserve outcome severity.
- Resolved: optimizer results, approval decisions, and snapshot cleanup warnings
  were console-only. Typed records now preserve safe details, including worker-thread
  optimization results and Windows cleanup OS codes without changing command outcomes.
- Resolved: the desktop GUI did not install a subscriber or retain startup/native
  warnings. An entry-point-owned, nonblocking application journal now covers them.
- Resolved: out-of-range log timestamps could crash the frontend timeline. The
  schema rejects them and desktop/mobile tests verify a recoverable loading error.
- The [follow-up audit](docs/logging-audit.md#follow-up-review-2026-10-02) records the
  remaining print classifications and review boundaries. This change does not
  resolve the separately tracked worker-pipe timeout or Git discard findings.

## Frontend Formatting Baseline (2026-10-01)

- Resolved: `bun run --cwd frontend lint` now passes with zero warnings or
  errors across all 37 frontend source, script, and test files, alongside
  `bun run --cwd frontend typecheck`, `bun run --cwd frontend test`, and
  `bun run --cwd frontend build`.

## Worker Snapshot Inventory Assertion (2026-10-01)

- The worker integration test `filtered_snapshot_stages_only_selected_suites_and_their_public_dependencies`
  expects two staged images but observes five. Its count assertion does not account
  for the generated preview dependencies described below.
- The exact test fails identically with the new logging subscriber hooks removed
  from the worker. The other ten non-ignored worker integration cases passed.
  This is a pre-existing test gap, not a subscriber-induced asset change.
- Resolved by [logging packaging Task 027](plan/log-revamp-tasks/027-snapshot-log-packaging-inventory.md):
  the assertion now compares the exact referenced original/preview image set
  rather than assuming two files. A separate exact ZIP inventory test covers
  selected-only log chunks and excludes raw journals and unselected captures.

## Large-Suite Preview Performance (2026-10-01)

- Confirmed: a read-only browser probe of 44 full-page captures downloaded about
  104 MiB of PNGs during scrolling. Their combined uncompressed pixel size was
  about 1.9 GiB, not a measurement of resident GPU memory; frame stalls reached
  517 ms in that run. The JavaScript transfer was only about 180 KiB.
- Resolved in generation/frontend: bounded small previews replace original-image
  requests while browsing, and distant preview sources are released. Original
  comparison/download images remain unchanged. Existing sites need regeneration
  and redeployment; the live report was not modified.
- Preview generation uses fast fixed PNG encoding, no expensive optimization,
  and byte-for-byte repeatability tests. A 300-capture browser regression covers
  bounded resources, filtering, view changes, distant failure jumps, and review.
  Desktop tests cover exact staging inventories, version refresh, and cleanup.

## Deployment UI And Suite Links (2026-10-01)

- Resolved: deployment dialogs now use a left-aligned native link with adjacent
  Copy and omit suite listings while retaining subset confirmation. Deployment
  activity uses a single-line suite summary, omits capture statistics, and fills
  the remaining height with a selectable, read-only log editor.
- Runs adds Open Site beside Open Report, using persisted publication membership
  and completion order to find the latest site containing the selected suites.
  Subset redeployments replace membership; failures preserve previous links.
  Legacy target URLs gain suite membership on the next successful deployment.
- Focused model and GPUI checks cover reloads, target changes, private publication,
  safe deep links, full-height layouts, and exact copying. The deployment slice
  passes 103 local tests with six live-provider checks ignored; no site was published.

## Popup Captures (2026-09-30)

- Resolved: actions and captures previously stayed on the original scenario page.
  The CLI and desktop now support explicit `switchTab: new | previous | original`
  with an optional new-tab URL filter. A URL wait alone still does not switch tabs.
- Local Chromium regressions cover `_blank`/`noopener`, JavaScript and iframe
  popups, redirects, URL replacements, ambiguous/missing/closed tabs, first-load
  viewport/auth/storage, and checkpoint/final screenshot pixels. Native desktop
  coverage verifies adding the action from the navigation menu and undoing it.
- Default CLI, desktop-model, and GUI/worker gates pass, as do production GUI
  Clippy and the desktop build. Interactive schema smoke now passes after fixing
  its selected-line endpoint setup; see the source-line smoke note below.
- See [action syntax](docs/create-action.md) and [tab ownership](src/test/tabs.rs).

## Source-Line Smoke Selection (2026-09-30)

- The `Ln 3, Col 1` timeout was caused by assuming two `Shift+Down` presses after
  `Ctrl+Home` ended at column one. A keyboard-driven GUI regression reproduced
  selection `0..28` instead of `0..27`: the first character of the third line was
  selected. The earlier regression set the selection directly and missed this.
- Fixed the smoke setup by finishing with `Shift+Home` before checking the caret.
  Exact selected-range, status-label, and resulting-text assertions remain. This
  makes the line-command fixture deterministic; production caret code is unchanged.
- `./ci/test-desktop-smoke.ps1`, the focused keyboard GUI regression, and
  `./ci/desktop-smoke.ps1 -SchemaFlows` pass. Native coverage includes all line
  commands, undo/redo, menu editing, corrected saves, completion after Alt+Tab,
  and compact/large light/dark layouts. Cleanup restored desktop preferences.

## Windows Cloudflare Access Denied (2026-09-30)

- QA's final log identifies error 5 when removing a confirmed-empty generated
  `_snapshot/images/<suite>/diff` directory in a OneDrive workspace. Snapshot
  publication had completed; optional directory cleanup incorrectly aborted
  deployment before upload. No additional log is needed to identify this blocker.
- Fixed: failure to remove a confirmed-empty generated directory now warns and
  leaves it in place; an already-removed directory needs no warning. Directory
  reads, artifact writes, stale-file deletion, and symlink checks remain strict.
  Empty directories are excluded from the deployment inventory; captures and
  permissions are unchanged.
- Windows model and native-worker regressions block directory deletion with a
  sharing handle, verify successful snapshots and warnings, preserve captures and
  manifest paths, and confirm cleanup on a later unblocked run. Existing locked
  artifact tests still fail as required. The simulated OS error is 32, not the
  exact OneDrive/ACL error 5; both use the fixed removal-error branch.
- QA should retry deployment with this fix. The particular Windows component
  denying deletion is not established. No live deployment or change to user
  credentials/security settings was performed.

## Open Review Findings (2026-09-23)

The findings below were resolved on the dates shown. The original review followed
CLI, browser, desktop editor/worker, Git/deployment, and update/release boundaries;
it was risk-focused, not an exhaustive security certification.

### P1: Discard Does Not Detect Content-Only Changes After Review (Resolved 2026-10-15)

- Resolved in source: [Git status snapshots](src/desktop/git.rs) now record
  index mode/object identities from porcelain v2 records alongside bounded
  worktree SHA-256 content digests for changed and renamed paths.
- [Discard validation](src/desktop/git.rs) compares both status records and
  content/index identities for every selected path before restoring or deleting
  any file.
- Regression coverage in `selected_discard_rejects_same_status_worktree_untracked_and_staged_content_changes`
  verifies rejection and file preservation across tracked worktree edits,
  untracked edits, and same-status staged-content updates.

### P2: Desktop Worker Pipe Joins Escape Timeout and Cancellation (Resolved 2026-10-15)

- Resolved in source: [desktop worker execution](src/desktop/runner.rs) now
  streams stdin on a separate writer thread, keeps checking cancellation after
  the parent process exits until all pipe streams finish, and terminates the
  process group if a descendant retains stdout/stderr past `PIPE_DRAIN_TIMEOUT`.
- Regression coverage in `descendant_retaining_pipes_after_parent_exit_is_reaped_on_completion_and_cancellation`
  verifies bounded completion, immediate cancellation, and descendant termination
  when a parent exits while a child holds inherited pipes and a file lock.
- Git counterpart resolved on 2026-09-24: its process wrapper keeps checking the
  deadline/cancellation until readers and the stdin writer complete. A local
  parent-exits-first helper regression verifies bounded completion.

## Review Checks (2026-09-23)

- `cargo test --features desktop --lib`: 516 passed, 9 ignored, no failures.
- Ignored Chromium/Node fixtures, GUI interaction, installer execution, and live
  provider/update services were not run. Test success does not resolve the gaps above.

## Asset Version Resolution (2026-09-28)

- The recurring generated JavaScript version failure was Git CRLF conversion,
  not a Rust release-mode hash difference. Normalizing checkout bytes to LF
  reproduced the version embedded in the HTML.
- [.gitattributes](.gitattributes) now preserves all generated snapshot bytes.
  Regenerate existing converted checkouts with `bun run --cwd frontend build`.
  The existing Rust resource-version test passes in release mode; the
  [asset-sync regression](frontend/scripts/sync-assets.test.ts) covers LF and
  CRLF inputs with Git autocrlf enabled.

## Pixel Threshold Validation (2026-09-29)

- The default CLI all-targets gate passes with 376 tests and 9 optional checks
  ignored. The GUI all-targets gate passes with 863 library tests and 18 ignored,
  plus 9 worker integration tests and 2 ignored. Production GUI Clippy with
  warnings denied, the desktop build, Rust formatting, and guidance checks pass.
- Native `./ci/desktop-smoke.ps1 -SchemaFlows -SkipBuild` passed through
  Source/Fields diagnostics, issue selection/copy, compact light/dark layouts,
  and Enter/Tab/Escape completion after reactivation. It then stopped in the
  existing source-line command check because `Ln 3, Col 1` was not found.
  Root cause is not established; this is not a full schema-smoke pass. Cleanup
  discarded the fixture draft and restored original desktop preferences.
  The isolated native `pixel_match_threshold_controls` test passes.
- The source-line smoke blocker was subsequently reproduced and resolved on
  2026-09-30; see Source-Line Smoke Selection above for the passing native rerun.

## Validation Notes (2026-09-27)

- The side-by-side Git text comparison passes all 49 checks in
  `cargo test --locked --features gui-tests --lib git:: -- --test-threads=1 --quiet`,
  plus production GUI Clippy, the standalone desktop build, and the headless smoke
  harness. Native `./ci/desktop-smoke.ps1 -GitFlows` and a `-SkipBuild` retry
  completed the text-diff, exact-copy, malformed-JSON, and selected-comparison-commit
  checks. Both captured light/dark screenshots at 1600x1000 and 1080x720.
- Historical native Git smoke failed later in remote setup: the first rerun's
  `Remote URL` control did not contain the supplied local repository path; the
  retry's `Remote name` control did not contain `review`. The failure is reported
  by `Wait-SourceText` in [native controls](ci/desktop-smoke/controls.ps1).
  Root cause is not established; neither attempt is a full Git-flow pass.
  Cleanup restored the original desktop preferences after both attempts.
  The full native Git flow passed on 2026-10-17 after the exact-window focus and
  clipboard-ownership fixes, including all remote-field and conflict checks.
- `cargo test --locked --features gui-tests --all-targets -- --test-threads=1 --quiet`
  reaches 829 passing library tests and 15 ignored checks, including the corrected
  source-save regressions. The existing embedded frontend resource-version test
  still fails for `_snapshot/assets/app.js`; Cargo stops before later test targets.
  No frontend assets were changed during the save repair.

## Shared Deployment Optimization (2026-09-29)

- Azure and Cloudflare now share budget-aware PNG optimization in temporary
  copies: 250 MiB for Azure Free/unknown, 500 MiB for Standard, and 2 GiB for
  Cloudflare's selected assets. Sources stay unchanged, Cloudflare exclusions and
  per-file limits remain enforced, and snapshot cache versions follow optimized bytes.
- `cargo test --locked --features desktop --lib -- --quiet` passes with 661 tests
  and 17 optional checks ignored. Coverage includes optimized Cloudflare manifests,
  source preservation, limits, exclusions, cleanup, and snapshot cache versions.
  No live deployment was attempted.

## Cloudflare Validation (2026-09-28)

- The guarded temporary-Worker check passes automatic creation, production routing,
  changed-content and cached deployments, public bytes/MIME, and confirmed cleanup.
  The configured Worker was not changed. Native Cloudflare target editing passes
  production defaults, advanced settings, save/reopen, and credential preservation.
- The full headless desktop library run has 656 passing tests, 17 ignored checks,
  and the already tracked embedded frontend JavaScript version mismatch. No
  frontend assets were changed in the Cloudflare port.

## Validation Notes (2026-09-26)

- Deployment URL checks pass, but the full desktop model gate has 641 passing
  tests, 14 ignored checks, and one failure:
  `snapshot::site::tests::frontend_resource_versions_match_the_rust_asset_helper`
  reports a version mismatch for the embedded frontend JavaScript. The same
  test fails with desktop features disabled. No frontend assets were changed
  during the deployment URL fix.
- Non-publishing Azure, Netlify, and Cloudflare access checks pass. Native Windows
  smoke was not run because another desktop instance was open; isolated GPUI
  deployment interaction tests pass.

## Validation Notes (2026-09-25)

- The embedded frontend resource-version gap is resolved by rebuilding the assets.
  The full desktop model gate passes with 627 tests and 13 optional checks ignored.
- Full frontend lint rules and strict checks for changed files pass. The combined
  `bun run lint` command still flags existing CRLF formatting in untouched files;
  those files were not reformatted as part of desktop publishing changes.
- Live landing publication passes on Azure and Cloudflare. The authorized Netlify
  account rejects new deployments with a credit-usage limit (HTTP 403), so live
  Netlify landing publication remains unverified until its credits are restored.

## Resolved In September 2026 Hardening Pass

- Initial page navigation now defaults to 60000 ms, matching the legacy
  Node/VS Code runner. Omitted or zero navigation timeouts use this bounded
  default; positive overrides and the 30000 ms element-wait default are preserved.
  The regression failed with the previous 30-second fallback and passes with 60.
  CDP `Page.navigate` now receives the same budget. A loopback browser regression
  failed at its old internal 30-second cutoff, then passed with a 31-second
  document response while preserving explicit short navigation timeouts.
- Compare Results now reloads the completed request's run and output folder in
  Results instead of retaining an older pinned all-pass report. Native-event
  regressions cover run and saved-report selections, custom output folders,
  shared run names across suites, intermediate capture failures, command errors,
  and cancellation.
- Pixel-color tolerance is now configurable through `pixelMatchThreshold` at
  workspace, suite, and scenario levels, including desktop Fields. The range is
  0-100, the default is 5, and desktop steps are 0.1. Comparisons normalize by 100
  and retain captured/reviewed thresholds. Background-color, inheritance, bounds,
  regeneration, legacy approval, and native-editing regressions cover the change.
- Resetting the last scenario field no longer leaves orphaned YAML indentation
  that would move a following suite property into the scenario. The lossless
  semantic guard remains intact; document and native-event regressions cover
  the starter suite's indentationless list and inherited threshold reset.
- URL waits now read CDP frame metadata instead of evaluating `location.href` in
  a JavaScript context that a redirect can destroy. A deterministic Chromium
  regression reproduces the original missing-context error and passes after the
  fix. Local fixtures cover delayed cross-origin redirects, selector readiness,
  SPA query/fragment changes, bounded timeouts, and frame-scoped URL checks.
- Git review now uses a side-by-side text comparison instead of schema-dependent
  settings/scenario grouping. Invalid YAML/JSON and ordinary UTF-8 files retain
  line-numbered, aligned red/green changes with shared scrolling, change navigation,
  and exact-source copy controls. Model and native-event tests cover malformed
  drafts, comments, line endings, limits, binary fallback, and compact/wide layouts.
- Corrected YAML/JSON files now save even if their previously saved source has
  syntax errors. Optional report-label comparison no longer rejects the repair;
  strict draft validation and external-conflict checks remain. Model regressions
  cover suites, workspace configuration, viewports, and data, and a native-event
  test verifies that saving clears the suite list's invalid status.
- Report and landing deployment targets now retain their last successful URL
  across tab switches and app restarts, with open/copy controls per target.
  Model and native-event regressions cover provider identity, failed publication,
  safe URLs, destination edits, disk reload, and compact light/dark layouts.
- Desktop Workspace files now lists every regular file under `common`, including
  `_on-ready.js`, `_override.css`, and nested, extensionless, or binary assets.
  Suite-like helper names stay separate from runnable suites. UTF-8 text files up
  to 4 MiB are editable regardless of extension; JavaScript, CSS, and other text
  use Source without configuration parsing. Binary, non-UTF-8, unreadable, and
  oversized files remain visible but disabled. Model and native-event regressions
  cover discovery, raw Save/Save As, undo/redo, external conflicts, size limits,
  mouse/keyboard guards, and sidebar scrolling in both themes/window sizes.
- Duplicate scenario-ID errors now identify the suite, source file, and both
  conflicting scenario entries, including numbers, labels, and URLs with
  only passwords redacted. Parser and multi-suite regressions cover
  URL-derived IDs, label slugs, case-insensitive collisions, and valid reused URLs.
- Desktop deployment now supports Cloudflare Workers Static Assets with secure
  target credentials, incremental uploads, and verified publication. A live check
  confirmed report bytes, suite deep links, headers, missing-file 404s, and reuse
  on an unchanged redeploy. The client translates the Netlify index-page rewrite
  to Cloudflare's canonical root and rejects Azure access policies before API calls.
- Cloudflare deployment creates missing Workers and publishes to production by
  default. Saved targets also expose private/preserve routing, HTML behavior,
  compatibility date, and exclusions. Uploads honor single-asset/concurrency hints,
  invalidate MIME changes, bound raw memory, and distinguish rejected publications
  from uncertain outcomes without retrying publication.
- Historical: Azure release preparation waited for `vswhere` before selecting
  MSBuild to avoid a stale native exit code. The Azure publishing pipeline and
  its provider-specific checks were retired in the 2026-10-22 GitHub migration.
- Source now supports selected-line comments, indentation, duplication, movement,
  and deletion through focused shortcuts and an Edit menu. GUI regressions cover
  undo/redo, JSON comment rejection, read-only and busy guards, Unicode/CRLF, and
  reversed selections. Exclusive end-line indentation and Ctrl+Shift+Z routing
  no longer affect an unselected line or invoke the wrong document history.
- Test suite rows now expose Rename/Delete context actions and focus-scoped F2/Delete
  keys. Guarded operations update references, historical test runs, local report
  manifests, and desktop selections/activity across known output roots. Optional
  `displayName` is editable in Fields and Rename and labels desktop/web UIs without
  changing filenames or IDs. Model, native-event, and desktop/mobile browser
  regressions cover preservation, rollback, focus, escaping, and stable routes.
- Source suggestions now accept Tab as well as Enter, preserving normal indentation
  outside the menu. Window reactivation restores lost focus only to the same visible
  source document without displacing another control. GUI regressions cover acceptance,
  Escape, indentation, and restoration guards; native schema smoke verifies keyboard
  operation after Alt+Tab away and native reactivation without an editor click.
- Snapshot [Netlify headers](frontend/hosting/_headers) now include
  `Referrer-Policy: no-referrer` and `X-Content-Type-Options: nosniff`, matching
  [Azure](frontend/hosting/staticwebapp.config.json). Generated assets were rebuilt,
  and the [hosting regression](src/snapshot/site.rs) passes. Cache assertions check
  required directives independently of their order or additional shared-cache directives.
- Desktop suite-creation and sidebar-scroll test fixtures now account for the
  workspace files created automatically on connection. Suite creation verifies
  preservation of existing entries; scrolling covers seven, eight, nine, and
  twelve total files in light/dark compact/wide windows. Both regressions pass
  without changing runtime discovery or layout.
- Git diagnostics now redact full authorization diagnostics case-insensitively,
  including multiline values, before display or copying. Live output is bounded,
  buffers complete lines across read boundaries, and omits remaining output after
  sensitive/oversized diagnostics. Synthetic regression tests cover URL secrets,
  header casing, whitespace, chunk splitting, and output limits.
- Desktop now accepts blank and comment-only workspace YAML as defaults, matching
  the CLI without rewriting the source. Regressions cover first-field edits,
  resetting the last field, exact undo, and continued rejection of explicit nulls
  and invalid non-workspace documents.
- Desktop folder opening now creates missing runtime defaults automatically,
  including `regressify.yaml`, without generating example suites or external-editor
  assets. CLI `init` shares workspace-config creation. Focused regressions cover
  repeat/concurrent setup, alternate YAML formats, preservation, and failed opens.
- Results Fit area and Fit width now report the rendered zoom to one decimal
  place. GUI regressions cover image shapes, tabs, both window sizes, preview
  resizing, and manual zoom. Comparison fixtures now use the shared capture-owned
  error artwork accessor, resolving the stale includes that blocked GUI tests.
- URL-only scenarios now share friendly names across desktop catalogs, draft
  headings, Results, and snapshot navigation/capture headings. Complete-suite
  display names are recorded independently of IDs and filenames; older reports
  use the same URL fallback. Model and desktop/mobile browser regressions cover
  naming collisions, repeated viewports, and unchanged capture identity.
- Desktop lists now have focus-scoped keyboard selection and navigation. Suite
  and scenario Ctrl+A/ranges respect filters; run checklists and Git trees retain
  their selection boundaries. Viewport, capture, workspace-file, and action lists
  support keyboard navigation without intercepting text-editing shortcuts.
- New and Rename suite dialogs now focus and select the filename stem, accept
  Enter from inputs and focused Create/Save buttons, and include a close X.
  Keyboard Cancel/X remain non-destructive; GUI regressions cover dismissal,
  busy-state locks, invalid names, collision preservation, and retry.
- Snapshot overview, suite results, and image review now share a responsive React
  SPA with clean URLs, light/dark themes, and quick suite navigation. Generated
  JS, CSS, fonts, JSON, and every image use stable filenames with `?v=` versions.
  Snapshot generation preserves capture history; deployment packages only the
  active manifest and refreshes versions after compression without renaming files.
  Frontend, Rust, worker, and local browser tests cover it.
- Snapshot review now has independently scrolling panes, a resizable suite/scenario
  navigator scoped to the current suite, native page-only image scrolling, and a
  selectable Info popover. A searchable suite dropdown keeps the current suite
  visible and overlays scenarios instead of expanding the pane. Suite failure
  arrows jump between filtered failed cards; desktop/mobile browser checks cover
  navigation, keyboard selection, dismissal, resize, scrolling, and copying.
- Snapshot branding now shares the desktop icon for the logo/favicon. Suite and
  image browser titles include the suite name. Suite list rows show uncropped,
  side-by-side Reference/Test/optional Diff previews, with mobile, missing-image,
  and long-label browser coverage.
- Snapshot side-by-side review now synchronizes high-contrast pixel crosshairs
  across Reference/Test/Diff. Desktop/mobile browser checks cover unequal image
  sizes, zoom, missing images, pointer cleanup, and unchanged native scrolling.
- Snapshot themes and initial page backgrounds now apply before the app bundle
  loads, removing light/dark startup flashes. Preferences synchronize across tabs
  without startup writes; desktop/mobile regressions cover system changes, invalid
  or blocked storage, and preference resets.
- Snapshot footers now stay at the viewport bottom on short, empty, and missing
  pages and follow long content in normal flow. Desktop/mobile footer regressions
  cover document scrolling without overlap, including suite pages.
- Desktop Snapshot and Deploy no longer pass built-in report text as explicit
  CLI overrides. Workspace snapshot title, heading, and Markdown subheading now
  reach staged Netlify/Azure reports. Legacy activity's prefilled defaults migrate
  to inherited values; custom and newly saved explicit overrides are preserved.
- Desktop update checks now run in the background for every newly opened instance,
  even inside a recent check's eight-hour window, then follow the shared eight-hour
  schedule while windows stay open. One check/download owner per user cache
  prevents concurrent work; startup preserves pauses and checksum retry limits.
  Every instance verifies the shared installer before showing its banner.
  Model and GUI tests cover startup, scheduling, ownership, cached reuse, pause,
  and shutdown takeover.
- Deployment staging no longer uploads unused TTF fonts. Exact-ZIP regression
  coverage confirms unreferenced old/current-run captures, diffs, source maps,
  metadata, and unselected suites are excluded without modifying source files.
- Native smoke shortcuts use typed `SendInput` events with balanced modifiers and
  extended navigation flags. The complete default authoring and `-SchemaFlows`
  checks pass, including completion, clipboard operations, saves, and preference
  restoration; [headless checks](ci/test-desktop-smoke.ps1) cover key-event generation.
- Netlify uses asynchronous digest manifests and uploads only missing content, with four concurrent file requests and bounded per-file retries. The one-hour deadline and periodic stall warnings remain; deployment creation is never automatically retried. Live publication and unchanged-content reuse were verified with a synthetic report.
- Netlify site validation and status reads now retry interrupted or timed-out response bodies after successful headers instead of exiting with `Cannot read Netlify response`. Loopback tests verify recovery, six-attempt exhaustion, and redacted timeout/interruption diagnostics; malformed or oversized responses still fail immediately.
- Results approval confirms inline for the current scenario/viewport, refreshes suite failure counts from the recalculated report, and stays in Results; whole-run approval remains in Runs.
- Scenario `selectors` supports full-page defaults, `viewport`, and visible CSS selector clips with stable target-specific filenames and report ordering.
- Optional `save.selector` and scenario `selector` clip their own screenshots while preserving save and `FINAL` filenames. A last applicable scenario save skips the automatic final capture, but explicit `selectors` still run. Unit, desktop schema, and local Chromium tests cover independent selectors, viewport filtering, pixels, error placeholders, and scroll restoration.
- `asyncCompareLimit` is now a validated bounded worker limit for parallel pixel comparison.
- Report regeneration ignores generated diffs and clears stale diff artifacts when a pair becomes a pass.
- Screenshot output writes atomically, preserves color-management PNG chunks, and uses collision-resistant run IDs.
- Capture waits for an interactive DOM, lazy-loaded resources, decoded fonts/images, and stable layout. Configurable animation stabilization now runs before actions and at each checkpoint/final capture. `save` shares the final capture's resolved delay and bounded settling without replaying lazy-load scrolling. Local Chromium regressions cover saved pixels, delay inheritance/overrides, repeated checkpoints, invalid names, animation opt-outs, late-started animations, and preserved hover state.
- Text caret suppression no longer depends on `freezeAnimations`. Checkpoints and final captures hide blinking carets without changing focus, selection, or input values, including when settling is disabled. A local Chromium regression verifies identical screenshot pixels across a blink interval for inputs, textareas, and editable content with animation freezing on and off.
- Lazy-load scrolling now finishes before prerequisite, scenario, and legacy actions instead of disturbing their final hover state. It bypasses smooth scrolling and waits for stable offsets at the top before continuing, including scenarios without actions. Local Chromium regressions cover all action paths, `noScrollTop`, disabled capture settling, delayed/interrupted scrolling, and bounded failure when returning to the top is blocked.
- Interactive actions use full actionability validation, URL replacements apply to `goto`, and iframe waits/coordinates are hardened.
- URL waits support exact URLs, single-segment `*`, multi-segment `**`, and query-value wildcards.

## Resolved In June 2026 Fix Pass

- `press` now uses CDP `Input.dispatchKeyEvent` and supports modifier combinations like `Ctrl+A`, `Shift+Tab`, and `Meta+K`.
- Replacement profiles are loaded, validated, and applied during `test`; invalid regexes fail early as configuration errors.
- Resolved `hideSelectors`/`removeSelectors` are applied through the config cascade.
- `cookiePath` and persisted state paths are confined to the project/output directories; state respects `--site-env`.
- Unknown viewport names, duplicate viewport labels, empty labels, and zero dimensions fail before browser launch.
- Visual mismatches and website/action failures are report results, not process failures.
- `.tests.yml` and `.tests.json` files are parsed from their discovered paths instead of being incorrectly remapped to `.tests.yaml`.
- `needs` dependencies now fail early as configuration errors when missing, duplicated, cyclic, or deeper than 100 levels.
- Duplicate suite formats are deduplicated by suite name with `.tests.yaml` > `.tests.yml` > `.tests.json` precedence.
- `postInteractionWait` defaults to `1000` milliseconds through the workspace/suite/scenario cascade.
- `wait.url` uses active URL replacements in `test` mode; `ref` captures and waits against raw URLs.
- `restore`, `requiredLogin` / `--requiredLogin`, `init`, `install`, and `version` are implemented in the Rust CLI where they fit the Chromium/CDP design.
