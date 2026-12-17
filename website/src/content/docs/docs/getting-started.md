---
title: Getting started
description: Install Regressify, create your first test suite, and run your first visual check.
sidebar:
  order: 1
# The next page is the Desktop app group's Overview; its sidebar label alone
# would not say which overview the card leads to.
next:
  label: Desktop app overview
lastUpdated: 2026-12-17
---

Try a visual test without changing a live site. You'll capture a page, change its background just for the test,
and see the difference. Prefer not to use a terminal? [Create a suite in the desktop app](/docs/desktop-app/editing-suites/#create-a-suite)
and [run it from the Runs tab](/docs/desktop-app/running-tests/#first-run).

## Install

**Windows x64:** use the [Windows installer](/download/#windows) for both the desktop app and CLI.
Open a new terminal after setup.

**macOS (Apple silicon or Intel) and Linux x64 (glibc):** the desktop ZIPs don't include the CLI.
To install both, review the [shell script](/install.sh), run the command below, and follow its `PATH` instructions.

```sh
curl -fsSL https://regressify.eshn.dev/install.sh | sh
```

You only need Rust if you [build from source](/download/#source-heading).

Regressify supports Chromium only. A missing pinned Chromium build is downloaded automatically into a per-user cache shared by
every workspace, the CLI, and the desktop app. Installed Chrome and Edge are not used. To prepare the cache ahead of
offline runs:

```sh
regressify install
```

Regressify sends anonymous usage data when you publish a report. You can turn it off during setup or later in
**Help** > **About**; see [Anonymous usage data](/docs/desktop-app/install/#anonymous-usage-data).

## Create a workspace

Create an empty folder for your tests. In that folder, run:

```sh
regressify init
```

This creates `regressify.yaml`, `common/` files, a starter `visual_tests/alloy.tests.yaml`, and VS Code schema
integration. Missing starter files are created; an existing `regressify.yaml` or `regressify.yml` and existing suites
are kept.

`init` also changes two files in an existing project: it adds or refreshes the `regressify-mcp` server entry in
`.vscode/mcp.json`, keeping your other settings, and it creates or updates a managed `## Regressify CMP` section in
the workspace's `AGENTS.md`. See "Workspace Initialization" in `docs/commands.md` for details.

If you use the desktop app instead, open the folder there. Missing runtime files, including `regressify.yaml`, are
created automatically.

## Write your first suite

For this first run, keep the generated `visual_tests/alloy.tests.yaml` as it is. The starter suite captures one page
at three sizes: phone, tablet, and desktop.

```yaml
scenarios:
  - url: https://example.com
    label: example-home
```

Scenarios can also run actions such as `click`, `input`, `hover`, and `scroll` before the screenshot, and can target
specific viewports. Settings resolve from the scenario, then the suite, then the workspace, then built-in defaults.

## Capture references

Take the baseline screenshots:

```sh
regressify ref --test-suite alloy
```

`ref` promotes only successful captures to references. If a page fails, the failure is written into the report and any
existing reference is left in place.

## Test for visual changes

Once the reference captures succeed, add this rule to `common/_override.css` and save it:

```css
body { background: gold !important; }
```

This changes the page only in Regressify's browser. Capture it again and compare against the references:

```sh
regressify test --test-suite alloy
```

Expect a mismatch at each size. Open the folder in Regressify Desktop, go to [Results](/docs/desktop-app/reviewing-results/),
and switch between **Reference**, **Test**, and **Diff**. Or inspect the PNGs under
`.regressify/alloy/bitmaps_test/<run>/`. Remove the CSS rule and run `regressify test` again.
The background should match the reference.

A full workspace test also builds an interactive web report at `.regressify/index.html`.
It needs HTTP hosting; opening the file directly with `file://` won't work. Runs that skip suites
or scenarios leave it unchanged; use `regressify snapshot` to rebuild it.

**In CI**, check `.regressify/<suite>/bitmaps_test/<run>/report.json` for the current run.
Look for all expected captures and check that every `tests[].status` is `"pass"`.
Timeouts, failed actions, and mismatches can produce `"fail"` with exit code zero.
Configuration, infrastructure, and artifact write failures return a nonzero exit code.

## Approve intended changes

For your own site, replace the sample URL and label, capture new references, then run tests after each change.
You can also [compare production with staging](/docs/desktop-app/environments-and-domains/).
Once you've reviewed **every viewport** in `alloy` and want to keep the changes, promote its successful screenshots:

```sh
regressify approve --test-suite alloy
```

To update just one scenario at one screen size, use **Approve This Scenario** in the desktop app.
If you find a bug, keep the reference, fix the page, and run `regressify test` again.
