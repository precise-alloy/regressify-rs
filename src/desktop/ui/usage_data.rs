//! About's anonymous usage data toggle.
//!
//! The analytics opt-out marker is the only stored copy of this choice; installers write the
//! same file. The dialog rereads it on every open rather than caching it in preferences, and
//! all marker I/O runs on the background executor. Opting out also purges queued events
//! (outside unit tests), matching `DO_NOT_TRACK=1` at launch.

use std::path::PathBuf;

use super::*;

const LABEL: &str = "Send anonymous usage data to help improve Regressify";

/// Where the choice is stored and whether `DO_NOT_TRACK=1` overrides it. GUI tests install
/// one as a global so they never read or change the user's real choice.
#[derive(Clone, Default)]
pub(super) struct UsageDataSource {
    pub(super) marker: Option<PathBuf>,
    pub(super) environment: bool,
}

#[cfg(test)]
impl Global for UsageDataSource {}

impl UsageDataSource {
    /// Resolves the real location and environment. Performs I/O; call it off the UI thread.
    fn current() -> Self {
        Self {
            marker: crate::analytics::opt_out_marker(),
            environment: crate::analytics::environment_opted_out(),
        }
    }

    /// Test builds always use the injected source, defaulting to no marker location.
    fn injected(cx: &App) -> Option<Self> {
        #[cfg(test)]
        return Some(cx.try_global::<Self>().cloned().unwrap_or_default());
        #[cfg(not(test))]
        {
            let _ = cx;
            None
        }
    }
}

enum Choice {
    Loading,
    /// No data directory: tracking stays on and the choice cannot be stored.
    Unavailable,
    /// `DO_NOT_TRACK=1` disables tracking regardless of the marker.
    Overridden,
    Ready {
        marker: PathBuf,
        enabled: bool,
        saving: bool,
    },
}

pub(super) struct UsageData {
    choice: Choice,
    error: Option<SharedString>,
}

impl UsageData {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        let injected = UsageDataSource::injected(cx);
        cx.spawn(async move |this, cx| {
            let choice = cx
                .background_executor()
                .spawn(async move {
                    let source = injected.unwrap_or_else(UsageDataSource::current);
                    match source.marker {
                        _ if source.environment => Choice::Overridden,
                        None => Choice::Unavailable,
                        Some(marker) => Choice::Ready {
                            enabled: !crate::analytics::marker_opts_out(&marker),
                            marker,
                            saving: false,
                        },
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.choice = choice;
                cx.notify();
            });
        })
        .detach();
        Self {
            choice: Choice::Loading,
            error: None,
        }
    }

    fn checked(&self) -> bool {
        match self.choice {
            Choice::Loading | Choice::Overridden => false,
            Choice::Unavailable => true,
            Choice::Ready { enabled, .. } => enabled,
        }
    }

    fn disabled(&self) -> bool {
        !matches!(self.choice, Choice::Ready { saving: false, .. })
    }

    fn note(&self) -> Option<SharedString> {
        if let Some(error) = &self.error {
            return Some(error.clone());
        }
        match self.choice {
            Choice::Overridden => Some("Disabled by the DO_NOT_TRACK environment variable.".into()),
            Choice::Unavailable => Some("The usage data setting location is unavailable.".into()),
            Choice::Loading | Choice::Ready { .. } => None,
        }
    }

    /// Writes the choice; a failed write restores the previous state and reports why.
    fn set(&mut self, checked: bool, cx: &mut Context<Self>) {
        let Choice::Ready {
            marker,
            enabled,
            saving,
        } = &mut self.choice
        else {
            return;
        };
        if *saving || *enabled == checked {
            return;
        }
        let previous = *enabled;
        let marker = marker.clone();
        *enabled = checked;
        *saving = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::analytics::set_opt_out(&marker, !checked) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Choice::Ready {
                    enabled, saving, ..
                } = &mut this.choice
                {
                    *saving = false;
                    if let Err(error) = result {
                        *enabled = previous;
                        this.error =
                            Some(format!("Cannot save the usage data choice: {error}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub(super) fn render(usage: &Entity<UsageData>, window: &mut Window, cx: &App) -> AnyElement {
    let state = usage.read(cx);
    let note = state.note();
    let error = state.error.is_some();
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            Checkbox::new("about-usage-data")
                .label(LABEL)
                .checked(state.checked())
                .disabled(state.disabled())
                .on_click(
                    window
                        .listener_for(usage, |this, checked: &bool, _, cx| this.set(*checked, cx)),
                ),
        )
        .children(note.map(|note| {
            div()
                .id("about-usage-data-note")
                .role(Role::Status)
                .aria_label(note.clone())
                .test_support()
                .text_sm()
                .text_color(if error {
                    cx.theme().danger
                } else {
                    cx.theme().muted_foreground
                })
                .child(note)
        }))
        .into_any_element()
}
