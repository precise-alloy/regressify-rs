use super::*;
use crate::progress::{Counts, Status};
use gpui_kit::component::tag::{Tag, TagVariant};

const ROW_HEIGHT_HINT: f32 = 50.;

enum ActivityRow {
    Summary,
    Suite {
        id: String,
        label: String,
        counts: Counts,
        status: Status,
        expanded: bool,
    },
    Job(usize),
    Ready(usize, usize),
}

impl ActivityRow {
    fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Summary, Self::Summary) => true,
            (Self::Suite { id: a, .. }, Self::Suite { id: b, .. }) => a == b,
            (Self::Job(a), Self::Job(b)) => a == b,
            (Self::Ready(a, i), Self::Ready(b, j)) => a == b && i == j,
            _ => false,
        }
    }
}

pub(super) struct ActivityList {
    state: gpui_kit::ListState,
    rows: Vec<ActivityRow>,
    live_revision: Option<u64>,
}

impl Default for ActivityList {
    fn default() -> Self {
        Self {
            state: gpui_kit::ListState::new(0, ListAlignment::Top, px(100.)),
            rows: Vec::new(),
            live_revision: None,
        }
    }
}

impl ActivityList {
    fn update(&mut self, rows: Vec<ActivityRow>) {
        if rows.len() != self.rows.len()
            || !rows.iter().zip(&self.rows).all(|(a, b)| a.same_target(b))
        {
            // Late jobs and newly failed suites can insert rows above the viewport.
            let mut top = self.state.logical_scroll_top();
            let anchor = self.rows.get(top.item_ix);
            self.state
                .reset_with_uniform_height(rows.len(), px(ROW_HEIGHT_HINT));
            if let Some(anchor) = anchor
                && let Some(index) = rows.iter().position(|row| row.same_target(anchor))
            {
                top.item_ix = index;
                self.state.scroll_to(top);
            }
        }
        self.rows = rows;
    }
}

pub(crate) fn status_color(status: Status, cx: &App) -> Hsla {
    match status {
        Status::Running | Status::Comparing => cx.theme().primary,
        Status::Passed | Status::Captured => cx.theme().success,
        Status::Failed => cx.theme().danger,
        Status::Cancelled => cx.theme().warning,
        Status::Queued => cx.theme().muted_foreground,
    }
}

impl RunPanel {
    /// The completed deployment found its content already published and uploaded nothing.
    fn deployment_unchanged(&self) -> bool {
        matches!(self.manager.outcome, Some(RunOutcome::Completed))
            && self
                .manager
                .progress
                .deployment
                .as_ref()
                .is_some_and(|deployment| deployment.unchanged)
    }

    /// Repeats the skipped deployment with the same target and suites, publishing even though
    /// the content matches the last record, e.g. after the site changed outside this workspace.
    /// The request goes through the normal run guard, which revalidates the suite catalog.
    fn deploy_anyway(&mut self, cx: &mut Context<Self>) {
        if self.running() || !self.deployment_unchanged() {
            return;
        }
        let Some(mut request) = self.manager.request.clone() else {
            return;
        };
        let Some(job) = request.options.deployment.as_mut() else {
            return;
        };
        job.force = true;
        let expected = job.suite_ids.clone();
        let suite_names = self
            .suites
            .iter()
            .filter(|suite| expected.contains(&suite.output_id))
            .map(|suite| suite.name.clone())
            .collect();
        cx.emit(RunEvent::Requested(Box::new(RunIntent {
            request,
            suite_names,
            expected_output_ids: Some(expected),
            review_after_run: false,
        })));
    }

    #[cfg(test)]
    pub(in crate::desktop::ui) fn group_collapsed(&self, suite: &str) -> bool {
        self.collapsed.contains(suite)
    }

    fn outcome_heading(&self, counts: Counts) -> String {
        match &self.manager.outcome {
            Some(RunOutcome::Cancelled) => "Run stopped".into(),
            Some(RunOutcome::Failed(_)) => "Command failed".into(),
            Some(RunOutcome::Completed) if counts.failed > 0 => {
                format!("{} failed, {} passed", counts.failed, counts.passed)
            }
            Some(RunOutcome::Completed) if counts.captured > 0 => {
                format!("{} captured, not compared", counts.captured)
            }
            Some(RunOutcome::Completed) if counts.passed > 0 => format!("{} passed", counts.passed),
            Some(RunOutcome::Completed) => {
                match self.manager.request.as_ref().map(|request| request.command) {
                    Some(RunCommand::Approve) => "Reference images updated".into(),
                    Some(RunCommand::Init) => "Workspace initialized".into(),
                    Some(RunCommand::Install) => "Chromium is ready".into(),
                    Some(RunCommand::Snapshot) => "Report created".into(),
                    Some(RunCommand::Deploy) if self.deployment_unchanged() => {
                        "Site already up to date".into()
                    }
                    Some(RunCommand::Deploy) => "Reports deployed".into(),
                    Some(RunCommand::Optimize) => "Image optimization completed".into(),
                    _ => "Command completed".into(),
                }
            }
            None if self.running() => self
                .manager
                .request
                .as_ref()
                .map(|request| format!("{} in progress", request.command.action_label()))
                .unwrap_or_else(|| "Run in progress".into()),
            None if self.selection.is_empty() => "Select suites to run".into(),
            None => "Ready to run".into(),
        }
    }

    pub(super) fn render_activity(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(request) = self
            .manager
            .request
            .as_ref()
            .filter(|request| request.command == RunCommand::Deploy)
        {
            return self.render_deployment_activity(request, cx);
        }
        // Catalog and selection are locked during execution. A scroll or elapsed-time
        // tick can reuse the row index; visible durations still read the current clock.
        let revision = self.running().then(|| self.manager.progress.revision());
        if revision.is_none() || self.activity.live_revision != revision {
            self.activity.update(self.activity_rows());
            self.activity.live_revision = revision;
        }
        let state = self.activity.state.clone();
        let width = state.viewport_bounds().size.width;
        let list = gpui_kit::list(
            state.clone(),
            cx.processor(|this, index, _, cx| this.render_activity_row(index, cx)),
        )
        .size_full();
        div()
            .id("activity-scroll")
            .test_support()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(
                div()
                    .size_full()
                    .child(list)
                    .on_children_prepainted(move |_, _, _| {
                        // GPUI discards even the estimated heights on first layout and resize.
                        // Restore hints for unseen rows so the thumb spans the full run.
                        if state.viewport_bounds().size.width != width {
                            state.clone().with_uniform_item_height(px(ROW_HEIGHT_HINT));
                        }
                    }),
            )
            .vertical_scrollbar(&self.activity.state)
            .into_any_element()
    }

    fn activity_rows(&self) -> Vec<ActivityRow> {
        let progress = &self.manager.progress;
        let mut rows = vec![ActivityRow::Summary];
        if self.manager.request.is_some() || !progress.scenarios.is_empty() {
            // Jobs from concurrent suites interleave. Group in job order once, not per suite.
            let mut groups = BTreeMap::<&str, (Counts, Vec<usize>)>::new();
            for (id, scenario) in &progress.scenarios {
                let (counts, jobs) = groups.entry(&scenario.job.suite_id).or_default();
                counts.record(scenario.status);
                if !self.failed_only || scenario.status == Status::Failed {
                    jobs.push(*id);
                }
            }
            for suite in progress.suites.values() {
                let (counts, jobs) = groups.remove(suite.id.as_str()).unwrap_or_default();
                if self.failed_only && counts.failed == 0 {
                    continue;
                }
                let expanded = counts.failed > 0 || !self.collapsed.contains(&suite.id);
                let label = self
                    .suites
                    .iter()
                    .find(|s| s.output_id == suite.id)
                    .map_or(suite.name.as_str(), SuiteSummary::label);
                rows.push(ActivityRow::Suite {
                    id: suite.id.clone(),
                    label: label.to_owned(),
                    counts,
                    status: suite_status(counts, suite.finished || progress.finished),
                    expanded,
                });
                if expanded {
                    rows.extend(jobs.into_iter().map(ActivityRow::Job));
                }
            }
        } else {
            for (i, suite) in self.suites.iter().enumerate() {
                if !self.selection.contains(&suite.name) {
                    continue;
                }
                let expanded = !self.collapsed.contains(&suite.output_id);
                let total = self.selection.scenario_count(suite);
                rows.push(ActivityRow::Suite {
                    id: suite.output_id.clone(),
                    label: suite.label().to_owned(),
                    counts: Counts {
                        total,
                        queued: total,
                        ..Default::default()
                    },
                    status: Status::Queued,
                    expanded,
                });
                if expanded {
                    for (j, scenario) in suite.scenarios.iter().enumerate() {
                        if self.scenario_selected(&suite.name, &scenario.id) {
                            rows.push(ActivityRow::Ready(i, j));
                        }
                    }
                }
            }
        }
        rows
    }

    fn elapsed_ms(&self) -> u64 {
        if self.running() {
            self.started
                .map_or(0, |started| started.elapsed().as_millis() as u64)
        } else {
            self.manager.progress.elapsed_ms
        }
    }

    fn render_activity_summary(&self, cx: &mut Context<Self>) -> AnyElement {
        let progress = &self.manager.progress;
        let counts = progress.counts(None);
        let comparisons = progress.comparison_counts(None);
        let results = if comparisons.total > 0 {
            comparisons
        } else {
            counts
        };
        let has_run = self.manager.request.is_some() || !progress.scenarios.is_empty();
        let phase = if has_run {
            if progress.phase.is_empty() {
                "Starting engine"
            } else {
                &progress.phase
            }
        } else {
            "Ready"
        };
        let elapsed = self.elapsed_ms();
        let elapsed_label = if self.manager.recovered_from_reports {
            "--:--".into()
        } else {
            format!("{:02}:{:02}", elapsed / 60_000, elapsed / 1000 % 60)
        };
        let heading = self.outcome_heading(results);
        let mut content =
            div()
                .flex()
                .flex_col()
                .gap_3()
                .p_3()
                .w_full()
                .child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .children(self.manager.request.as_ref().map(|request| {
                                    let label = if self.manager.recovered_from_reports {
                                        "Saved comparison results".into()
                                    } else {
                                        format!(
                                            "{}: {}",
                                            if self.running() {
                                                "Running"
                                            } else {
                                                "Last run"
                                            },
                                            request.command.action_label()
                                        )
                                    };
                                    div()
                                        .id("run-command-context")
                                        .role(Role::Status)
                                        .aria_label(label.clone())
                                        .test_support()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(label)
                                }))
                                .child(
                                    div()
                                        .id("run-outcome-heading")
                                        .role(Role::Status)
                                        .aria_label(heading.clone())
                                        .test_support()
                                        .text_base()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(match &self.manager.outcome {
                                            Some(RunOutcome::Failed(_)) => cx.theme().danger,
                                            Some(RunOutcome::Cancelled) => cx.theme().warning,
                                            Some(_) if counts.failed > 0 => cx.theme().danger,
                                            _ => cx.theme().foreground,
                                        })
                                        .child(heading),
                                )
                                .when_some(
                                    self.archive_page
                                        .as_ref()
                                        .filter(|page| !page.state.can_export()),
                                    |heading, page| {
                                        let warning = format!(
                                            "Log health: {}. Capture results are unchanged.",
                                            page.state.label()
                                        );
                                        heading.child(
                                            div()
                                                .id("run-log-health-warning")
                                                .role(Role::Status)
                                                .aria_label(warning.clone())
                                                .test_support()
                                                .text_xs()
                                                .text_color(cx.theme().warning)
                                                .child(warning),
                                        )
                                    },
                                )
                                .child(
                                    div()
                                        .id("live-phase")
                                        .role(Role::Status)
                                        .aria_label(phase.to_string())
                                        .test_support()
                                        .w_full()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(phase.to_string()),
                                ),
                        )
                        .child(
                            div()
                                .id("run-elapsed")
                                .role(Role::Status)
                                .aria_label(elapsed_label.clone())
                                .test_support()
                                .flex_shrink_0()
                                .text_sm()
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(elapsed_label),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .when(!has_run && !self.selection.is_empty(), |row| {
                            row.child(
                                Button::new("activity-select-suites")
                                    .icon(gpui_kit::assets::IconName::ListChecks)
                                    .label("Select suites")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.tab = 1;
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(has_run, |row| {
                            row.child(
                                Button::new("activity-view-log")
                                    .ghost()
                                    .icon(gpui_kit::assets::IconName::Terminal)
                                    .label("View Log")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.show_all_logs(window, cx)
                                    })),
                            )
                        })
                        .when(
                            matches!(self.manager.outcome, Some(RunOutcome::Completed))
                                && (counts.captured > 0
                                    || self.manager.request.as_ref().is_some_and(|request| {
                                        request.command == RunCommand::Approve
                                    })),
                            |row| {
                                row.child(
                                    Button::new("activity-compare-run")
                                        .icon(gpui_kit::assets::IconName::Images)
                                        .label("Compare This Run")
                                        .disabled(self.disabled)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.compare_completed_run(false, cx)
                                        })),
                                )
                            },
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .border_y_1()
                        .border_color(cx.theme().border)
                        .py_2()
                        .gap_4()
                        .child(self.metric(
                            "total",
                            if comparisons.total > 0 {
                                "Screenshot comparisons"
                            } else {
                                "Scenarios / viewports"
                            },
                            if has_run {
                                results.total
                            } else {
                                self.selected_scenario_count()
                            },
                            cx.theme().foreground,
                        ))
                        .child(self.metric("active", "Running", counts.running, cx.theme().primary))
                        .child(self.metric("passed", "Passed", results.passed, cx.theme().success))
                        .child(self.metric("failed", "Failed", results.failed, cx.theme().danger)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "{} / {} scenario jobs finished",
                                    counts.complete(),
                                    counts.total
                                ))
                                .child(format!(
                                    "{} queued  |  {} captured  |  {} cancelled",
                                    counts.queued, counts.captured, counts.cancelled
                                )),
                        )
                        .child(
                            progress::Progress::new("run-job-progress")
                                .accessibility_label("Scenario job progress")
                                .value(counts.fraction() * 100.)
                                .color(if counts.failed > 0 {
                                    cx.theme().danger
                                } else if counts.cancelled > 0 {
                                    cx.theme().warning
                                } else if counts.captured > 0 && counts.passed == 0 {
                                    cx.theme().info
                                } else {
                                    cx.theme().primary
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(div().font_weight(FontWeight::MEDIUM).child(if has_run {
                            "Suite activity"
                        } else {
                            "Selected suites"
                        }))
                        .child(
                            Checkbox::new("activity-failed-only")
                                .label("Failures only")
                                .checked(self.failed_only)
                                .disabled(!has_run)
                                .on_change(cx.listener(|this, checked, _, cx| {
                                    this.failed_only = *checked;
                                    this.activity.live_revision = None;
                                    cx.notify();
                                })),
                        ),
                );
        if let Some(error) = &progress.error {
            content = content.child(
                div()
                    .px_3()
                    .py_2()
                    .bg(cx.theme().danger.opacity(0.08))
                    .text_color(cx.theme().danger)
                    .child(error.clone()),
            );
        }
        if let Some(error) = &self.manager.persistence_error {
            content = content.child(
                div()
                    .id("run-persistence-error")
                    .role(Role::Status)
                    .aria_label(error.clone())
                    .test_support()
                    .px_3()
                    .py_2()
                    .bg(cx.theme().warning.opacity(0.08))
                    .text_color(cx.theme().warning)
                    .child(error.clone()),
            );
        }
        if !has_run && self.selection.is_empty() {
            content = content.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .py_10()
                    .child(
                        Icon::new(gpui_kit::assets::IconName::ListChecks)
                            .size_8()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child("No suites selected"),
                    )
                    .child(
                        Button::new("activity-select-suites")
                            .label("Select suites")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tab = 1;
                                cx.notify();
                            })),
                    ),
            );
        }
        content.into_any_element()
    }

    fn render_activity_row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let row = match &self.activity.rows[index] {
            ActivityRow::Summary => return self.render_activity_summary(cx),
            ActivityRow::Suite {
                id,
                label,
                counts,
                status,
                expanded,
            } => div()
                .id(SharedString::from(format!("activity-group-{id}")))
                .test_support()
                .child(self.suite_header(id, label, *counts, *status, *expanded, cx))
                .into_any_element(),
            ActivityRow::Job(id) => self.render_job(&self.manager.progress.scenarios[id], cx),
            ActivityRow::Ready(i, j) => {
                let scenario = &self.suites[*i].scenarios[*j];
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .pl_5()
                    .pb_2()
                    .child(
                        Icon::new(gpui_kit::assets::IconName::Circle)
                            .small()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(scenario.label.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Ready"),
                    )
                    .into_any_element()
            }
        };
        div().w_full().px_3().pb_3().child(row).into_any_element()
    }

    fn render_job(
        &self,
        scenario: &crate::progress::ScenarioProgress,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let duration = scenario.started_ms.map(|start| {
            scenario
                .finished_ms
                .unwrap_or_else(|| self.elapsed_ms())
                .saturating_sub(start)
        });
        let status = scenario.status;
        let variant = match status {
            Status::Running | Status::Comparing => TagVariant::Primary,
            Status::Passed | Status::Captured => TagVariant::Success,
            Status::Failed => TagVariant::Danger,
            Status::Cancelled => TagVariant::Warning,
            Status::Queued => TagVariant::Secondary,
        };
        let job_id = scenario.job.id;
        Button::new(("live-row", job_id))
            .ghost()
            .w_full()
            .h_auto()
            .justify_start()
            .accessibility_label(format!(
                "View log: {}{}",
                scenario.job.label,
                if scenario.job.viewport.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", scenario.job.viewport)
                }
            ))
            .tooltip("View scenario run log")
            .on_click(cx.listener(move |this, _, window, cx| this.show_job_log(job_id, window, cx)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w_0()
                    .text_left()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .pb_3()
                    .pl_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div().size_2().rounded_full().child(
                                    gpui_kit::component::badge::Badge::new()
                                        .dot()
                                        .color(status_color(status, cx))
                                        .child(div().size_2()),
                                ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(scenario.job.label.clone()),
                            )
                            .child(
                                div()
                                    .w(px(100.))
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .truncate()
                                    .child(scenario.job.viewport.clone()),
                            )
                            .child(
                                div()
                                    .w(px(64.))
                                    .text_right()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_xs()
                                    .child(
                                        duration
                                            .map(|duration| {
                                                format!("{:.1}s", duration as f64 / 1000.0)
                                            })
                                            .unwrap_or_else(|| "-".into()),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("live-status", scenario.job.id))
                                    .role(Role::Status)
                                    .aria_label(status.label())
                                    .test_support()
                                    .w(px(90.))
                                    .text_right()
                                    .child(
                                        Tag::new()
                                            .with_variant(variant)
                                            .outline()
                                            .child(status.label()),
                                    ),
                            ),
                    )
                    .children(scenario.message.as_ref().map(|message| {
                        div()
                            .pl_5()
                            .text_xs()
                            .text_color(if scenario.infrastructure {
                                cx.theme().danger
                            } else {
                                status_color(status, cx)
                            })
                            .child(if scenario.infrastructure {
                                format!("Execution error: {message}")
                            } else {
                                message.clone()
                            })
                    })),
            )
            .into_any_element()
    }

    fn render_deployment_activity(
        &self,
        request: &RunRequest,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let progress = &self.manager.progress;
        let unchanged = self.deployment_unchanged();
        let (heading, color, icon) = match &self.manager.outcome {
            None => ("Deploying reports", cx.theme().primary, None),
            Some(RunOutcome::Completed) if unchanged => (
                "Site already up to date",
                cx.theme().success,
                Some(gpui_kit::assets::IconName::CircleCheck),
            ),
            Some(RunOutcome::Completed) => (
                "Deployment complete",
                cx.theme().success,
                Some(gpui_kit::assets::IconName::CircleCheck),
            ),
            Some(RunOutcome::Failed(_)) => (
                "Deployment failed",
                cx.theme().danger,
                Some(gpui_kit::assets::IconName::CircleX),
            ),
            Some(RunOutcome::Cancelled) => (
                "Deployment stopped",
                cx.theme().warning,
                Some(gpui_kit::assets::IconName::Square),
            ),
        };
        let phase = if unchanged {
            "No changes since the last deployment to this target; nothing was uploaded"
        } else if progress.phase.is_empty() {
            "Preparing selected reports"
        } else {
            &progress.phase
        };
        let elapsed = if self.manager.outcome.is_none() {
            self.started
                .map(|started| started.elapsed().as_millis() as u64)
                .unwrap_or(progress.elapsed_ms)
        } else {
            progress.elapsed_ms
        };
        let error = progress.error.as_deref().or(match &self.manager.outcome {
            Some(RunOutcome::Failed(error)) => Some(error.as_str()),
            _ => None,
        });
        div()
            .id("activity-scroll")
            .test_support()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .child(
                div()
                    .id("deployment-progress")
                    .role(Role::Group)
                    .aria_label("Report deployment")
                    .test_support()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap_3()
                    .p_4()
                    .w_full()
                    .min_w_0()
                    .bg(color.opacity(0.08))
                    .border_b_1()
                    .border_color(color.opacity(0.35))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .size_8()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(match icon {
                                        Some(icon) => Icon::new(icon)
                                            .size_6()
                                            .text_color(color)
                                            .into_any_element(),
                                        None => div()
                                            .id("deployment-spinner")
                                            .test_support()
                                            .child(
                                                spinner::Spinner::new()
                                                    .with_size(px(24.))
                                                    .color(color),
                                            )
                                            .into_any_element(),
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .id("run-outcome-heading")
                                            .role(Role::Status)
                                            .aria_label(heading)
                                            .test_support()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(color)
                                            .child(heading),
                                    )
                                    .child(
                                        div()
                                            .id("live-phase")
                                            .role(Role::Status)
                                            .aria_label(phase.to_string())
                                            .test_support()
                                            .text_sm()
                                            .truncate()
                                            .child(phase.to_string()),
                                    ),
                            )
                            .child(
                                div()
                                    .id("deployment-elapsed")
                                    .test_support()
                                    .flex_shrink_0()
                                    .text_sm()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .child(format!(
                                        "{:02}:{:02}",
                                        elapsed / 60_000,
                                        elapsed / 1000 % 60
                                    )),
                            ),
                    )
                    .when_some(request.options.deployment.as_ref(), |body, job| {
                        let destination = format!(
                            "{} | {} | {} | {} {}",
                            job.target.name,
                            job.target.provider.label(),
                            if job.target.environment.is_empty() {
                                "Production"
                            } else {
                                &job.target.environment
                            },
                            job.suite_ids.len(),
                            if job.suite_ids.len() == 1 {
                                "suite"
                            } else {
                                "suites"
                            },
                        );
                        body.child(
                            div()
                                .id("deployment-destination")
                                .role(Role::Status)
                                .aria_label(destination.clone())
                                .test_support()
                                .text_sm()
                                .truncate()
                                .child(
                                    gpui_kit::component::label::Label::new(job.target.name.clone())
                                        .secondary(format!(
                                            "| {} | {} | {} {}",
                                            job.target.provider.label(),
                                            if job.target.environment.is_empty() {
                                                "Production"
                                            } else {
                                                &job.target.environment
                                            },
                                            job.suite_ids.len(),
                                            if job.suite_ids.len() == 1 {
                                                "suite"
                                            } else {
                                                "suites"
                                            },
                                        )),
                                ),
                        )
                    }),
            )
            .when_some(error, |body, error| {
                body.child(
                    div()
                        .id("deployment-error")
                        .role(Role::Status)
                        .aria_label(error.to_string())
                        .test_support()
                        .flex_shrink_0()
                        .px_4()
                        .py_3()
                        .text_color(cx.theme().danger)
                        .child(error.to_string()),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .p_4()
                    .child(
                        Button::new("activity-view-log")
                            .icon(gpui_kit::assets::IconName::Terminal)
                            .label("View Log")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.show_all_logs(window, cx)),
                            ),
                    )
                    .when_some(
                        progress
                            .deployment
                            .as_ref()
                            .filter(|_| matches!(self.manager.outcome, Some(RunOutcome::Completed)))
                            .and_then(|deployment| {
                                deployment.url.clone().map(|url| (deployment, url))
                            }),
                        |row, (deployment, url)| {
                            row.child(
                                Button::new("deployment-open-site")
                                    .primary()
                                    .icon(gpui_kit::assets::IconName::ExternalLink)
                                    .label("Open Site")
                                    .tooltip(format!("{}: {url}", deployment.target))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(error) = open::that_detached(&url) {
                                            this.status =
                                                format!("Cannot open deployed site: {error}");
                                            cx.notify();
                                        }
                                    })),
                            )
                        },
                    )
                    .when(unchanged, |row| {
                        row.child(
                            Button::new("deployment-deploy-anyway")
                                .icon(gpui_kit::assets::IconName::CloudUpload)
                                .label("Deploy anyway")
                                .accessibility_label("Deploy the same reports anyway")
                                .tooltip(
                                    "Publish again even though nothing changed, for example after the site was changed from another workspace",
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.deploy_anyway(cx))),
                        )
                    }),
            )
            .child(
                div()
                    .id("deployment-live-log")
                    .role(Role::Group)
                    .aria_label("Deployment log")
                    .test_support()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .px_4()
                            .py_2()
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child("Deployment log"),
                            )
                            .child(
                                Button::new("copy-deployment-log")
                                    .ghost()
                                    .icon(IconName::Copy)
                                    .tooltip("Copy log")
                                    .accessibility_label("Copy deployment log")
                                    .disabled(self.log_text.is_empty())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            this.log_text.clone(),
                                        ))
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("deployment-log-editor")
                            .test_support()
                            .flex_1()
                            .min_h_0()
                            .child(
                                CodeEditor::new(&self.log)
                                    .aria_label("Deployment log text")
                                    .size_full()
                                    .readonly(true),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn metric(
        &self,
        id: &'static str,
        label: &'static str,
        value: usize,
        color: Hsla,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w(px(100.))
            .flex_1()
            .child(
                div()
                    .id(SharedString::from(format!("metric-{id}")))
                    .role(Role::Status)
                    .aria_label(format!("{label}: {value}"))
                    .test_support()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(value.to_string()),
            )
            .child(div().text_xs().child(label))
            .into_any_element()
    }

    fn suite_header(
        &self,
        id: &str,
        name: &str,
        counts: Counts,
        status: Status,
        expanded: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = id.to_string();
        div()
            .flex()
            .items_center()
            .gap_3()
            .px_2()
            .py_2()
            .bg(cx.theme().muted.opacity(0.5))
            .child(
                Button::new(SharedString::from(format!("toggle-suite-{id}")))
                    .ghost()
                    .open(expanded)
                    .icon(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .tooltip("Expand or collapse suite")
                    .accessibility_label(format!("Expand or collapse suite {name}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if expanded {
                            this.collapsed.insert(id.clone());
                        } else {
                            this.collapsed.remove(&id);
                        }
                        this.activity.live_revision = None;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name.to_string()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{} / {}", counts.complete(), counts.total)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(status_color(status, cx))
                    .child(status.label()),
            )
            .into_any_element()
    }
}

fn suite_status(counts: Counts, finished: bool) -> Status {
    if counts.running > 0 {
        Status::Running
    } else if counts.queued > 0 && !finished {
        Status::Queued
    } else if counts.failed > 0 {
        Status::Failed
    } else if counts.cancelled > 0 {
        Status::Cancelled
    } else if counts.passed > 0 || counts.total == 0 && finished {
        Status::Passed
    } else {
        Status::Captured
    }
}

#[cfg(all(test, feature = "gui-tests"))]
mod tests {
    use crate::desktop::deployment::{DeployTarget, DeploymentJob, DeploymentProvider};
    use crate::desktop::runner::{LogLine, RunCommand, RunOptions, RunOutcome, RunRequest};
    use crate::progress::{Event, Record};
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AppContext, TestAppContext, px, size};

    #[gpui_kit::test]
    fn activity_scroll_keeps_large_runs_bounded_and_targets_the_visible_job(
        cx: &mut TestAppContext,
    ) {
        use crate::progress::Job;
        use gpui_kit::{ScrollDelta, point};

        let directory = tempfile::tempdir().unwrap();
        let (handle, view) = super::super::super::tests::editor_at_size(
            cx,
            directory.path(),
            size(px(1320.), px(840.)),
        );
        cx.update_window(handle.into(), |_, window, cx| {
            let runs = view.read(cx).runs.clone();
            view.update(cx, |this, cx| {
                this.main_tab = 1;
                cx.notify();
            });
            runs.update(cx, |panel, cx| {
                (panel.manager, _) = crate::desktop::runner::tests::polling_fixture();
                for id in 1..=1200 {
                    let suite = format!("suite-{:02}", (id - 1) % 24);
                    panel.manager.progress.apply(Record {
                        version: 1,
                        elapsed_ms: 0,
                        event: Event::Queued {
                            job: Job {
                                id,
                                suite_id: suite.clone(),
                                suite_name: suite,
                                scenario_id: id.to_string(),
                                label: format!("Page {id}"),
                                viewport: "Desktop".into(),
                                captures: vec![format!("capture-{id}")],
                            },
                        },
                    });
                }
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.find(("live-row", 1_usize)).visible());
            assert!(window.try_find(("live-row", 1200_usize)).is_none());
            assert_eq!(
                window.find("metric-total").label(),
                Some("Scenarios / viewports: 1200")
            );
            let scroll = |window: &mut gpui_kit::Window, dy, cx: &mut gpui_kit::App| {
                window.scroll(
                    "activity-scroll",
                    ScrollDelta::Pixels(point(px(0.), px(dy))),
                    cx,
                );
                window.render_frame(cx);
            };
            window.click("toggle-suite-suite-00", cx);
            assert!(window.try_find(("live-row", 1_usize)).is_none());
            assert!(window.find(("live-row", 2_usize)).visible());
            window.click("toggle-suite-suite-00", cx);
            assert!(window.find(("live-row", 1_usize)).visible());
            scroll(window, -100_000., cx);
            assert!(window.try_find(("live-row", 1_usize)).is_none());
            assert!(window.find(("live-row", 1200_usize)).visible());
            let top = window.find(("live-row", 1176_usize)).bounds().top();
            runs.update(cx, |panel, cx| {
                panel.manager.progress.apply(Record {
                    version: 1,
                    elapsed_ms: 50,
                    event: Event::SuiteQueued {
                        id: "ahead".into(),
                        name: "New suite".into(),
                    },
                });
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(window.find(("live-row", 1176_usize)).bounds().top(), top);
            runs.update(cx, |panel, cx| {
                panel.manager.progress.apply(Record {
                    version: 1,
                    elapsed_ms: 100,
                    event: Event::Captured {
                        id: 1176,
                        error: Some("First line\nSecond line\nThird line".into()),
                        infrastructure: true,
                    },
                });
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find(("live-status", 1176_usize)).label(),
                Some("Failed")
            );
            scroll(window, -100_000., cx);
            let failed = window.find(("live-row", 1176_usize)).bounds();
            let last = window.find(("live-row", 1200_usize)).bounds();
            assert!(failed.size.height > last.size.height);
            assert!(failed.bottom() <= last.top());
            window.click(("live-row", 1200_usize), cx);
            assert_eq!(
                window.find("run-log-heading").label(),
                Some("suite-23 / Page 1200 / Desktop")
            );
            window.click("log-activity", cx);
            assert!(window.find(("live-row", 1200_usize)).visible());
            let bounds = window.find("activity-scroll").bounds();
            window.drag(
                point(bounds.right() - px(8.), bounds.bottom() - px(8.)),
                point(bounds.right() - px(8.), bounds.top() + px(8.)),
                cx,
            );
            window.render_frame(cx);
            assert!(window.find(("live-row", 1_usize)).visible());
            window.resize(size(px(1000.), px(640.)));
            window.bounds_changed(cx);
            window.render_frame(cx);
            scroll(window, -100_000., cx);
            assert!(window.find(("live-row", 1200_usize)).visible());
            scroll(window, 100_000., cx);
            window.click("activity-failed-only", cx);
            assert!(window.try_find(("live-row", 1_usize)).is_none());
            assert!(window.find(("live-row", 1176_usize)).visible());
            assert_eq!(
                window.find("metric-total").label(),
                Some("Scenarios / viewports: 1200")
            );
        })
        .unwrap();
    }

    fn deployment_request(root: &std::path::Path) -> RunRequest {
        RunRequest {
            root: root.to_path_buf(),
            command: RunCommand::Deploy,
            options: RunOptions {
                deployment: Some(DeploymentJob {
                    target: DeployTarget {
                        id: "qa".into(),
                        name: "QA reports".into(),
                        published_url: None,
                        provider: DeploymentProvider::AzureSwa,
                        credential_id: None,
                        named_token_id: None,
                        environment: "preview".into(),
                        site_id: String::new(),
                        cloudflare: None,
                    },
                    suite_ids: vec!["ui-test".into()],
                    catalog_ids: vec!["ui-test".into()],
                    partial_confirmed: false,
                    force: false,
                    mode: crate::desktop::deployment::DeploymentMode::Replace,
                    remove_ids: Vec::new(),
                }),
                ..Default::default()
            },
        }
    }

    #[gpui_kit::test]
    fn chromium_install_phases_fit_and_logs_remain_accessible(cx: &mut TestAppContext) {
        let phases = [
            "Waiting for Chromium cache lock (120s elapsed; another Regressify process is preparing the browser)",
            "Connecting to Chromium download server (25s elapsed; waiting for response)",
            "Downloading Chromium: 128.0/300.0 MiB (43%), 1.25 MiB/s, 102s elapsed; no data for 55s",
            "Downloading Chromium: 128.0 MiB (total size unknown), 1.25 MiB/s, 102s elapsed; no data for 55s",
            "Extracting Chromium (120s elapsed; unpacking files)",
            "Verifying and saving Chromium installation",
            "Chromium ready",
            "Capturing scenarios",
        ];
        for (width, height) in [(1080., 720.), (1600., 1000.)] {
            let directory = tempfile::tempdir().unwrap();
            let (handle, view) = super::super::super::tests::editor_at_size(
                cx,
                directory.path(),
                size(px(width), px(height)),
            );
            cx.update_window(handle.into(), |_, window, cx| {
                view.update(cx, |this, cx| {
                    this.main_tab = 1;
                    this.runs.update(cx, |panel, cx| {
                        panel.manager.request = Some(RunRequest {
                            root: directory.path().to_path_buf(),
                            command: RunCommand::Reference,
                            options: RunOptions::default(),
                        });
                        cx.notify();
                    });
                    cx.notify();
                });
                for dark in [false, true] {
                    super::super::super::design::apply_theme(dark, Some(window), cx);
                    for phase in phases {
                        view.update(cx, |this, cx| {
                            this.runs.update(cx, |panel, cx| {
                                panel.manager.progress.apply(Record {
                                    version: 1,
                                    elapsed_ms: 102_000,
                                    event: Event::Phase { name: phase.into() },
                                });
                                panel.manager.logs.push_back(LogLine {
                                    stderr: true,
                                    text: format!("{phase}\n"),
                                });
                                cx.notify();
                            });
                        });
                        window.render_frame(cx);
                        assert_eq!(window.find("live-phase").label(), Some(phase));
                        let bounds = window.find("live-phase").bounds();
                        let elapsed = window.find("run-elapsed").bounds();
                        let log = window.find("activity-view-log").bounds();
                        assert!(bounds.size.width > px(0.));
                        assert!(bounds.size.height > px(0.));
                        assert!(bounds.origin.x + bounds.size.width <= elapsed.origin.x);
                        assert!(elapsed.origin.x + elapsed.size.width <= px(width));
                        assert!(bounds.origin.y + bounds.size.height <= log.origin.y);
                        assert!(log.origin.y + log.size.height <= px(height));
                    }
                }
                window.click("activity-view-log", cx);
                window.render_frame(cx);
                assert_eq!(window.find("run-log-heading").label(), Some("All run logs"));
            })
            .unwrap();
        }
    }

    #[gpui_kit::test]
    fn deployment_activity_shows_phases_and_outcomes(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (handle, view) = super::super::super::tests::editor(cx, directory.path());
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |this, cx| {
                this.main_tab = 1;
                this.runs.update(cx, |panel, cx| {
                    panel.manager.request = Some(deployment_request(directory.path()));
                    panel.manager.logs.push_back(LogLine {
                        stderr: true,
                        text: "Azure tier: Free; storage budget 250 MiB\n".into(),
                    });
                    panel.manager.progress.apply(Record {
                        version: 1,
                        elapsed_ms: 1200,
                        event: Event::Phase {
                            name: "Uploading selected reports".into(),
                        },
                    });
                    panel.refresh_log(window, cx);
                    cx.notify();
                });
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("deployment-progress").is_some());
            assert!(window.try_find("artifact-status").is_none());
            assert!(window.find("deployment-live-log").visible());
            assert_eq!(
                view.read(cx).runs.read(cx).log_text,
                "[stderr] Azure tier: Free; storage budget 250 MiB\n"
            );
            assert_eq!(
                window.find("run-outcome-heading").label(),
                Some("Deploying reports")
            );
            assert_eq!(
                window.find("live-phase").label(),
                Some("Uploading selected reports")
            );
            assert!(window.try_find("metric-total").is_none());
            assert!(window.try_find("deployment-open-site").is_none());
            assert!(window.find("deployment-spinner").visible());
            assert!(
                window
                    .find("deployment-destination")
                    .label()
                    .unwrap()
                    .contains("QA reports")
            );

            for phase in [
                "Validating Azure deployment target",
                "Packaging selected reports",
                "Uploading selected reports",
                "Waiting for Azure deployment",
                "Validating Netlify deployment target",
                "Packaging selected reports for Netlify",
                "Waiting for Netlify deployment",
            ] {
                view.update(cx, |this, cx| {
                    this.runs.update(cx, |panel, cx| {
                        panel.manager.progress.apply(Record {
                            version: 1,
                            elapsed_ms: 1800,
                            event: Event::Phase { name: phase.into() },
                        });
                        panel.manager.logs.push_back(LogLine {
                            stderr: true,
                            text: format!("{phase}\n"),
                        });
                        panel.refresh_log(window, cx);
                        cx.notify();
                    });
                });
                window.render_frame(cx);
                assert_eq!(window.find("live-phase").label(), Some(phase));
                assert!(view.read(cx).runs.read(cx).log_text.ends_with(&format!("{phase}\n")));
                assert!(window.find("deployment-spinner").visible());
            }
            window.click("copy-deployment-log", cx);
            assert_eq!(
                cx.read_from_clipboard().unwrap().text().unwrap(),
                view.read(cx).runs.read(cx).log_text
            );
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("not the deployment log".into()));
            window.click("deployment-log-editor", cx);
            window.press("ctrl-a", cx);
            window.press("ctrl-c", cx);
            assert_eq!(
                cx.read_from_clipboard().unwrap().text().unwrap(),
                view.read(cx).runs.read(cx).log_text
            );
            window.input("cannot edit deployment logs", cx);
            assert_eq!(
                view.read(cx).runs.read(cx).log.read(cx).value().as_str(),
                view.read(cx).runs.read(cx).log_text
            );
            window.click("activity-view-log", cx);
            window.render_frame(cx);
            assert_eq!(window.find("run-log-heading").label(), Some("All run logs"));
            window.click("log-activity", cx);
            window.render_frame(cx);
            assert!(window.find("deployment-progress").visible());

            for (outcome, heading) in [
                (RunOutcome::Completed, "Deployment complete"),
                (
                    RunOutcome::Failed("Upload unavailable".into()),
                    "Deployment failed",
                ),
                (RunOutcome::Cancelled, "Deployment stopped"),
            ] {
                view.update(cx, |this, cx| {
                    this.runs.update(cx, |panel, cx| {
                        panel.manager.progress.apply(Record {
                            version: 1,
                            elapsed_ms: 2400,
                            event: Event::Deployed {
                                target: "QA reports".into(),
                                url: Some("https://reports.example.com".into()),
                                fingerprint: Some("a".repeat(64)),
                                input_fingerprint: None,
                                unchanged: false,
                                suites: None,
                            },
                        });
                        panel.manager.outcome = Some(outcome.clone());
                        panel.manager.persistence_error = matches!(outcome, RunOutcome::Completed)
                            .then(|| "Site deployed, but its URL could not be saved to the target".into());
                        panel.status = panel.completion_status();
                        if matches!(outcome, RunOutcome::Completed) {
                            assert_eq!(panel.status, "Completed. Local save failed: Site deployed, but its URL could not be saved to the target");
                        }
                        cx.notify();
                    });
                });
                window.render_frame(cx);
                assert_eq!(window.find("run-outcome-heading").label(), Some(heading));
                assert!(window.try_find("deployment-spinner").is_none());
                if let RunOutcome::Failed(error) = &outcome {
                    assert_eq!(
                        window.find("deployment-error").label(),
                        Some(error.as_str())
                    );
                }
                assert_eq!(
                    window.try_find("deployment-open-site").is_some(),
                    matches!(outcome, RunOutcome::Completed)
                );
                assert!(window.try_find("deployment-deploy-anyway").is_none());
            }
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn skipped_deployment_reports_up_to_date_and_offers_deploy_anyway(cx: &mut TestAppContext) {
        use std::{cell::RefCell, rc::Rc};
        let directory = tempfile::tempdir().unwrap();
        let (handle, view) = super::super::super::tests::editor(cx, directory.path());
        let requests = Rc::new(RefCell::new(Vec::<super::RunIntent>::new()));
        let received = requests.clone();
        let _subscription = cx.update(|cx| {
            view.update(cx, |this, cx| {
                cx.subscribe(&this.runs, move |_, _, event, _| {
                    if let super::RunEvent::Requested(intent) = event {
                        received.borrow_mut().push((**intent).clone());
                    }
                })
            })
        });
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |this, cx| {
                this.main_tab = 1;
                // Keep the editor from launching a real worker for the emitted request.
                this.busy = true;
                this.runs.update(cx, |panel, cx| {
                    panel.manager.request = Some(deployment_request(directory.path()));
                    panel.manager.progress.apply(Record {
                        version: 1,
                        elapsed_ms: 900,
                        event: Event::Deployed {
                            target: "QA reports".into(),
                            url: Some("https://reports.example.com".into()),
                            fingerprint: Some("b".repeat(64)),
                            input_fingerprint: None,
                            unchanged: true,
                            suites: None,
                        },
                    });
                    panel.manager.progress.end(false, None);
                    cx.notify();
                });
                cx.notify();
            });
            window.render_frame(cx);
            // Unfinished and failed runs never offer a forced repeat.
            for outcome in [None, Some(RunOutcome::Failed("Upload unavailable".into()))] {
                view.update(cx, |this, cx| {
                    this.runs.update(cx, |panel, cx| {
                        panel.manager.outcome = outcome.clone();
                        cx.notify();
                    });
                });
                window.render_frame(cx);
                assert!(window.try_find("deployment-deploy-anyway").is_none());
            }
            view.update(cx, |this, cx| {
                this.runs.update(cx, |panel, cx| {
                    panel.manager.outcome = Some(RunOutcome::Completed);
                    cx.notify();
                });
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("run-outcome-heading").label(),
                Some("Site already up to date")
            );
            assert_eq!(
                window.find("live-phase").label(),
                Some("No changes since the last deployment to this target; nothing was uploaded")
            );
            assert!(window.find("deployment-open-site").visible());
            assert!(window.find("deployment-deploy-anyway").visible());
            window.click("deployment-deploy-anyway", cx);
        })
        .unwrap();
        let requests = requests.borrow();
        assert_eq!(requests.len(), 1);
        let intent = &requests[0];
        assert_eq!(intent.request.command, RunCommand::Deploy);
        let job = intent.request.options.deployment.as_ref().unwrap();
        assert!(job.force);
        assert_eq!(job.target.id, "qa");
        assert_eq!(job.suite_ids, vec!["ui-test".to_string()]);
        assert_eq!(
            intent.expected_output_ids,
            Some(vec!["ui-test".to_string()])
        );
        assert!(!intent.review_after_run);
    }

    #[gpui_kit::test]
    fn deployment_activity_fits_compact_and_wide_windows(cx: &mut TestAppContext) {
        for (width, height) in [(1080., 720.), (1600., 1000.)] {
            let directory = tempfile::tempdir().unwrap();
            let (handle, view) = super::super::super::tests::editor_at_size(
                cx,
                directory.path(),
                size(px(width), px(height)),
            );
            cx.update_window(handle.into(), |_, window, cx| {
                view.update(cx, |this, cx| {
                    this.main_tab = 1;
                    this.runs.update(cx, |panel, cx| {
                        panel.command = RunCommand::Deploy;
                        panel.suites[0].name = "Long deployment suite ".repeat(30);
                        panel.select_all(true, cx);
                        let mut request = deployment_request(directory.path());
                        let job = request.options.deployment.as_mut().unwrap();
                        job.target.name = "Long deployment destination ".repeat(4);
                        job.target.provider = DeploymentProvider::Netlify;
                        job.target.environment.clear();
                        panel.manager.request = Some(request);
                        panel.manager.progress.phase =
                            format!("Uploading selected reports {}", "details".repeat(40));
                        panel.manager.logs.extend((0..30).map(|index| LogLine {
                            stderr: true,
                            text: format!("Upload step {index}: {}\n", "details ".repeat(100)),
                        }));
                        panel.refresh_log(window, cx);
                        cx.notify();
                    });
                    cx.notify();
                });
                for dark in [false, true] {
                    super::super::super::design::apply_theme(dark, Some(window), cx);
                    window.render_frame(cx);
                    assert!(window.try_find("run-scope").is_none());
                    assert!(window.try_find("refresh-run-artifacts").is_none());
                    let band = window.find("deployment-progress").bounds();
                    assert!(band.size.width > px(400.));
                    assert!(band.origin.x + band.size.width <= px(width));
                    assert!(band.origin.y + band.size.height <= px(height));
                    for id in [
                        "deployment-spinner",
                        "run-outcome-heading",
                        "live-phase",
                        "deployment-destination",
                        "deployment-elapsed",
                    ] {
                        let bounds = window.find(id).bounds();
                        assert!(bounds.size.width > px(0.), "{id}");
                        assert!(bounds.size.height > px(0.), "{id}");
                        assert!(bounds.origin.x >= band.origin.x, "{id}");
                        assert!(
                            bounds.origin.x + bounds.size.width <= band.origin.x + band.size.width,
                            "{id}"
                        );
                        assert!(
                            bounds.origin.y + bounds.size.height
                                <= band.origin.y + band.size.height,
                            "{id}"
                        );
                    }
                    let phase = window.find("live-phase").bounds();
                    let elapsed = window.find("deployment-elapsed").bounds();
                    assert!(phase.origin.x + phase.size.width <= elapsed.origin.x);
                    let log = window.find("activity-view-log").bounds();
                    assert!(log.origin.y >= band.origin.y + band.size.height);
                    assert!(log.origin.y + log.size.height <= px(height));
                    let live_log = window.find("deployment-live-log").bounds();
                    assert!(live_log.origin.y >= log.origin.y + log.size.height);
                    assert!(live_log.origin.y + live_log.size.height <= px(height));
                    assert!(live_log.origin.x >= band.origin.x);
                    assert!(
                        live_log.origin.x + live_log.size.width <= band.origin.x + band.size.width
                    );
                    let activity = window.find("activity-scroll").bounds();
                    assert_eq!(
                        live_log.origin.y + live_log.size.height,
                        activity.origin.y + activity.size.height
                    );
                    let editor = window.find("deployment-log-editor").bounds();
                    assert!(editor.size.height > px(200.));
                    assert!(editor.origin.x >= live_log.origin.x);
                    assert!(
                        editor.origin.x + editor.size.width
                            <= live_log.origin.x + live_log.size.width
                    );
                    assert_eq!(
                        editor.origin.y + editor.size.height,
                        live_log.origin.y + live_log.size.height
                    );
                    let text = &view.read(cx).runs.read(cx).log_text;
                    assert!(text.contains("Upload step 0:"));
                    assert!(text.contains("Upload step 29:"));
                    assert!(text.contains(&"details ".repeat(100)));
                }
            })
            .unwrap();
        }
    }
}
