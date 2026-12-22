# Regressify

**Open-source visual regression testing for websites.** Regressify captures screenshots in Chromium, compares them with your approved references, and highlights the pixels that changed. Use the native desktop app to review changes or run the same YAML or JSON tests from the Rust CLI.

[Download](https://regressify.eshn.dev/download/) · [First visual test](#run-your-first-visual-test) · [Desktop guide](https://regressify.eshn.dev/docs/desktop-app/) · [CLI reference](docs/commands.md) · [Build from source](#build-and-validate)

**You changed the checkout button. Did you mean to change shipping too?**

| Reference                                                                             | Test                                                                              | Diff                                                                                                        |
| ------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| ![Blue Continue button and $6.00 shipping](website/src/assets/checkout/reference.png) | ![Orange Continue button and free shipping](website/src/assets/checkout/test.png) | ![Regressify highlights the button and the shipping price in magenta](website/src/assets/checkout/diff.png) |

Regressify flagged **15,360 pixels (14.83%)**. The button turned orange, but shipping also went from **$6.00** to **Free**. [Try the interactive comparison](https://regressify.eshn.dev/#checkout-demo).

- **Test what people actually see.** Capture a whole page, the visible viewport, or a single component after interactions such as opening a menu or filling in a form.
- **Review on your machine.** Compare screenshots side by side, drag a wipe slider, or overlay them. Approve a desktop change without accepting a broken phone layout.
- **Share the evidence.** Generate an interactive static report for teammates to review in a browser. Publish from the desktop app to [Cloudflare, Netlify, or Azure](https://regressify.eshn.dev/docs/desktop-app/publishing-reports/).

## Install

On Windows x64, the [installer](https://regressify.eshn.dev/download/#windows) includes the desktop app and CLI. On macOS (Apple silicon or Intel) and Linux x64 (glibc), use the shell command below for both. The [desktop ZIPs](https://regressify.eshn.dev/download/) don't include the CLI.

These commands download and run a script. Review the [PowerShell](https://regressify.eshn.dev/install.ps1) or [shell](https://regressify.eshn.dev/install.sh) script first. The scripts verify the size and SHA-256 of the downloaded installer or archives. Unsigned apps may trigger Windows SmartScreen or macOS Gatekeeper warnings.

### Windows (PowerShell)

```powershell
irm https://regressify.eshn.dev/install.ps1 | iex
```

### macOS and Linux

```sh
curl -fsSL https://regressify.eshn.dev/install.sh | sh
```

Open a new terminal after setup. On macOS and Linux, follow the installer's `PATH` instructions. Both tools manage Chromium for you, with no Node.js or Playwright runtime. The first capture downloads Chromium if it's missing; run `regressify install` to prepare it ahead of time. See [installation, updates, and usage data](https://regressify.eshn.dev/docs/desktop-app/install/).

## Run your first visual test

### Desktop app

1. Open an empty folder in Regressify Desktop. Choose **New suite**, name it `shop`, and keep the example URL in **Scenario 1**.
1. In **Runs**, select `shop` and choose **Run Reference** to save the original screenshots.
1. Under **Workspace files**, open `_override.css`, add `body { background: gold !important; }`, and save. This changes the page only in Regressify.
1. Choose **Run Test** in **Runs**. In **Results**, compare the original and gold backgrounds. Remove the rule, save, and test again.

For a real project, enter your URL in **Fields** and capture a new reference. When a change is intentional, **Approve This Scenario** updates the reference for the displayed viewport.

[Follow the illustrated desktop guide](https://regressify.eshn.dev/docs/desktop-app/) for editing, Git review, and publishing.

### CLI

Start in an **empty folder**. The starter suite captures `https://example.com` at phone, tablet, and desktop sizes.

```sh
regressify init
regressify ref
```

Once all three reference captures succeed, add this rule to `common/_override.css`. It changes only what Regressify captures.

```css
body { background: gold !important; }
```

Save the file and compare:

```sh
regressify test
```

Expect a mismatch. Open the folder in Regressify Desktop and select **Results**, or inspect the diff PNGs in `.regressify/alloy/bitmaps_test/<run>/`. Remove the rule and rerun `regressify test` to check the fix. A full workspace test also builds a [web report](docs/commands.md#snapshot-site) for HTTP hosting, not `file://` viewing.

## Compare staging with production

In the workspace you initialized, save this as `visual_tests/checkout.tests.yaml`. Substitute your own domains and CSS selector:

```yaml
viewportNames: [phone, desktop]
urlReplacements:
  - ref: https://shop.example
    test: https://staging.shop.example
scenarios:
  - label: Order summary
    url: https://shop.example/checkout
    selector: "#order-summary"
```

Run `regressify ref --test-suite checkout` once to capture the production order summary. Run `regressify test --test-suite checkout` after each staging deployment. Omit `selector` to compare the whole page. Both interfaces read the same files, so a teammate can edit this suite in **Fields** without learning YAML.

**In CI, check the report, not just the exit code.** Visual mismatches, failed actions, and page errors [exit zero](docs/commands.md#exit-codes). Configuration, infrastructure, and artifact write failures exit nonzero.

Make the approved references available to your CI job and give each run a unique ID, for example `regressify --run-id ci-170 test --test-suite checkout`. Check that every expected capture has `status: "pass"` in the [comparison report](docs/commands.md#comparison-reports) at `.regressify/checkout/bitmaps_test/ci-170/report.json`. A run that skips other suites leaves the combined web report unchanged. Run `regressify snapshot` to refresh it.

## Go further

- [Browser actions](docs/create-action.md) and [scenarios](docs/create-scenario.md): test user flows, signed-in pages, iframes, and popup tabs.
- [Request overrides](docs/commands.md#browser-request-overrides): load the same font stylesheet on both sites or change a request header such as `Referer`.
- [Capture stability](docs/commands.md#capture-stability): handle animations, lazy loading, and dynamic content.
- [CLI commands](docs/commands.md#commands): compare saved captures, approve reviewed results, regenerate reports, optimize PNGs, and clean up old runs.
- [MCP authoring](docs/commands.md#mcp-authoring-worker): `regressify init` configures VS Code to use the [read-only MCP service](https://regressify.eshn.dev/mcp) for versioned guides, schemas, and examples.

## Build and Validate

From a checkout with stable Rust, build the CLI or launch the [GPUI Kit](https://gpui-kit.com) desktop app:

```bash
cargo build --release --bin regressify
cargo run -- --help
cargo run --features gui --bin regressify-desktop
```

Use `cargo install --path .` to install the CLI. The desktop app opens a folder picker unless you pass `-- <workspace>` after the binary name. See [desktop build and launch](docs/desktop.md#build-and-launch) for prerequisites.

Run the CLI and headless desktop model checks:

```bash
cargo fmt --all -- --check
cargo check
cargo test --lib
cargo test --features desktop --lib
```

Run full GUI and lint gates:

```bash
cargo test --features gui-tests --all-targets
cargo clippy --features gui --lib -- -D warnings
```

On an interactive Windows desktop, run [the native smoke test](ci/desktop-smoke.ps1) to verify real windows, screenshot rendering, and GUI-to-CLI execution.

Working on the project? Start with the [Rust CLI](src/application.rs), [desktop app](docs/desktop.md), [React report viewer](frontend/README.md), [Astro website](website/README.md), or [release pipeline](docs/desktop.md#release-pipeline). Ordinary Cargo builds use the embedded report assets and don't require JavaScript tooling.

Before tagging after a dependency or toolchain change, maintainers can run [Release Cache](.github/workflows/release-cache.yml) on `master` to warm the native builds without publishing.

## Contributors

- Author and lead developer: [Tuyen Pham](https://github.com/tuyen-at-work)
- Developer and docs maintainer: [Dinh Pham](https://github.com/dinh-pham-optimizely)
- Developers: [Hung Le](https://github.com/lehung1109), [Dung Nguyen Tien](https://github.com/dungnthe130669)
- Advisors (QA): Nga Nguyen, Hanh Nguyen, Duyen Pham — use the tool, provide feedback, and report bugs to help improve Regressify

## License

Copyright (C) 2023-2026 Tuyen Pham. Regressify is free software under the
[GNU Affero General Public License v3.0 or later](LICENSE) and comes with
ABSOLUTELY NO WARRANTY.

An additional permission lets you use Regressify output, such as generated
reports, historical `regressify mcp` exports, `regressify init` files, and documentation
samples, under terms of your choice. See [LICENSING.md](LICENSING.md) for its
exact scope and for third-party components that keep their own licenses.

Rust dependencies must use licenses allowed by [deny.toml](deny.toml). Check them
with `cargo deny check licenses` (requires `cargo-deny`).
