---
title: Install the desktop app
description: Install Regressify Desktop and the CLI on Windows, macOS, or Linux, and keep Windows builds up to date.
sidebar:
  label: Install
  order: 1
lastUpdated: 2026-11-30
---

You can install Regressify on Windows, macOS, and Linux from the [download page](/download/):

- **Windows (PowerShell)**: `irm https://regressify.eshn.dev/install.ps1 | iex` or download `Regressify-Setup-N.N.N.N-x64.exe`
- **macOS and Linux**: `curl -fsSL https://regressify.eshn.dev/install.sh | sh`

On macOS the install command also creates `Regressify.app` in `/Applications` (or `~/Applications` if
`/Applications` isn't writable by your user), so you can open it from Finder, Launchpad or Spotlight. The
`regressify` and `regressify-desktop` commands are still installed to `~/.local/bin`.

On Windows, setup installs to `%LOCALAPPDATA%\Programs\Regressify` without administrator rights and:

- adds desktop and Start-menu shortcuts;
- installs the `regressify` CLI and adds it to your user PATH (open a new terminal, and restart Windows Terminal or VS
  Code if they were open);
- adds **Open with Regressify Desktop** to the folder right-click menu (**Show more options** on Windows 11);
- downloads Chromium to `%LOCALAPPDATA%\regressify\chromium` if missing. The CLI shares it. Installed Chrome or Edge
  can't be used instead.

The test engine is built in, and each run uses its own background process.

**If Chromium fails to download**, the app still installs. Setup uses the system proxy. Set **Proxy** in Runs >
[**Run settings**](/docs/desktop-app/running-tests/#run-settings), then choose **More actions** (…) > **Install Chromium** and wait for "Chromium is ready". Running a
test or reference also retries.

**Uninstalling** removes the app, CLI, shortcuts, menu entries, and PATH entry. Workspaces, preferences, and the
Chromium cache are kept.

## Anonymous usage data

Regressify sends an anonymous event, including the site's public URL, when you publish a report. It never includes
tokens, paths, target names, or report contents. Events wait in a local queue until they are sent. Opting out also
deletes events that haven't been sent yet. To opt out:

- **Any platform, after installing**: open **Help** > **About** and uncheck **Send anonymous usage data to help improve
  Regressify**. Check it again to turn usage data back on.
- **Windows**: uncheck the same option during setup. Setup shows your current choice, and updates keep it. For silent
  installs, pass `/MERGETASKS=!analytics`.
- **macOS and Linux**: `curl -fsSL https://regressify.eshn.dev/install.sh | DO_NOT_TRACK=1 sh`. Put `DO_NOT_TRACK=1`
  before `sh`, not before `curl`. Later installs without it keep your choice.

Setup and About record the choice as an empty file named `analytics-disabled` in `%LOCALAPPDATA%\regressify`
(Windows), `~/Library/Application Support/regressify` (macOS), or `$XDG_DATA_HOME/regressify` (Linux, default
`~/.local/share/regressify`). Deleting that file also turns usage data back on, and uninstalling on Windows removes it.
Setting `DO_NOT_TRACK=1` in your environment also turns usage data off; About then shows the option unchecked and
disabled.

Opting out only affects events from then on. Events that were already sent stay in the project's usage statistics,
because they're anonymous and Regressify can't tell which ones came from you. To have a published site removed from
those statistics, [open an issue](https://github.com/precise-alloy/regressify-rs/issues) with its URL.

## Updates

Official Windows builds check at startup and every eight hours. You're only notified once the installer is downloaded
and its checksum matches. Updates never install on their own.

1. Click **Software updates** in the title bar. When an update is ready, a banner also offers **Install update**.
1. Click **Check for updates** to check now.
1. Click **Install and restart** (disabled during a run). If you have unsaved edits, choose **Save**, **Discard**, or
   **Cancel**.
1. The installer runs and your workspace reopens. It may ask you to close other windows but never force-closes them.

**Pause download** postpones retries for eight hours. **Copy details** appears after a failure. Closing the dialog
doesn't stop the download.
