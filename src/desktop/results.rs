//! Read existing report artifacts without treating CLI exit zero as a visual pass.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use walkdir::WalkDir;

use super::workspace::{Entry, SuiteSummary};

const MAX_REPORT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_REPORTS: usize = 1000;
const MAX_PREVIEW_IMAGE_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Mismatch,
    Error,
    Unknown,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Passed => "Passed",
            Self::Mismatch => "Mismatch",
            Self::Error => "Error",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Report {
    pub id: String,
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub test_suite: String,
    pub tests: Vec<TestResult>,
}

impl Report {
    pub(crate) fn resolve_names(&mut self, suite: Option<&SuiteSummary>) {
        let names = crate::helpers::scenario_names(
            &self
                .tests
                .iter()
                .map(|test| test.pair.scenario_name())
                .collect::<Vec<_>>(),
        );
        for (test, name) in self.tests.iter_mut().zip(names) {
            test.pair.resolve_name(suite, Some(&name));
        }
    }

    pub(super) fn scenario_counts(&self) -> crate::progress::Counts {
        let mut scenarios = std::collections::BTreeMap::new();
        for test in &self.tests {
            let capture = test.pair.capture_key();
            let key = if let Some(id) = test.pair.scenario_id.as_deref() {
                let viewport = capture
                    .strip_prefix(id)
                    .and_then(|suffix| suffix.split_once("__"))
                    .map_or("", |(viewport, _)| viewport);
                (id, viewport)
            } else {
                (capture.split_once("__").map_or(capture, |(key, _)| key), "")
            };
            let passed = test.outcome() == Outcome::Passed;
            scenarios
                .entry(key)
                .and_modify(|selected| *selected &= passed)
                .or_insert(passed);
        }
        let total = scenarios.len();
        let passed = scenarios.values().filter(|passed| **passed).count();
        crate::progress::Counts {
            total,
            passed,
            failed: total - passed,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct TestResult {
    pub status: String,
    pub pair: Pair,
}

impl TestResult {
    pub fn copy_summary(&self) -> String {
        let mut lines = vec![
            format!("Scenario: {}", self.pair.display.title),
            format!("Status: {}", self.outcome().label()),
        ];
        if !self.pair.display.detail.is_empty() {
            lines.push(format!("Capture: {}", self.pair.display.detail));
        }
        if let Some(url) = &self.pair.display.page_url {
            lines.push(format!("Page: {url}"));
        }
        if let Some(diff) = &self.pair.diff {
            if let Some(percentage) = diff.formatted_mismatch() {
                lines.push(format!("Mismatch: {percentage}"));
            }
            if let Some(pixels) = diff.mismatch_pixels {
                lines.push(format!("Mismatch pixels: {pixels}"));
            }
        }
        if let Some(threshold) = self.pair.mis_match_threshold {
            lines.push(format!("Allowed mismatch: {threshold}%"));
        }
        if let Some(error) = &self.pair.engine_error_msg {
            lines.push(format!("Error: {error}"));
        }
        lines.push(format!("Capture ID: {}", self.pair.capture_key()));
        lines.join("\n")
    }

    pub fn outcome(&self) -> Outcome {
        if self
            .pair
            .engine_error_msg
            .as_ref()
            .is_some_and(|message| !message.is_empty())
        {
            Outcome::Error
        } else {
            match self.status.as_str() {
                "pass" => Outcome::Passed,
                "fail" => Outcome::Mismatch,
                _ => Outcome::Unknown,
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pair {
    #[serde(default)]
    pub label: String,
    pub scenario_id: Option<String>,
    pub scenario_label: Option<String>,
    pub scenario_display_name: Option<String>,
    #[serde(default)]
    pub file_name: String,
    #[serde(skip)]
    pub display: CaptureDisplay,
    pub reference: Option<String>,
    pub test: Option<String>,
    #[serde(default)]
    pub reference_log: Option<crate::test::capture::CaptureLog>,
    #[serde(default)]
    pub test_log: Option<crate::test::capture::CaptureLog>,
    pub diff_image: Option<String>,
    pub engine_error_msg: Option<String>,
    pub reference_url: Option<String>,
    pub url: Option<String>,
    #[serde(default)]
    pub selector: String,
    pub diff: Option<Difference>,
    pub mis_match_threshold: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct CaptureDisplay {
    pub title: String,
    pub detail: String,
    pub viewport: String,
    pub scenario_index: Option<usize>,
    pub page_url: Option<String>,
}

impl Pair {
    pub fn capture_log(&self, reference: bool) -> crate::test::capture::CaptureLog {
        (if reference {
            &self.reference_log
        } else {
            &self.test_log
        })
        .clone()
        .unwrap_or(crate::test::capture::CaptureLog {
            state: crate::diagnostics::journal::ArchiveState::LegacyUnavailable,
            archive: None,
        })
    }

    fn scenario_name(&self) -> crate::helpers::ScenarioName<'_> {
        crate::helpers::ScenarioName::captured(
            self.scenario_id.as_deref().unwrap_or_default(),
            self.scenario_display_name.as_deref(),
            self.scenario_label.as_deref(),
            self.reference_url.as_deref(),
            self.url.as_deref(),
        )
        .with_capture_label(&self.label, self.capture_key())
    }

    pub fn capture_key(&self) -> &str {
        let filename = if self.file_name.is_empty() {
            self.test
                .as_deref()
                .or(self.reference.as_deref())
                .unwrap_or(&self.label)
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&self.label)
        } else {
            &self.file_name
        };
        filename.strip_suffix(".png").unwrap_or(filename)
    }

    pub fn matches(&self, query: &str) -> bool {
        let fields: [&str; 8] = [
            &self.display.title,
            &self.display.detail,
            &self.label,
            &self.file_name,
            self.scenario_id.as_deref().unwrap_or_default(),
            self.url.as_deref().unwrap_or_default(),
            self.reference_url.as_deref().unwrap_or_default(),
            self.engine_error_msg.as_deref().unwrap_or_default(),
        ];
        fields
            .iter()
            .any(|text| text.to_lowercase().contains(query))
            || self.capture_key().to_lowercase().contains(query)
    }

    fn resolve_name(&mut self, suite: Option<&SuiteSummary>, captured_name: Option<&str>) {
        let key = self.capture_key();
        let scenarios = suite
            .map(|suite| suite.scenarios.as_slice())
            .unwrap_or_default();
        let mut matches = scenarios
            .iter()
            .enumerate()
            .filter(|(_, scenario)| {
                if let Some(id) = &self.scenario_id {
                    return scenario.id == *id;
                }
                !scenario.id.is_empty()
                    && key
                        .strip_prefix(&scenario.id)
                        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('_'))
            })
            .collect::<Vec<_>>();
        let longest = matches.iter().map(|(_, scenario)| scenario.id.len()).max();
        matches.retain(|(_, scenario)| Some(scenario.id.len()) == longest);
        let matched = (matches.len() == 1).then(|| matches[0]);
        let id = self
            .scenario_id
            .as_deref()
            .or_else(|| matched.map(|(_, scenario)| scenario.id.as_str()));
        let (viewport, detail) = crate::helpers::capture_details(key, id, &self.selector);
        let generated = crate::helpers::generated_capture_label(&self.label, key);
        let has_metadata = [
            &self.scenario_display_name,
            &self.scenario_label,
            &self.reference_url,
            &self.url,
        ]
        .iter()
        .any(|value| {
            value
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
        });
        let resolved;
        let captured_name = if has_metadata {
            Some(if let Some(name) = captured_name {
                name
            } else {
                resolved = crate::helpers::scenario_names(&[self.scenario_name()]);
                &resolved[0]
            })
        } else {
            None
        };
        let name = captured_name
            .or_else(|| {
                matched.map(|(_, scenario)| {
                    if scenario.label == scenario.id {
                        scenario.url.as_str()
                    } else {
                        scenario.label.as_str()
                    }
                })
            })
            .or_else(|| (!generated).then_some(self.label.as_str()))
            .or(self.url.as_deref())
            .or(self.reference_url.as_deref());
        let title = name
            .filter(|name| !name.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let prefix = key.split_once("__").map_or(key, |(prefix, _)| prefix);
                if generated_id(prefix.split('_').next().unwrap_or(prefix)) {
                    "Unnamed scenario".into()
                } else {
                    humanize(prefix)
                }
            });
        self.display = CaptureDisplay {
            title,
            detail,
            viewport,
            scenario_index: matched.map(|(index, _)| index),
            page_url: self
                .url
                .clone()
                .or_else(|| self.reference_url.clone())
                .or_else(|| matched.map(|(_, scenario)| scenario.url.clone())),
        };
    }
}

fn generated_id(text: &str) -> bool {
    text.len() >= 16 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn humanize(text: &str) -> String {
    let text = text
        .split(['_', '-'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut characters = text.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + characters.as_str())
        .unwrap_or_default()
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Difference {
    pub raw_mis_match_percentage: Option<f64>,
    #[serde(default)]
    pub mis_match_percentage: String,
    pub mismatch_pixels: Option<u64>,
    pub dimension_difference: Option<DimensionDifference>,
    pub alignment: Option<crate::compare::image_compare::DiffAlignment>,
}

impl Difference {
    pub fn formatted_mismatch(&self) -> Option<String> {
        self.raw_mis_match_percentage
            .or_else(|| self.mis_match_percentage.parse::<f64>().ok())
            .filter(|percentage| (0.0..=100.0).contains(percentage))
            .map(|percentage| {
                format!(
                    "{}%",
                    crate::compare::image_compare::format_mismatch_percentage(percentage)
                )
            })
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct DimensionDifference {
    pub width: i64,
    pub height: i64,
}

#[derive(Clone, Debug)]
pub struct ReportEntry {
    pub path: PathBuf,
    pub suite_directory: PathBuf,
    pub run_id: String,
    pub modified: SystemTime,
    pub report: Report,
    pub suite_name: String,
    pub source: Option<Entry>,
}

impl ReportEntry {
    pub fn label(&self) -> String {
        let generated = self
            .run_id
            .strip_prefix("desktop-")
            .is_some_and(generated_id);
        let captured = chrono::NaiveDateTime::parse_from_str(&self.run_id, "%Y%m%d_%H%M%S_%f")
            .or_else(|_| chrono::NaiveDateTime::parse_from_str(&self.run_id, "%Y%m%d_%H%M%S"))
            .ok();
        let run = if let Some(captured) = captured {
            captured
                .and_utc()
                .with_timezone(&chrono::Local)
                .format("%d %b %Y %H:%M:%S")
                .to_string()
        } else if generated {
            chrono::DateTime::<chrono::Local>::from(self.modified)
                .format("%d %b %Y %H:%M:%S")
                .to_string()
        } else {
            self.run_id.clone()
        };
        format!("{} / {run}", self.suite_name)
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let mut passed = 0;
        let mut mismatched = 0;
        let mut errors = 0;
        for test in &self.report.tests {
            match test.outcome() {
                Outcome::Passed => passed += 1,
                Outcome::Mismatch => mismatched += 1,
                _ => errors += 1,
            }
        }
        (passed, mismatched, errors)
    }

    pub fn artifact(&self, output_root: &Path, relative: &str) -> Result<PathBuf> {
        self.artifacts().artifact(output_root, relative)
    }

    pub fn image(&self, output_root: &Path, relative: &str) -> Result<ImageInfo> {
        self.artifacts().image(output_root, relative)
    }

    pub fn html_report(&self, output_root: &Path) -> Result<PathBuf> {
        self.artifact(output_root, "index.html")
    }

    pub(crate) fn artifacts(&self) -> ReportArtifacts {
        ReportArtifacts {
            suite_directory: self.suite_directory.clone(),
        }
    }
}

pub(crate) struct ReportArtifacts {
    suite_directory: PathBuf,
}

impl ReportArtifacts {
    fn artifact(&self, output_root: &Path, relative: &str) -> Result<PathBuf> {
        let relative = relative.replace('\\', "/");
        ensure!(
            !relative.is_empty() && !relative.contains(':') && !relative.starts_with('/'),
            "Report artifact must be a relative file path"
        );
        let root = output_root.canonicalize()?;
        let path = self
            .suite_directory
            .join("html_report")
            .join(relative)
            .canonicalize()
            .context("Report artifact is missing")?;
        ensure!(
            path.starts_with(&root) && path.is_file(),
            "Report artifact escapes the output directory"
        );
        Ok(path)
    }

    fn image_path(&self, output_root: &Path, relative: &str) -> Result<PathBuf> {
        let path = self.artifact(output_root, relative)?;
        ensure!(
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("png")),
            "Only PNG report images are supported"
        );
        Ok(path)
    }

    pub(crate) fn image(&self, output_root: &Path, relative: &str) -> Result<ImageInfo> {
        let path = self.image_path(output_root, relative)?;
        ensure!(
            fs::metadata(&path)?.len() <= MAX_PREVIEW_IMAGE_BYTES,
            "Image file exceeds the preview size limit"
        );
        let (width, height) = crate::helpers::png::read_bounded_png_dimensions(&path)?;
        Ok(ImageInfo {
            path,
            width,
            height,
        })
    }

    #[cfg(any(feature = "gui", test))]
    pub(crate) fn read_image(
        &self,
        output_root: &Path,
        relative: &str,
    ) -> Result<(ImageInfo, Vec<u8>)> {
        let path = self.image_path(output_root, relative)?;
        let file = fs::File::open(&path)?;
        ensure!(
            file.metadata()?.len() <= MAX_PREVIEW_IMAGE_BYTES,
            "Image file exceeds the preview size limit"
        );
        let mut bytes = Vec::new();
        file.take(MAX_PREVIEW_IMAGE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_PREVIEW_IMAGE_BYTES,
            "Image file exceeds the preview size limit"
        );
        let (width, height) =
            crate::helpers::png::read_bounded_png_dimensions_from_reader(bytes.as_slice(), &path)?;
        Ok((
            ImageInfo {
                path,
                width,
                height,
            },
            bytes,
        ))
    }
}

#[derive(Clone, Debug)]
pub struct ImageInfo {
    pub path: PathBuf,
    pub width: usize,
    pub height: usize,
}

#[derive(Clone, Debug)]
pub struct SavedRun {
    pub run_id: String,
    pub modified: SystemTime,
    pub has_report: bool,
    pub default_candidate: bool,
    pub counts: Option<crate::progress::Counts>,
    /// Scenarios this run captured; `None` when its metadata is missing or unreadable.
    pub scenario_ids: Option<std::collections::BTreeSet<String>>,
}

#[derive(Clone, Debug, Default)]
pub struct SuiteArtifacts {
    pub reference_count: usize,
    pub runs: Vec<SavedRun>,
}

impl SuiteArtifacts {
    pub fn latest(&self) -> Option<&SavedRun> {
        self.runs.iter().find(|run| run.default_candidate)
    }

    pub fn load(output_root: &Path, suite_id: &str) -> Result<Self> {
        let mut components = Path::new(suite_id).components();
        ensure!(
            matches!(components.next(), Some(std::path::Component::Normal(_)))
                && components.next().is_none(),
            "Invalid suite output ID"
        );
        if !output_root.try_exists()? {
            return Ok(Self::default());
        }
        let root = output_root.canonicalize()?;
        let suite = root.join(suite_id);
        if !artifact_directory(&suite, &root)? {
            return Ok(Self::default());
        }
        let mut artifacts = Self::default();
        let references = suite.join("bitmaps_reference");
        if artifact_directory(&references, &root)? {
            artifacts.reference_count = capture_inventory(&references, true)?.0;
        }
        let tests = suite.join("bitmaps_test");
        if !artifact_directory(&tests, &root)? {
            return Ok(artifacts);
        }
        let _lease = crate::run_history::ArtifactLease::read(&suite)?;
        let tracked = crate::run_history::is_tracked(&suite)?
            .then(|| crate::run_history::capture_runs(&tests))
            .transpose()?;
        for entry in fs::read_dir(&tests)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() || !artifact_directory(&entry.path(), &root)? {
                continue;
            }
            let run_id = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow!("Capture run name must be UTF-8"))?;
            let record = tracked
                .as_ref()
                .and_then(|runs| runs.iter().find(|run| run.id == run_id));
            if tracked.is_some()
                && !record.is_some_and(|run| run.state == crate::run_history::RunState::Completed)
            {
                continue;
            }
            let (captures, mut modified) = capture_inventory(&entry.path(), false)?;
            let report_path = entry.path().join("report.json");
            let counts = read_report(&root, &report_path, modified)
                .ok()
                .filter(|report| report.report.id == suite_id && !report.report.tests.is_empty())
                .filter(|_| {
                    crate::compare::report_gen::report_has_scope(&report_path, true)
                        .unwrap_or(false)
                })
                .map(|report| report.report.scenario_counts());
            let has_report = counts.is_some();
            if captures == 0 && has_report {
                modified = fs::metadata(&report_path)?.modified()?;
            }
            if let Some(record) = record {
                modified = SystemTime::UNIX_EPOCH
                    .checked_add(std::time::Duration::from_millis(
                        record.completed_at.unwrap_or(record.started_at),
                    ))
                    .context("Invalid run completion timestamp")?;
            }
            if captures > 0 || has_report {
                artifacts.runs.push(SavedRun {
                    run_id,
                    modified,
                    has_report,
                    default_candidate: record.is_none_or(|run| run.is_default_candidate()),
                    counts,
                    scenario_ids: crate::compare::report_gen::run_scenario_ids(&entry.path())
                        .ok()
                        .flatten(),
                });
            }
        }
        artifacts.runs.sort_by(|left, right| {
            right
                .modified
                .cmp(&left.modified)
                .then_with(|| right.run_id.cmp(&left.run_id))
        });
        artifacts.runs.truncate(MAX_REPORTS);
        Ok(artifacts)
    }
}

fn artifact_directory(path: &Path, root: &Path) -> Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && path.canonicalize()?.starts_with(root),
        "Artifact directory is not a real directory inside the output folder: {}",
        super::workspace::display_path(path)
    );
    Ok(true)
}

fn capture_inventory(path: &Path, successful_only: bool) -> Result<(usize, SystemTime)> {
    let mut count = 0;
    let mut modified = SystemTime::UNIX_EPOCH;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".png") || name.ends_with("_diff.png") {
            continue;
        }
        if successful_only
            && (crate::test::capture::read_error_marker(&entry.path()).is_some()
                || crate::helpers::png::read_bounded_png_dimensions(&entry.path()).is_err())
        {
            continue;
        }
        count += 1;
        modified = modified.max(entry.metadata()?.modified()?);
    }
    Ok((count, modified))
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub reports: Vec<ReportEntry>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy)]
pub enum ReportSelection<'a> {
    All,
    Latest,
    Run(&'a str),
    Exact(&'a [(String, String)]),
}

impl ReportSelection<'_> {
    fn includes(self, path: &Path) -> bool {
        let run = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str());
        let suite = path
            .ancestors()
            .nth(3)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str());
        match self {
            Self::All | Self::Latest => true,
            Self::Run(requested) => run == Some(requested),
            Self::Exact(targets) => targets.iter().any(|(suite_id, run_id)| {
                run == Some(run_id.as_str())
                    && suite.is_some_and(|suite| suite.eq_ignore_ascii_case(suite_id))
            }),
        }
    }
}

impl Catalog {
    pub fn resolve_names(&mut self, suites: &[SuiteSummary]) {
        for report in &mut self.reports {
            let candidates = suites
                .iter()
                .filter(|suite| {
                    suite.error.is_none() && suite.output_id.eq_ignore_ascii_case(&report.report.id)
                })
                .collect::<Vec<_>>();
            let suite = (candidates.len() == 1).then(|| candidates[0]);
            report.suite_name = suite
                .map(|suite| suite.label().to_owned())
                .unwrap_or_else(|| {
                    if let Some(name) = report
                        .report
                        .display_name
                        .as_ref()
                        .filter(|name| !name.trim().is_empty())
                    {
                        return name.clone();
                    }
                    let name = if report.report.test_suite.is_empty() {
                        &report.report.id
                    } else {
                        &report.report.test_suite
                    };
                    if generated_id(name) || uuid::Uuid::parse_str(name).is_ok() {
                        "Unmatched suite".into()
                    } else {
                        name.clone()
                    }
                });
            report.source = suite.map(|suite| suite.entry.clone());
            report.report.resolve_names(suite);
        }
    }

    pub fn load(output_root: &Path) -> Result<Self> {
        Self::load_selected(output_root, ReportSelection::All)
    }

    pub fn load_selected(output_root: &Path, selection: ReportSelection<'_>) -> Result<Self> {
        Self::load_selected_inner(output_root, selection, true)
    }

    pub(crate) fn load_existing_selected(
        output_root: &Path,
        selection: ReportSelection<'_>,
    ) -> Result<Self> {
        Self::load_selected_inner(output_root, selection, false)
    }

    fn load_selected_inner(
        output_root: &Path,
        selection: ReportSelection<'_>,
        compare_missing: bool,
    ) -> Result<Self> {
        if !output_root.try_exists()? {
            return Ok(Self::default());
        }
        let root = output_root.canonicalize()?;
        ensure!(root.is_dir(), "Output path is not a directory");
        let mut catalog = Self::default();
        let mut latest_tracked = std::collections::HashMap::new();
        let mut artifact_leases = Vec::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let suite = entry.path();
            if !entry.file_type()?.is_dir() || !suite.join("bitmaps_test").is_dir() {
                continue;
            }
            let prepared = (|| -> Result<()> {
                artifact_leases.push(crate::run_history::ArtifactLease::read(&suite)?);
                if !crate::run_history::is_tracked(&suite)? {
                    return Ok(());
                }
                let records = crate::run_history::capture_runs(&suite.join("bitmaps_test"))?;
                let selected = match selection {
                    ReportSelection::Latest => {
                        records.iter().find(|run| run.is_default_candidate())
                    }
                    ReportSelection::Run(id) => records.iter().find(|run| run.id == id),
                    ReportSelection::Exact(targets) => records.iter().find(|run| {
                        targets.iter().any(|(id, run_id)| {
                            suite.file_name().and_then(|name| name.to_str()) == Some(id.as_str())
                                && &run.id == run_id
                        })
                    }),
                    ReportSelection::All => None,
                }
                .filter(|run| run.state == crate::run_history::RunState::Completed);
                latest_tracked.insert(suite.clone(), selected.map(|run| run.id.clone()));
                if compare_missing && let Some(run) = selected {
                    let ensure_report = if matches!(selection, ReportSelection::Latest) {
                        crate::compare::report_gen::ensure_complete_capture_report
                    } else {
                        crate::compare::report_gen::ensure_capture_report
                    };
                    ensure_report(
                        &suite,
                        suite
                            .file_name()
                            .and_then(|name| name.to_str())
                            .context("Invalid suite output ID")?,
                        &run.id,
                    )?;
                }
                Ok(())
            })();
            if let Err(error) = prepared {
                latest_tracked.insert(suite.clone(), None);
                catalog.warnings.push(format!(
                    "{}: {error:#}",
                    super::workspace::display_path(&suite)
                ));
            }
        }
        let mut paths = Vec::new();
        for entry in WalkDir::new(&root).max_depth(5).follow_links(false) {
            match entry {
                Ok(entry)
                    if entry.file_type().is_file()
                        && entry.file_name() == "report.json"
                        && selection.includes(entry.path()) =>
                {
                    if matches!(selection, ReportSelection::Latest)
                        && let Some(selected) = entry
                            .path()
                            .ancestors()
                            .nth(3)
                            .and_then(|suite| latest_tracked.get(suite))
                        && selected.as_deref()
                            != entry
                                .path()
                                .parent()
                                .and_then(Path::file_name)
                                .and_then(|name| name.to_str())
                    {
                        continue;
                    }
                    paths.push((
                        entry
                            .metadata()?
                            .modified()
                            .unwrap_or(SystemTime::UNIX_EPOCH),
                        entry.into_path(),
                    ));
                }
                Err(error) => catalog.warnings.push(error.to_string()),
                _ => {}
            }
        }
        paths.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
        let mut loaded_suites = std::collections::BTreeSet::new();
        let mut remaining = MAX_REPORTS;
        for (modified, path) in paths {
            if matches!(selection, ReportSelection::Latest)
                && path
                    .ancestors()
                    .nth(3)
                    .is_some_and(|suite| loaded_suites.contains(suite))
            {
                continue;
            }
            if remaining == 0 {
                catalog
                    .warnings
                    .push(format!("Showing the newest {MAX_REPORTS} reports"));
                break;
            }
            remaining -= 1;
            match read_report(&root, &path, modified) {
                Ok(report) => {
                    loaded_suites.insert(report.suite_directory.clone());
                    catalog.reports.push(report);
                }
                Err(error) => catalog.warnings.push(format!(
                    "{}: {error:#}",
                    super::workspace::display_path(&path)
                )),
            }
        }
        catalog.resolve_names(&[]);
        Ok(catalog)
    }
}

fn read_report(root: &Path, path: &Path, modified: SystemTime) -> Result<ReportEntry> {
    let canonical = path.canonicalize()?;
    ensure!(
        canonical.starts_with(root),
        "Report escapes the output directory"
    );
    let run_directory = path
        .parent()
        .ok_or_else(|| anyhow!("Missing report run directory"))?;
    let bitmaps = run_directory
        .parent()
        .ok_or_else(|| anyhow!("Missing capture directory"))?;
    ensure!(
        bitmaps
            .file_name()
            .is_some_and(|name| name == "bitmaps_test"),
        "Unexpected report directory layout"
    );
    let suite_directory = bitmaps
        .parent()
        .ok_or_else(|| anyhow!("Missing suite output directory"))?
        .to_path_buf();
    ensure!(
        suite_directory.parent() == Some(root),
        "Unexpected suite output directory"
    );
    let mut source = String::new();
    fs::File::open(&canonical)?
        .take(MAX_REPORT_BYTES + 1)
        .read_to_string(&mut source)?;
    ensure!(
        source.len() as u64 <= MAX_REPORT_BYTES,
        "Report exceeds the 16 MiB limit"
    );
    let report: Report = serde_json::from_str(&source).context("Invalid comparison report")?;
    ensure!(
        !report.id.trim().is_empty(),
        "Report is missing its suite ID"
    );
    ensure!(
        suite_directory
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|suite| suite.eq_ignore_ascii_case(&report.id)),
        "Report suite ID does not match its output directory"
    );
    let run_id = run_directory
        .file_name()
        .ok_or_else(|| anyhow!("Missing run ID"))?
        .to_string_lossy()
        .into_owned();
    Ok(ReportEntry {
        path: canonical,
        suite_directory,
        run_id,
        modified,
        report,
        suite_name: String::new(),
        source: None,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn mismatch_display_and_copy_prefer_raw_precision_and_exact_counts() {
        for (percentage, expected, pixels) in [
            (0.0, "0.00%", 0),
            (1.2345, "1.23%", 1),
            (0.000017922688690066528, "0.00002%", 1),
            (f64::from_bits(1), "5e-324%", 1),
        ] {
            let test: super::TestResult = serde_json::from_value(serde_json::json!({
                "status": "fail", "pair": {"diff": {
                    "rawMisMatchPercentage": percentage,
                    "misMatchPercentage": "0.00",
                    "mismatchPixels": pixels
                }}
            }))
            .unwrap();
            let diff = test.pair.diff.as_ref().unwrap();
            assert_eq!(diff.formatted_mismatch().as_deref(), Some(expected));
            assert_eq!(diff.mismatch_pixels, Some(pixels));
            let summary = test.copy_summary();
            assert!(summary.contains(&format!("Mismatch: {expected}")));
            assert!(summary.contains(&format!("Mismatch pixels: {pixels}")));
        }
        for (value, expected) in [
            (serde_json::json!({}), None),
            (
                serde_json::json!({"misMatchPercentage": "0.00001"}),
                Some("0.00001%"),
            ),
            (
                serde_json::json!({"misMatchPercentage": "4.2"}),
                Some("4.20%"),
            ),
            (serde_json::json!({"misMatchPercentage": "NaN"}), None),
        ] {
            let diff: super::Difference = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(diff.formatted_mismatch().as_deref(), expected);
            assert!(diff.mismatch_pixels.is_none());
            let test: super::TestResult = serde_json::from_value(serde_json::json!({
                "status": "fail", "pair": {"diff": value}
            }))
            .unwrap();
            assert!(!test.copy_summary().contains("Mismatch pixels:"));
        }
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("1"),
        ] {
            assert!(
                serde_json::from_value::<super::Difference>(serde_json::json!({
                    "mismatchPixels": invalid
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn capture_log_view_groups_by_execution_viewport_attempt() {
        use crate::diagnostics::{journal::*, record::*, runtime::ArchiveReference};
        use crate::test::capture::CaptureLog;
        let root = tempfile::tempdir().unwrap();
        let mut sources = Vec::new();
        let mut combinations = Vec::new();
        for (width, height) in [(1920, 1080), (375, 667)] {
            for attempt in [1, 2] {
                let metadata = OperationMetadata::new(OperationKind::Capture, None);
                let execution = ExecutionIdentity {
                    execution_id: ExecutionId::new(),
                    suite_id: SafeIdentity::fingerprint("suite"),
                    scenario_id: SafeIdentity::fingerprint("page"),
                    viewport: ViewportIdentity {
                        name: SafeIdentity::fingerprint(format!("{width}")),
                        width,
                        height,
                    },
                    capture_role: CaptureRole::Test,
                    attempt,
                };
                let mut writer =
                    JournalWriter::create(root.path(), metadata.clone(), JournalOptions::default())
                        .unwrap();
                let mut record = DiagnosticRecordV1::new(
                    metadata.operation_id.clone(),
                    OperationKind::Capture,
                    Stage::QueueSetup,
                    DiagnosticEvent::Started,
                );
                record.execution = Some(execution.clone());
                writer.write(&record).unwrap();
                writer.finalize(Outcome::Success).unwrap();
                let archive = ArchiveReference {
                    operation_id: metadata.operation_id,
                    execution_id: Some(execution.execution_id.clone()),
                    state: ArchiveState::Complete,
                    missing_records: Some(0),
                };
                for role in [CaptureRole::Reference, CaptureRole::Test] {
                    let source = CaptureLog {
                        state: ArchiveState::Complete,
                        archive: Some(archive.clone()),
                    };
                    let page = crate::desktop::logs::load_page(
                        root.path(),
                        vec![source.clone()],
                        &Default::default(),
                    );
                    let loaded = page
                        .records
                        .iter()
                        .find_map(|record| record.execution.as_ref())
                        .unwrap();
                    assert_eq!((loaded.viewport.width, loaded.attempt), (width, attempt));
                    combinations.push((width, attempt, role));
                    sources.push(source);
                }
            }
        }
        assert_eq!(combinations.len(), 8);
        let page = crate::desktop::logs::load_page(root.path(), sources, &Default::default());
        assert_eq!(
            page.records
                .iter()
                .filter(|record| record.event_name == DiagnosticEvent::Started)
                .count(),
            4
        );
    }

    #[test]
    fn saved_status_counts_preserve_scenario_ids_and_group_capture_steps() {
        let mut tests = Vec::new();
        for scenario in ["home__cart", "home__receipt"] {
            for viewport in ["phone", "desktop"] {
                for capture in ["FINAL", "$step"] {
                    tests.push(serde_json::json!({
                        "status": if viewport == "phone" && capture == "FINAL" { "fail" } else { "pass" },
                        "pair": {
                            "scenarioId": scenario,
                            "fileName": format!("{scenario}_{viewport}__{capture}.png")
                        }
                    }));
                }
            }
        }
        let report: super::Report = serde_json::from_value(serde_json::json!({
            "id": "shop", "tests": tests
        }))
        .unwrap();
        let counts = report.scenario_counts();
        assert_eq!(counts.total, 4);
        assert_eq!(counts.failed, 2);
        assert_eq!(counts.passed, 2);
    }

    #[test]
    fn difference_preserves_signed_offsets_and_allows_legacy_metadata() {
        let difference: super::Difference = serde_json::from_value(serde_json::json!({
            "rawMisMatchPercentage": 4.2,
            "misMatchPercentage": "4.20",
            "dimensionDifference": {"width": -20, "height": 40}
        }))
        .unwrap();
        let dimensions = difference.dimension_difference.unwrap();
        assert_eq!((dimensions.width, dimensions.height), (-20, 40));
        let legacy: super::Difference = serde_json::from_value(serde_json::json!({
            "rawMisMatchPercentage": 0.0
        }))
        .unwrap();
        assert!(legacy.dimension_difference.is_none());
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn preview_reads_validate_the_loaded_bytes_and_reject_oversized_files() {
        let directory = tempfile::tempdir().unwrap();
        let suite = directory.path().join("shop");
        let html = suite.join("html_report");
        fs::create_dir_all(&html).unwrap();
        let path = html.join("preview.png");
        let artifacts = ReportArtifacts {
            suite_directory: suite,
        };
        let bytes = lodepng::encode32(&[50_u8; 4 * 2 * 3], 2, 3).unwrap();
        fs::write(&path, &bytes).unwrap();
        let (image, loaded) = artifacts
            .read_image(directory.path(), "preview.png")
            .unwrap();
        assert_eq!((image.width, image.height), (2, 3));
        assert_eq!(loaded, bytes);
        let mut oversized = bytes;
        oversized[16..20].copy_from_slice(&100_001_u32.to_be_bytes());
        fs::write(&path, oversized).unwrap();
        assert!(
            artifacts
                .read_image(directory.path(), "preview.png")
                .unwrap_err()
                .to_string()
                .contains("pixel limit")
        );
        fs::write(&path, b"invalid png").unwrap();
        assert!(
            artifacts
                .read_image(directory.path(), "preview.png")
                .is_err()
        );
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_PREVIEW_IMAGE_BYTES + 1)
            .unwrap();
        assert!(
            artifacts
                .read_image(directory.path(), "preview.png")
                .unwrap_err()
                .to_string()
                .contains("preview size limit")
        );
    }

    fn suite() -> SuiteSummary {
        use super::super::{document::DocumentKind, workspace::ScenarioSummary};
        SuiteSummary {
            entry: Entry {
                path: "visual_tests/checkout.tests.yaml".into(),
                kind: DocumentKind::Suite,
                editable: true,
            },
            name: "checkout".into(),
            display_name: None,
            output_id: "shop".into(),
            error: None,
            scenarios: vec![
                ScenarioSummary {
                    id: "8ac900fea19642cc0000".into(),
                    label: "Payment confirmation".into(),
                    url: "https://example.com/receipt".into(),
                },
                ScenarioSummary {
                    id: "checkout".into(),
                    label: "Order summary".into(),
                    url: "/order".into(),
                },
                ScenarioSummary {
                    id: "checkout_extra".into(),
                    label: "Extra details".into(),
                    url: "/extras".into(),
                },
            ],
        }
    }

    #[test]
    fn result_suite_display_names_do_not_change_artifact_identity() {
        let directory = tempfile::tempdir().unwrap();
        let run = directory.path().join("shop/bitmaps_test/run");
        fs::create_dir_all(&run).unwrap();
        fs::write(
            run.join("report.json"),
            br#"{"id":"shop","displayName":"Recorded name","tests":[]}"#,
        )
        .unwrap();
        let mut catalog = Catalog::load(directory.path()).unwrap();
        catalog.resolve_names(&[]);
        assert_eq!(catalog.reports[0].suite_name, "Recorded name");
        let mut suite = suite();
        suite.display_name = Some("Current name".into());
        catalog.resolve_names(&[suite]);
        assert_eq!(catalog.reports[0].suite_name, "Current name");
        assert_eq!(catalog.reports[0].report.id, "shop");
        assert_eq!(catalog.reports[0].run_id, "run");
    }

    #[test]
    fn artifact_inventory_ignores_empty_folders_diffs_and_failed_baselines() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert_eq!(
            SuiteArtifacts::load(&root.join("missing"), "shop")
                .unwrap()
                .reference_count,
            0
        );
        let references = root.join("shop/bitmaps_reference");
        let run = root.join("shop/bitmaps_test/captured-run");
        fs::create_dir_all(&references).unwrap();
        fs::create_dir_all(&run).unwrap();
        assert!(SuiteArtifacts::load(root, "shop").unwrap().runs.is_empty());
        let png = lodepng::encode32(&[255_u8; 4], 1, 1).unwrap();
        fs::write(references.join("home_diff.png"), &png).unwrap();
        fs::write(references.join("failed.png"), &png).unwrap();
        fs::write(
            references.join("failed.png.error.json"),
            r#"{"error":true,"message":"capture failed"}"#,
        )
        .unwrap();
        fs::write(references.join("invalid.png"), "not a PNG").unwrap();
        fs::write(run.join("home_diff.png"), &png).unwrap();
        let artifacts = SuiteArtifacts::load(root, "shop").unwrap();
        assert_eq!(artifacts.reference_count, 0);
        assert!(artifacts.runs.is_empty());
        fs::write(references.join("home.png"), &png).unwrap();
        fs::write(run.join("home.png"), &png).unwrap();
        let artifacts = SuiteArtifacts::load(root, "shop").unwrap();
        assert_eq!(artifacts.reference_count, 1);
        assert_eq!(artifacts.runs.len(), 1);
        assert_eq!(artifacts.runs[0].run_id, "captured-run");
        assert!(!artifacts.runs[0].has_report);
        assert_eq!(
            SuiteArtifacts::load(root, "different-output")
                .unwrap()
                .reference_count,
            0
        );
        assert!(SuiteArtifacts::load(root, "../shop").is_err());
    }

    #[test]
    fn artifact_inventory_selects_latest_capture_not_lexically_largest_run_id() {
        let directory = tempfile::tempdir().unwrap();
        for (name, seconds) in [("zz-older-run", 10), ("aa-newer-run", 20)] {
            let run = directory.path().join("shop/bitmaps_test").join(name);
            fs::create_dir_all(&run).unwrap();
            let png = run.join("home.png");
            fs::write(&png, lodepng::encode32(&[255_u8; 4], 1, 1).unwrap()).unwrap();
            fs::File::options()
                .write(true)
                .open(png)
                .unwrap()
                .set_times(
                    fs::FileTimes::new().set_modified(
                        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
                    ),
                )
                .unwrap();
        }
        let artifacts = SuiteArtifacts::load(directory.path(), "shop").unwrap();
        assert_eq!(artifacts.runs[0].run_id, "aa-newer-run");
    }

    #[test]
    fn artifact_inventory_detects_existing_reports_and_requires_matching_suite_identity() {
        let directory = tempfile::tempdir().unwrap();
        let run = directory.path().join("shop/bitmaps_test/existing-run");
        fs::create_dir_all(&run).unwrap();
        let png = lodepng::encode32(&[255_u8; 4], 1, 1).unwrap();
        fs::write(run.join("home.png"), png).unwrap();
        for (id, expected) in [("shop", true), ("other", false)] {
            fs::write(run.join("report.json"), serde_json::to_vec(&json!({"id": id, "tests": [
                {"status":"pass","pair":{"label":"Home","test":"../bitmaps_test/existing-run/home.png"}}
            ]})).unwrap()).unwrap();
            let artifacts = SuiteArtifacts::load(directory.path(), "shop").unwrap();
            assert_eq!(artifacts.runs[0].has_report, expected);
        }
        fs::write(run.join("report.json"), "invalid json").unwrap();
        assert!(!SuiteArtifacts::load(directory.path(), "shop").unwrap().runs[0].has_report);
    }

    #[test]
    fn result_names_prefer_captured_labels_without_changing_capture_keys() {
        let mut pair: Pair = serde_json::from_value(json!({
            "label": "8ac900fea19642cc0000 desktop FINAL",
            "fileName": "8ac900fea19642cc0000_desktop__FINAL.png",
            "scenarioId": "8ac900fea19642cc0000", "scenarioLabel": "Name at capture time"
        }))
        .unwrap();
        pair.resolve_name(Some(&suite()), None);
        assert_eq!(pair.display.title, "Name at capture time");
        assert_eq!(pair.display.detail, "Desktop / Full page");
        assert_eq!(pair.display.scenario_index, Some(0));
        assert_eq!(pair.capture_key(), "8ac900fea19642cc0000_desktop__FINAL");
        assert!(pair.matches("name at capture"));
        assert!(pair.matches("8ac900"));
        pair.resolve_name(None, None);
        assert_eq!(pair.display.title, "Name at capture time");
        assert!(pair.display.scenario_index.is_none());
    }

    #[test]
    fn legacy_names_match_whole_ids_and_keep_capture_context_separate() {
        let mut pair: Pair = serde_json::from_value(json!({
            "label": "8ac900fea19642cc0000 phone $after-login", "test": "../bitmaps_test/run/8ac900fea19642cc0000_phone__$after-login.png"
        })).unwrap();
        pair.resolve_name(Some(&suite()), None);
        assert_eq!(pair.display.title, "Payment confirmation");
        assert_eq!(pair.display.detail, "Phone / Saved: after-login");
        pair.file_name = "checkout_extra__VIEWPORT.png".into();
        pair.resolve_name(Some(&suite()), None);
        assert_eq!(pair.display.title, "Extra details");
        assert_eq!(pair.display.scenario_index, Some(2));
        pair.file_name = "checkouts__FINAL.png".into();
        pair.resolve_name(Some(&suite()), None);
        assert!(pair.display.scenario_index.is_none());
    }

    #[test]
    fn unknown_generated_names_use_urls_and_ambiguous_suites_do_not_guess() {
        let mut pair: Pair = serde_json::from_value(json!({"label": "8ac900fea19642cc0000 FINAL", "fileName": "8ac900fea19642cc0000__FINAL.png", "url": "https://example.com/receipt"})).unwrap();
        pair.resolve_name(None, None);
        assert_eq!(pair.display.title, "Receipt");
        pair.url = None;
        pair.resolve_name(None, None);
        assert_eq!(pair.display.title, "Unnamed scenario");
        let directory = tempfile::tempdir().unwrap();
        fixture(directory.path(), "desktop-0123456789abcdef0123456789abcdef");
        let mut catalog = Catalog::load(directory.path()).unwrap();
        catalog.resolve_names(&[suite()]);
        assert!(catalog.reports[0].label().starts_with("checkout / "));
        assert!(!catalog.reports[0].label().contains("desktop-"));
        assert!(catalog.reports[0].source.is_some());
        catalog.resolve_names(&[suite(), suite()]);
        assert!(catalog.reports[0].source.is_none());
        catalog.reports[0].report.id = "0123456789abcdef".into();
        catalog.resolve_names(&[]);
        assert_eq!(catalog.reports[0].suite_name, "Unmatched suite");
    }

    fn fixture(root: &Path, run: &str) -> PathBuf {
        let run_directory = root.join("shop/bitmaps_test").join(run);
        fs::create_dir_all(&run_directory).unwrap();
        fs::create_dir_all(root.join("shop/html_report")).unwrap();
        fs::write(root.join("shop/html_report/index.html"), "report").unwrap();
        let report = json!({"id": "shop", "tests": [
            {"status": "pass", "pair": {"label": "home desktop", "test": format!("../bitmaps_test/{run}/home.png")}},
            {"status": "fail", "pair": {"label": "cart", "diff": {"rawMisMatchPercentage": 3.5}}},
            {"status": "fail", "pair": {"label": "login", "engineErrorMsg": "Missing element #submit"}},
            {"status": "future-status", "pair": {"label": "unknown"}}
        ]});
        fs::write(
            run_directory.join("report.json"),
            serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
        run_directory
    }

    #[test]
    fn report_counts_keep_visual_and_engine_failures_distinct() {
        let directory = tempfile::tempdir().unwrap();
        fixture(directory.path(), "run-1");
        let catalog = Catalog::load(directory.path()).unwrap();
        assert!(catalog.warnings.is_empty());
        let report = &catalog.reports[0];
        assert_eq!(report.run_id, "run-1");
        assert_eq!(report.counts(), (1, 1, 2));
        assert_eq!(report.report.tests[2].outcome(), Outcome::Error);
        assert_eq!(report.report.tests[3].outcome(), Outcome::Unknown);
        assert!(report.html_report(directory.path()).is_ok());
    }

    #[test]
    fn completed_run_results_ignore_partial_and_interrupted_defaults() {
        use crate::run_history::{RunLease, RunState};
        let directory = tempfile::tempdir().unwrap();
        let suite = directory.path().join("shop");
        for (id, full) in [("full", true), ("partial", false)] {
            let mut run = RunLease::begin(&suite, id, full).unwrap();
            fixture(directory.path(), id);
            run.finish(RunState::Completed, true).unwrap();
        }
        let active = RunLease::begin(&suite, "active", true).unwrap();
        fixture(directory.path(), "active");
        let catalog = Catalog::load_selected(directory.path(), ReportSelection::Latest).unwrap();
        assert!(catalog.warnings.is_empty(), "{:?}", catalog.warnings);
        assert_eq!(catalog.reports.len(), 1);
        assert_eq!(catalog.reports[0].run_id, "full");
        let artifacts = SuiteArtifacts::load(directory.path(), "shop").unwrap();
        assert_eq!(artifacts.latest().unwrap().run_id, "full");
        assert!(
            artifacts
                .runs
                .iter()
                .any(|run| run.run_id == "partial" && !run.default_candidate)
        );
        drop(active);
        let explicit =
            Catalog::load_selected(directory.path(), ReportSelection::Run("partial")).unwrap();
        assert_eq!(explicit.reports[0].run_id, "partial");
    }

    #[test]
    fn completed_run_results_generate_skipped_comparisons() {
        use crate::run_history::{RunLease, RunState};
        let directory = tempfile::tempdir().unwrap();
        let suite = directory.path().join("shop");
        let mut run = RunLease::begin(&suite, "full", true).unwrap();
        image::GrayImage::from_pixel(2, 2, image::Luma([80]))
            .save(suite.join("bitmaps_test/full/home.png"))
            .unwrap();
        run.finish(RunState::Completed, false).unwrap();
        drop(run);
        let background =
            Catalog::load_existing_selected(directory.path(), ReportSelection::Latest).unwrap();
        assert!(background.reports.is_empty());
        assert!(!suite.join("bitmaps_test/full/report.json").exists());
        let catalog = Catalog::load_selected(directory.path(), ReportSelection::Latest).unwrap();
        assert!(catalog.warnings.is_empty(), "{:?}", catalog.warnings);
        assert_eq!(catalog.reports[0].run_id, "full");
        assert!(suite.join("bitmaps_test/full/report.json").is_file());
    }

    #[test]
    fn completed_run_results_rebuild_scoped_reports_for_default_review() {
        use crate::run_history::{RunLease, RunState};
        let directory = tempfile::tempdir().unwrap();
        let suite = directory.path().join("shop");
        let mut run = RunLease::begin(&suite, "full", true).unwrap();
        for image in ["home.png", "cart.png"] {
            image::GrayImage::from_pixel(2, 2, image::Luma([80]))
                .save(suite.join("bitmaps_test/full").join(image))
                .unwrap();
        }
        run.finish(RunState::Completed, false).unwrap();
        drop(run);
        crate::compare::report_gen::generate_comparison_report(&suite, "shop", "full", 0.1, 1)
            .unwrap();
        let path = suite.join("bitmaps_test/full/report.json");
        let mut report: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        report["tests"].as_array_mut().unwrap().truncate(1);
        report["captureInventoryComplete"] = json!(false);
        fs::write(&path, serde_json::to_vec(&report).unwrap()).unwrap();
        assert!(
            !SuiteArtifacts::load(directory.path(), "shop")
                .unwrap()
                .latest()
                .unwrap()
                .has_report
        );
        let explicit =
            Catalog::load_selected(directory.path(), ReportSelection::Run("full")).unwrap();
        assert_eq!(explicit.reports[0].report.tests.len(), 1);
        let default = Catalog::load_selected(directory.path(), ReportSelection::Latest).unwrap();
        assert!(default.warnings.is_empty(), "{:?}", default.warnings);
        assert_eq!(default.reports[0].report.tests.len(), 2);
        assert!(
            SuiteArtifacts::load(directory.path(), "shop")
                .unwrap()
                .latest()
                .unwrap()
                .has_report
        );
    }

    #[test]
    fn malformed_reports_do_not_hide_good_reports() {
        let directory = tempfile::tempdir().unwrap();
        fixture(directory.path(), "good");
        let bad = fixture(directory.path(), "bad");
        fs::write(bad.join("report.json"), "not JSON").unwrap();
        let catalog = Catalog::load(directory.path()).unwrap();
        assert_eq!(catalog.reports.len(), 1);
        assert_eq!(catalog.warnings.len(), 1);
        assert!(
            Catalog::load(&directory.path().join("missing"))
                .unwrap()
                .reports
                .is_empty()
        );
    }

    #[test]
    fn requested_report_is_filtered_before_the_catalog_limit() {
        let directory = tempfile::tempdir().unwrap();
        let requested = fixture(directory.path(), "requested");
        fs::File::options()
            .write(true)
            .open(requested.join("report.json"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
        for index in 0..=MAX_REPORTS {
            let run = directory
                .path()
                .join(format!("shop/bitmaps_test/newer-{index}"));
            fs::create_dir_all(&run).unwrap();
            fs::write(run.join("report.json"), b"unrelated malformed report").unwrap();
        }
        let unfiltered = Catalog::load(directory.path()).unwrap();
        assert!(unfiltered.reports.is_empty());
        assert_eq!(unfiltered.warnings.len(), MAX_REPORTS + 1);
        let targets = [("shop".into(), "requested".into())];
        for selection in [
            ReportSelection::Run("requested"),
            ReportSelection::Exact(&targets),
        ] {
            let catalog = Catalog::load_selected(directory.path(), selection).unwrap();
            assert_eq!(catalog.reports.len(), 1);
            assert_eq!(catalog.reports[0].run_id, "requested");
            assert!(catalog.warnings.is_empty());
        }
    }

    #[test]
    fn latest_review_skips_older_reports_and_rejects_wrong_suite_identity() {
        let directory = tempfile::tempdir().unwrap();
        for (run, seconds) in [
            ("old-malformed", 1),
            ("new-valid", 2),
            ("newest-wrong-suite", 3),
        ] {
            let path = fixture(directory.path(), run).join("report.json");
            if run == "old-malformed" {
                fs::write(&path, b"must not be parsed").unwrap();
            } else if run == "newest-wrong-suite" {
                fs::write(&path, br#"{"id":"another-suite","tests":[]}"#).unwrap();
            }
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new().set_modified(
                        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
                    ),
                )
                .unwrap();
        }
        let catalog = Catalog::load_selected(directory.path(), ReportSelection::Latest).unwrap();
        assert_eq!(catalog.reports.len(), 1);
        assert_eq!(catalog.reports[0].run_id, "new-valid");
        assert_eq!(catalog.reports[0].suite_name, "shop");
        assert!(
            !catalog.reports[0].report.tests[0]
                .pair
                .display
                .title
                .is_empty()
        );
        assert_eq!(catalog.warnings.len(), 1);
        assert!(catalog.warnings[0].contains("does not match its output directory"));
    }

    #[test]
    fn image_paths_are_scoped_and_png_dimensions_are_checked() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("output");
        let run = fixture(&root, "run-1");
        let rgba = vec![255_u8, 0, 0, 255];
        lodepng::encode32_file(run.join("home.png"), &rgba, 1, 1).unwrap();
        fs::write(directory.path().join("outside.png"), "outside").unwrap();
        let catalog = Catalog::load(&root).unwrap();
        let report = &catalog.reports[0];
        let image = report
            .image(&root, "../bitmaps_test/run-1/home.png")
            .unwrap();
        assert_eq!((image.width, image.height), (1, 1));
        for path in [
            "../../../outside.png",
            "C:/outside.png",
            "https://example.com/image.png",
            "../missing.png",
        ] {
            assert!(report.image(&root, path).is_err(), "{path}");
        }
        fs::write(run.join("bad.png"), "not a PNG").unwrap();
        assert!(
            report
                .image(&root, "../bitmaps_test/run-1/bad.png")
                .is_err()
        );
    }
}
