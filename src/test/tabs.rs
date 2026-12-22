use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, anyhow, bail, ensure};
use chromiumoxide::{Browser, Page};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{
    config::{self, ResolvedConfig, viewports::ViewportDef},
    types::{
        CloseTabAction, CloseTabTarget, SwitchTabAction, TabTarget, TestAction, UrlReplacement,
    },
};

use super::{
    cdp::{Checkpoint, Client, POPUP_HANDLER_LOST, RequestFailure, RequestTarget},
    interception::{Interception, Policy},
    runtime::Runtime,
    storage_state::StorageState,
    test_action::UrlMatcher,
};

#[derive(Default)]
struct TabState {
    // Keep Basic Auth failures with the popup, not its short-lived listener.
    // A rejection can race either detach or destruction, in either order.
    owned: BTreeMap<String, Option<RequestFailure>>,
    prepared: BTreeMap<String, Option<Interception>>,
    errors: BTreeMap<String, String>,
    failure: Option<String>,
    popup_cleanup: Option<String>,
    // A frame can swap sessions without losing its target. Until a replacement
    // is ready, only an exact target lookup or destruction proves it is gone.
    pending_frames: BTreeMap<String, String>,
}

impl TabState {
    fn detach_listener(&mut self, session: &str) -> Option<String> {
        // A frame may already have a replacement session. Remove only the
        // matching listener and return a target for cleanup only for popups.
        let target = self.prepared.iter().find_map(|(target, listener)| {
            (listener.as_ref()?.session.as_ref() == session).then(|| target.clone())
        })?;
        // The tracker is serial. Keep the affected popup visible to health
        // checks throughout both the target lookup and any asynchronous close.
        let popup = self.owned.contains_key(&target);
        if popup {
            self.popup_cleanup = Some(target.clone());
        } else {
            self.pending_frames
                .insert(target.clone(), session.to_owned());
        }
        self.prepared.remove(&target);
        popup.then_some(target)
    }

    fn child_failure(&mut self, target: &str, error: String, overrides: bool) {
        if overrides {
            self.failure = Some("Cannot maintain request interception on a child target".into());
        }
        self.errors.insert(target.to_owned(), error);
    }
}

pub(super) struct Tabs {
    client: Client,
    original: String,
    active: String,
    visited: BTreeSet<String>,
    history: Vec<String>,
    timeout: Duration,
    state: Arc<Mutex<TabState>>,
    protected_setups: Option<Checkpoint>,
    override_failure: Option<RequestFailure>,
    task: tokio::task::JoinHandle<()>,
}

impl Tabs {
    pub async fn install(
        page: &Page,
        storage: Arc<StorageState>,
        config: &ResolvedConfig,
        viewport: Option<&ViewportDef>,
        has_touch: bool,
        policy: Policy,
    ) -> Result<Self> {
        let client = storage.client();
        let (mut events, setups) = client.target_events();
        let original = page.target_id().as_ref().to_string();
        let state = Arc::new(Mutex::new(TabState {
            owned: BTreeMap::from([(original.clone(), None)]),
            prepared: BTreeMap::from([(original.clone(), None)]),
            ..Default::default()
        }));
        let timeout = Duration::from_millis(config.element_timeout_ms);
        let viewport = viewport.cloned();
        let bypass_csp = config.bypass_csp;
        let override_failure = policy.override_failure();
        let intercept = override_failure.is_some();
        let protected_setups = policy.enabled().then_some(setups);
        let connection = client.clone();
        let shared = state.clone();
        let task = tokio::spawn(async move {
            let result: Result<()> = async {
                loop {
                    let event = events
                        .recv()
                        .await
                        .map_err(|_| anyhow!("Tab event stream closed or overflowed"))?;
                    if event.method == "Target.targetDestroyed" {
                        if let Some(target) = event.params["targetId"].as_str() {
                            let mut state = shared.lock().await;
                            state.prepared.remove(target);
                            state.pending_frames.remove(target);
                        }
                        continue;
                    }
                    if matches!(
                        event.method.as_str(),
                        "Target.detachedFromTarget" | POPUP_HANDLER_LOST
                    ) {
                        if let Some(id) = event.params["sessionId"].as_str() {
                            let popup = shared.lock().await.detach_listener(id);
                            if let Some(target) = popup {
                                let gone =
                                    matches!(popup_is_gone(&connection, &target).await, Ok(true));
                                if !gone || event.method == POPUP_HANDLER_LOST {
                                    shared.lock().await.child_failure(
                                        &target,
                                        "Popup lost its request handler".into(),
                                        intercept,
                                    );
                                }
                                if !gone {
                                    close_failed_popup(&connection, &target, timeout).await?;
                                }
                                shared.lock().await.popup_cleanup = None;
                            }
                        }
                        continue;
                    }
                    if event.method != "Target.attachedToTarget"
                        || event.params["waitingForDebugger"] != true
                    {
                        continue;
                    }
                    let session = event.params["sessionId"]
                        .as_str()
                        .ok_or_else(|| anyhow!("New tab has no CDP session"))?;
                    let info = &event.params["targetInfo"];
                    let target = info["targetId"]
                        .as_str()
                        .ok_or_else(|| anyhow!("New tab has no target ID"))?;
                    let owned = info["type"] == "page"
                        && match info["openerId"].as_str() {
                            Some(opener) => shared.lock().await.owned.contains_key(opener),
                            None => false,
                        };
                    let frame = (has_touch || intercept) && info["type"] == "iframe";
                    if owned {
                        shared
                            .lock()
                            .await
                            .owned
                            .entry(target.to_string())
                            .or_default();
                    }
                    let protected = (owned && policy.enabled()) || (frame && intercept);
                    let prepared = tokio::time::timeout(timeout, async {
                        if !owned && !frame {
                            connection
                                .call(Some(session), "Runtime.runIfWaitingForDebugger", json!({}))
                                .await?;
                            return Ok(None);
                        }
                        // Confirm interception before queuing any resume. Page.enable
                        // can block while paused, so keep it in the later resume batch.
                        let mut listener = if owned || intercept {
                            let kind = if owned {
                                RequestTarget::Popup
                            } else {
                                RequestTarget::Frame
                            };
                            policy
                                .install_session(connection.clone(), session, kind, target)
                                .await?
                        } else {
                            None
                        };
                        if has_touch || intercept {
                            connection
                                .call(Some(session), "Target.setAutoAttach", frame_auto_attach())
                                .await?;
                        }
                        if frame {
                            let mut commands = Vec::new();
                            if has_touch {
                                commands.push((
                                    "Emulation.setTouchEmulationEnabled",
                                    touch_emulation_params(true)?,
                                ));
                            }
                            commands.push(("Runtime.runIfWaitingForDebugger", json!({})));
                            connection.call_all(session, commands).await?;
                            return Ok(listener);
                        }
                        // Auto-attach pauses both window.open and target="_blank"
                        // before page scripts or authenticated requests can run.
                        let source = storage.prepare_session(session).await?;
                        let commands = popup_commands(
                            viewport.as_ref(),
                            bypass_csp,
                            source,
                            intercept,
                            has_touch,
                        )?;
                        connection.call_all(session, commands).await?;
                        if let Some(listener) = &mut listener {
                            listener.confirm_popup_setup()?;
                        }
                        Ok(listener)
                    })
                    .await
                    .map_err(|_| anyhow!("New tab setup exceeded {}ms", timeout.as_millis()))
                    .and_then(|result| result);
                    // A frame can swap sessions during navigation. For a protected
                    // popup, session loss alone does not prove the target is gone.
                    if prepared
                        .as_ref()
                        .is_err_and(super::interception::target_detached)
                        && (!owned
                            || !protected
                            || matches!(popup_is_gone(&connection, target).await, Ok(true)))
                    {
                        if frame && intercept {
                            shared
                                .lock()
                                .await
                                .pending_frames
                                .insert(target.to_owned(), session.to_owned());
                        }
                        continue;
                    }
                    let failed = prepared.is_err();
                    if frame && let Err(error) = &prepared {
                        shared.lock().await.failure =
                            Some(format!("Cannot initialize child frame: {error:#}"));
                    }
                    if owned || (frame && intercept) {
                        let mut state = shared.lock().await;
                        match prepared {
                            Ok(listener) => {
                                if frame && listener.is_some() {
                                    state.pending_frames.remove(target);
                                }
                                if !intercept && let Some(status) = state.owned.get_mut(target) {
                                    *status =
                                        listener.as_ref().map(|handler| handler.failure.clone());
                                }
                                state.prepared.insert(target.to_string(), listener);
                            }
                            Err(error) => {
                                if protected && owned {
                                    state.popup_cleanup = Some(target.to_owned());
                                }
                                state.child_failure(target, format!("{error:#}"), intercept)
                            }
                        }
                    }
                    // Never resume a protected child after failed setup. Close a
                    // popup; a paused iframe stays with its page until teardown.
                    if failed && protected && owned {
                        close_failed_popup(&connection, target, timeout).await?;
                        shared.lock().await.popup_cleanup = None;
                    } else if failed && !protected {
                        let _ = connection
                            .call(Some(session), "Runtime.runIfWaitingForDebugger", json!({}))
                            .await;
                    }
                }
            }
            .await;
            if let Err(error) = result {
                shared.lock().await.failure = Some(error.to_string());
            }
        });
        let tabs = Self {
            client,
            original: original.clone(),
            active: original.clone(),
            visited: BTreeSet::from([original]),
            history: Vec::new(),
            timeout,
            state,
            protected_setups,
            override_failure,
            task,
        };
        // Subscribe and enable discovery before any scenario hook or action can
        // open a tab. Never depend on subscribing after the triggering click.
        tabs.client
            .call(None, "Target.setDiscoverTargets", json!({"discover": true}))
            .await?;
        tabs.client
            .call(
                None,
                "Target.setAutoAttach",
                json!({
                    "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true,
                    "filter": [{"type": "page"}, {"exclude": true}]
                }),
            )
            .await?;
        if has_touch || intercept {
            // Out-of-process frames have independent CDP sessions. Configure each
            // before its first script can initiate requests or inspect touch state.
            let session = tabs.client.attach(&tabs.original).await?;
            if has_touch {
                tabs.client
                    .call(
                        Some(&session),
                        "Emulation.setTouchEmulationEnabled",
                        touch_emulation_params(true)?,
                    )
                    .await?;
            }
            tabs.client
                .call(Some(&session), "Target.setAutoAttach", frame_auto_attach())
                .await?;
        }
        Ok(tabs)
    }

    pub async fn check(&self) -> Result<()> {
        let state = self.state.lock().await;
        self.check_state(&state)
    }

    fn check_state(&self, state: &TabState) -> Result<()> {
        if let Some(failure) = &self.override_failure {
            failure.check()?;
        }
        if let Some(error) = &state.failure {
            bail!("{error}");
        }
        if let Some(error) = state.errors.get(&self.active) {
            bail!("Cannot initialize selected tab: {error}");
        }
        if let Some(Some(failure)) = state.owned.get(&self.active) {
            failure.check()?;
        }
        if state.popup_cleanup.as_ref() == Some(&self.active) {
            bail!("Selected popup lost its request handler");
        }
        // Only overrides apply capture-wide. Basic Auth on an unused popup
        // must not change the result of the selected tab.
        for (target, listener) in &state.prepared {
            if (self.override_failure.is_some() || target == &self.active)
                && let Some(listener) = listener
            {
                listener.check()?;
                if target == &self.active && !self.client.request_handler_active(&listener.session)
                {
                    bail!("Selected popup lost its request handler");
                }
            }
        }
        Ok(())
    }

    fn capture_ready(&self, state: &TabState) -> Result<bool> {
        self.check_state(state)?;
        ensure!(
            self.active == self.original || state.prepared.contains_key(&self.active),
            "Selected popup closed before screenshot confirmation"
        );
        // A loss outside the last checkpoint is still visible on its route
        // until the tracker atomically replaces the listener with popup_cleanup.
        if state.popup_cleanup.is_some() {
            return Ok(false);
        }
        for listener in state.prepared.values().flatten() {
            if listener.check().is_err() || !self.client.request_handler_active(&listener.session) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn check_pending_frames(&self) -> Result<()> {
        let frames = self.state.lock().await.pending_frames.clone();
        for (target, session) in frames {
            // getTargets can omit a live iframe paused during setup. Ask for
            // this target explicitly, and never clear a newer session's loss.
            match self
                .client
                .call(None, "Target.getTargetInfo", json!({"targetId":target}))
                .await
            {
                Ok(reply) => ensure!(
                    reply["targetInfo"]["targetId"] == target,
                    "Cannot verify child frame target"
                ),
                Err(error)
                    if error.to_string() == "CDP command failed: No target with given id found" =>
                {
                    let mut state = self.state.lock().await;
                    if state.pending_frames.get(&target) == Some(&session) {
                        state.pending_frames.remove(&target);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn includes_original_requests(&self) -> bool {
        self.override_failure.is_some() || self.active == self.original
    }

    pub async fn confirm_capture(&self, mut original: Option<&Interception>) -> Result<()> {
        let Some(setups) = &self.protected_setups else {
            return self.check().await;
        };
        // Basic Auth is tab-local. Checkpoint the selected session, not healthy
        // background requests. Overrides still cover every session.
        let all_sessions = self.override_failure.is_some();
        let original_session = original.map(|listener| listener.session.clone());
        if !self.includes_original_requests() {
            original = None;
        }
        tokio::time::timeout(self.timeout, async {
            let mut drained = BTreeSet::new();
            loop {
                // Screenshots use another CDP connection. Order each setup
                // checkpoint after events already sent to this connection.
                if all_sessions {
                    self.check_pending_frames().await?;
                }
                self.client
                    .call(None, "Target.getTargets", json!({}))
                    .await?;
                setups.wait().await?;
                let state = self.state.lock().await;
                // Retired sessions no longer have a listener checkpoint. Their
                // submitted continuations still have to settle before promotion.
                let retiring = self.override_failure.as_ref().is_some_and(|failure| {
                    failure.has_retired_continuation(|session| {
                        original_session.as_deref() == Some(session)
                            || state
                                .prepared
                                .values()
                                .flatten()
                                .any(|listener| listener.session.as_ref() == session)
                    })
                });
                if !self.capture_ready(&state)? {
                    continue;
                }
                if retiring || !state.pending_frames.is_empty() {
                    drop(state);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
                // A frame can swap sessions while its old listener drains.
                // Revisit only new sessions, never extending the capture deadline.
                let children: Vec<_> = state
                    .prepared
                    .iter()
                    .filter(|(target, _)| all_sessions || *target == &self.active)
                    .filter_map(|(_, listener)| listener.as_ref())
                    .filter(|listener| drained.insert(listener.session.clone()))
                    .map(|listener| (listener.session.clone(), listener.checkpoint.clone()))
                    .collect();
                drop(state);
                if children.is_empty() && original.is_none() {
                    return Ok(());
                }
                let main = async {
                    if let Some(listener) = original.take() {
                        listener.checkpoint.wait().await?;
                    }
                    Ok::<_, anyhow::Error>(())
                };
                tokio::try_join!(self.wait_for_children(children), main)?;
            }
        })
        .await
        .map_err(|_| {
            anyhow!(
                "Request interception did not finish within {}ms",
                self.timeout.as_millis()
            )
        })?
    }

    async fn wait_for_children(&self, listeners: Vec<(Arc<str>, Checkpoint)>) -> Result<()> {
        futures::future::try_join_all(listeners.into_iter().map(
            |(session, checkpoint)| async move {
                if let Err(error) = checkpoint.wait().await {
                    // Detaching an iframe drops its listener. A stopped listener
                    // is an error only if the same session is still tracked.
                    let state = self.state.lock().await;
                    if state
                        .prepared
                        .values()
                        .flatten()
                        .any(|listener| listener.session == session)
                    {
                        return Err(error);
                    }
                }
                Ok(())
            },
        ))
        .await?;
        Ok(())
    }

    pub async fn switch(
        &mut self,
        browser: &Browser,
        action: &SwitchTabAction,
        replacements: &[UrlReplacement],
    ) -> Result<(Page, Runtime, bool)> {
        let timeout = self.timeout;
        tokio::time::timeout(timeout, self.switch_inner(browser, action, replacements))
            .await
            .map_err(|_| anyhow!(
                "switchTab timed out after {}ms: the requested tab may have closed, or no matching new tab opened from the current page",
                timeout.as_millis()
            ))?
    }

    async fn switch_inner(
        &mut self,
        browser: &Browser,
        action: &SwitchTabAction,
        replacements: &[UrlReplacement],
    ) -> Result<(Page, Runtime, bool)> {
        ensure!(
            action.switch_tab == TabTarget::New || action.url.is_none(),
            "switchTab.url is only supported with switchTab: new"
        );
        let pattern = action
            .url
            .as_deref()
            .map(|url| config::replacements::apply_replacements(url, replacements))
            .transpose()?;
        let matcher = pattern.as_deref().map(UrlMatcher::compile).transpose()?;
        let target = match action.switch_tab {
            TabTarget::New => self.wait_for_new(matcher.as_ref()).await?,
            TabTarget::Original => self.original.clone(),
            TabTarget::Previous => self
                .history
                .last()
                .cloned()
                .ok_or_else(|| anyhow!("switchTab: previous has no previously selected tab"))?,
        };
        let page = self
            .acquire_page(
                browser,
                &target,
                "The requested tab is closed or unavailable",
            )
            .await?;
        let runtime = Runtime::with_client(self.client.clone(), &page)
            .await
            .map_err(|error| {
                anyhow!("Cannot attach to requested tab; it may have closed: {error}")
            })?;
        runtime
            .target(&None, self.timeout)
            .await?
            .wait_for_ready(self.timeout)
            .await?;
        page.bring_to_front().await?;
        let first_visit = self.visited.insert(target.clone());
        if target != self.active {
            if action.switch_tab == TabTarget::Previous {
                self.history.pop();
            } else {
                self.history.push(self.active.clone());
            }
            self.active = target;
        }
        self.check().await?;
        Ok((page, runtime, first_visit))
    }

    pub async fn close(
        &mut self,
        browser: &Browser,
        runtime: &Runtime,
        action: &TestAction,
        close: &CloseTabAction,
    ) -> Result<Option<(Page, Runtime, bool)>> {
        let CloseTabTarget::Current = close.close_tab;
        ensure!(
            self.active != self.original,
            "closeTab: current cannot close the scenario's original tab"
        );
        let previous = self
            .history
            .last()
            .cloned()
            .ok_or_else(|| anyhow!("closeTab: current has no previously selected tab"))?;
        let closing = self.active.clone();
        let timeout = self.timeout;
        tokio::time::timeout(timeout, async {
            let current_targets = self
                .client
                .call(None, "Target.getTargets", json!({}))
                .await?;
            ensure!(
                current_targets["targetInfos"]
                    .as_array()
                    .is_some_and(|targets| targets
                        .iter()
                        .any(|info| info["targetId"].as_str() == Some(closing.as_str()))),
                "The current tab is already closed or unavailable"
            );
            runtime
                .with_dialog(action, timeout, runtime.close_page(timeout))
                .await?;
            if runtime.navigation_cancelled() {
                self.check().await?;
                return Ok(None);
            }
            loop {
                let response = self
                    .client
                    .call(None, "Target.getTargets", json!({}))
                    .await?;
                let still_open = response["targetInfos"].as_array().is_some_and(|targets| {
                    targets
                        .iter()
                        .any(|info| info["targetId"].as_str() == Some(closing.as_str()))
                });
                if !still_open {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let page = self
                .acquire_page(
                    browser,
                    &previous,
                    "The previous tab is closed or unavailable",
                )
                .await?;
            let next_runtime = Runtime::with_client(self.client.clone(), &page)
                .await
                .map_err(|error| {
                    anyhow!("Cannot attach to previous tab; it may have closed: {error}")
                })?;
            next_runtime
                .target(&None, self.timeout)
                .await?
                .wait_for_ready(self.timeout)
                .await?;
            page.bring_to_front().await?;
            let first_visit = self.visited.insert(previous.clone());
            self.history.pop();
            self.history.retain(|entry| entry != &closing);
            self.active = previous;
            self.check().await?;
            Ok(Some((page, next_runtime, first_visit)))
        })
        .await
        .map_err(|_| {
            anyhow!(
                "closeTab timed out after {}ms while closing the current tab",
                timeout.as_millis()
            )
        })?
    }

    async fn acquire_page(
        &self,
        browser: &Browser,
        target: &str,
        missing_error: &'static str,
    ) -> Result<Page> {
        loop {
            let current_targets = self
                .client
                .call(None, "Target.getTargets", json!({}))
                .await?;
            ensure!(
                current_targets["targetInfos"]
                    .as_array()
                    .is_some_and(|targets| targets
                        .iter()
                        .any(|info| info["targetId"].as_str() == Some(target))),
                "{missing_error}"
            );
            if let Ok(page) = browser.get_page(target.to_string().into()).await {
                return Ok(page);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_for_new(&self, matcher: Option<&UrlMatcher>) -> Result<String> {
        loop {
            self.check().await?;
            let response = self
                .client
                .call(None, "Target.getTargets", json!({}))
                .await?;
            let targets = response["targetInfos"]
                .as_array()
                .ok_or_else(|| anyhow!("Browser did not return its tab list"))?;
            let candidates = new_tab_candidates(targets, &self.active, &self.visited, matcher);
            ensure!(
                candidates.len() <= 1,
                "More than one new tab matches; add a unique url to switchTab: new"
            );
            if let Some(target) = candidates.first() {
                let state = self.state.lock().await;
                if let Some(error) = state.errors.get(target) {
                    bail!("Cannot initialize new tab: {error}");
                }
                if state.prepared.contains_key(target) {
                    return Ok(target.clone());
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

impl Drop for Tabs {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn close_failed_popup(client: &Client, target: &str, timeout: Duration) -> Result<()> {
    let error = match client
        .call(None, "Target.closeTarget", json!({"targetId":target}))
        .await
    {
        Ok(reply) if reply["success"] == true => {
            // Acknowledging closeTarget can precede actual target destruction.
            return tokio::time::timeout(timeout, async {
                while !popup_is_gone(client, target).await? {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok(())
            })
            .await
            .map_err(|_| anyhow!("Timed out waiting for failed popup to close"))?;
        }
        Ok(_) => anyhow!("Chromium did not confirm popup closure"),
        Err(error) => error,
    };
    // A popup may have closed itself. Keep its setup error, but only stop the
    // tracker if the browser cannot confirm that the failed target is gone.
    if popup_is_gone(client, target).await? {
        Ok(())
    } else {
        Err(error)
    }
}

async fn popup_is_gone(client: &Client, target: &str) -> Result<bool> {
    let current = client.call(None, "Target.getTargets", json!({})).await?;
    Ok(current["targetInfos"].as_array().is_some_and(|targets| {
        targets
            .iter()
            .all(|info| info["targetId"].as_str().is_some_and(|id| id != target))
    }))
}

fn new_tab_candidates(
    targets: &[Value],
    opener: &str,
    visited: &BTreeSet<String>,
    matcher: Option<&UrlMatcher>,
) -> Vec<String> {
    targets
        .iter()
        .filter_map(|target| {
            let id = target["targetId"].as_str()?;
            let url = target["url"].as_str()?;
            (target["type"] == "page"
                && target["openerId"].as_str() == Some(opener)
                && !visited.contains(id)
                && !matches!(url, "" | ":")
                && matcher.is_none_or(|matcher| matcher.matches(url)))
            .then(|| id.to_string())
        })
        .collect()
}

fn frame_auto_attach() -> Value {
    json!({
        "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true,
        "filter": [{"type": "iframe"}, {"exclude": true}]
    })
}

fn touch_emulation_params(enabled: bool) -> Result<Value> {
    let mut builder =
        chromiumoxide::cdp::browser_protocol::emulation::SetTouchEmulationEnabledParams::builder()
            .enabled(enabled);
    if enabled {
        builder = builder.max_touch_points(5);
    }
    Ok(serde_json::to_value(builder.build().map_err(|error| {
        anyhow!("Cannot configure touch emulation: {error}")
    })?)?)
}

fn popup_commands(
    viewport: Option<&ViewportDef>,
    bypass_csp: bool,
    storage_script: String,
    intercept: bool,
    has_touch: bool,
) -> Result<Vec<(&'static str, Value)>> {
    let mut commands = Vec::new();
    if intercept {
        commands.push(("Network.enable", json!({})));
    }
    commands.push(("Page.enable", json!({})));
    commands.push((
        "Emulation.setTouchEmulationEnabled",
        touch_emulation_params(has_touch)?,
    ));
    if let Some(viewport) = viewport {
        let params = chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams::builder()
            .width(viewport.width as i64)
            .height(viewport.height as i64)
            .device_scale_factor(1.0)
            .mobile(false)
            .build()
            .map_err(|error| anyhow!("Cannot configure popup viewport: {error:?}"))?;
        commands.push((
            "Emulation.setDeviceMetricsOverride",
            serde_json::to_value(params)?,
        ));
    }
    if bypass_csp {
        commands.push(("Page.setBypassCSP", json!({"enabled": true})));
    }
    commands.push((
        "Page.addScriptToEvaluateOnNewDocument",
        json!({"source": storage_script}),
    ));
    commands.push(("DOMStorage.enable", json!({})));
    commands.push(("Runtime.runIfWaitingForDebugger", json!({})));
    Ok(commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_require_an_unvisited_page_from_the_current_opener() {
        let targets = json!([
            {"targetId":"noopener", "type":"page", "openerId":"root", "canAccessOpener":false, "url":"https://other.test/quote?ready=1#top"},
            {"targetId":"seen", "type":"page", "openerId":"root", "url":"https://other.test/quote"},
            {"targetId":"unrelated", "type":"page", "openerId":"other", "url":"https://other.test/quote"},
            {"targetId":"frame", "type":"iframe", "openerId":"root", "url":"https://other.test/quote"},
            {"targetId":"loading", "type":"page", "openerId":"root", "url":""},
            {"targetId":"initial", "type":"page", "openerId":"root", "url":":"}
        ]);
        let matcher = UrlMatcher::compile("**/quote?ready=1#top").unwrap();
        let found = new_tab_candidates(
            targets.as_array().unwrap(),
            "root",
            &BTreeSet::from(["seen".into()]),
            Some(&matcher),
        );
        assert_eq!(found, ["noopener"]);
        assert_eq!(
            new_tab_candidates(
                targets.as_array().unwrap(),
                "root",
                &BTreeSet::from(["seen".into()]),
                None
            ),
            ["noopener"]
        );
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and loopback targets"]
    async fn rejected_fetch_setup_never_releases_a_protected_child() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use futures::FutureExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tiny_http::{Header, Response};

        let site = Site::new(|request| {
            let _ = request.respond(
                Response::from_string("<body>fixture</body>")
                    .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
            );
        })?;
        let child = site.origin.replace("127.0.0.1", "localhost");
        let rule = serde_json::from_value(json!({"from":child,"headers":{"Referer":null}}))?;
        let policy = Policy::new(&[], &[rule])?;
        let (mut browser, handler, directory) =
            launch_browser("paused-child", Default::default()).await?;
        let result: Result<()> = async {
            let popup = format!("setTimeout(() => window.open('{child}'), 0); true");
            for (script, reject_method, close_popup, reason) in [
                (popup.clone(), "Fetch.enable", true, "Fetch rejected"),
                (popup.clone(), "Fetch.enable", true, "Session with given id not found."),
                (format!("setTimeout(() => document.body.appendChild(document.createElement('iframe')).src = '{child}', 0); true"), "Fetch.enable", false, "Fetch rejected"),
                (popup, "Network.enable", true, "Network rejected"),
            ] {
                let page = browser.new_page("about:blank").await?;
                let resumed = Arc::new(AtomicBool::new(false));
                let continued = Arc::new(tokio::sync::Notify::new());
                let closed = Arc::new(AtomicBool::new(false));
                let started = Arc::new(tokio::sync::Notify::new());
                let setup = started.clone();
                let resume = resumed.clone();
                let (sent, close) = (continued.clone(), closed.clone());
                let (client, reject) = Client::connect(&browser).await?.with_held_command(reject_method, move |method| {
                    if method == reject_method {
                        setup.notify_one();
                    }
                    if method == "Runtime.runIfWaitingForDebugger" {
                        resume.store(true, Ordering::SeqCst);
                    }
                    if method == "Fetch.continueRequest" {
                        sent.notify_one();
                    }
                    if method == "Target.closeTarget" {
                        close.store(true, Ordering::SeqCst);
                    }
                });
                let storage = Arc::new(StorageState::install_with_client(client.clone(), &page, None, &site.origin).await?);
                let mut tabs = Tabs::install(&page, storage, &Default::default(), None, false, policy.clone()).await?;
                page.goto(site.origin.as_str()).await?;
                let mut events = client.observe_pauses();
                page.evaluate(script).await?;
                tokio::time::timeout(Duration::from_secs(30), started.notified()).await?;
                if reject_method == "Network.enable" {
                    // Shorten only the confirmation budget after setup has started.
                    let budget = tabs.timeout;
                    tabs.timeout = Duration::from_millis(100);
                    let error = tabs.confirm_capture(None).await.unwrap_err();
                    ensure!(error.to_string().contains("within 100ms"), "{error}");
                    tabs.timeout = budget;
                }
                // The opener stays selected. It must not confirm a capture while
                // the new target's setup response is outstanding.
                let mut confirmation = std::pin::pin!(tabs.confirm_capture(None));
                ensure!(tokio::time::timeout(Duration::from_millis(100), confirmation.as_mut()).await.is_err(),
                    "confirmed the opener before its child finished setup");
                if reject_method == "Network.enable" {
                    tokio::time::timeout(Duration::from_secs(30), async {
                        while events.recv().await?.method != "Fetch.requestPaused" {}
                        Ok::<_,anyhow::Error>(())
                    }).await??;
                    ensure!(tokio::time::timeout(Duration::from_millis(200), continued.notified()).await.is_err(),
                        "continued a request before Network.enable was acknowledged");
                }
                reject.send(Err(anyhow!("CDP command failed: {reason}"))).map_err(|_| anyhow!("setup command was not held"))?;
                let error = confirmation.await.err().ok_or_else(|| anyhow!("unprotected live popup was ignored"))?;
                ensure!(error.to_string().contains("interception"));
                let error = tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        if let Err(error) = tabs.check().await && (!close_popup || closed.load(Ordering::SeqCst)) {
                            break error;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }).await?;
                // Drain any resume already queued after the rejected command.
                client.call(None, "Target.getTargets", json!({})).await?;
                ensure!(error.to_string().contains("interception"));
                ensure!(resumed.load(Ordering::SeqCst) == (reject_method == "Network.enable"), "wrong child release order");
                ensure!(continued.notified().now_or_never().is_none(), "sent a popup request despite rejected {reject_method}");
                page.close().await?;
            }
            Ok(())
        }.await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and a loopback popup"]
    async fn popup_document_can_bootstrap_but_resources_wait_for_the_network_reply() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::{Header, Response};
        let resource = Arc::new(tokio::sync::Notify::new());
        let received = resource.clone();
        let site = Site::new(move |request| {
            let html = match request.url() {
                "/child" => "<script>fetch('/resource')</script>",
                "/resource" => {
                    received.notify_one();
                    "ok"
                }
                _ => "<body>opener</body>",
            };
            let _ = request.respond(
                Response::from_string(html)
                    .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
            );
        })?;
        let rule = serde_json::from_value(
            json!({"from":format!("{}/resource",site.origin),"headers":{"Referer":null}}),
        )?;
        let (mut browser, handler, directory) =
            launch_browser("popup-network", Default::default()).await?;
        let result: Result<()> = async {
            for blank in [false, true] {
                let page = browser.new_page("about:blank").await?;
                let (client, held, release) = Client::connect(&browser)
                    .await?
                    .with_held_reply("Network.enable", |_| {});
                let storage = Arc::new(
                    StorageState::install_with_client(client.clone(), &page, None, &site.origin)
                        .await?,
                );
                let tabs = Tabs::install(
                    &page,
                    storage,
                    &Default::default(),
                    None,
                    false,
                    Policy::new(&[], std::slice::from_ref(&rule))?,
                )
                .await?;
                page.goto(site.origin.as_str()).await?;
                let mut events = client.observe_pauses();
                let url = if blank { "about:blank" } else { "/child" };
                page.evaluate(format!(
                    "setTimeout(() => window.popup = window.open('{url}'), 0); true"
                )).await?;
                tokio::time::timeout(Duration::from_secs(30), async {
                    ensure!(held.await?, "Network.enable failed");
                    if blank {
                        // This popup's first HTTP document belongs to a same-process child.
                        let url = format!("{}/resource", site.origin);
                        page.evaluate(format!(
                            "popup.document.body.innerHTML = '<iframe src=\"{url}\"></iframe>'; true"
                        )).await?;
                    }
                    loop {
                        let event = events.recv().await?;
                        if event.params["request"]["url"] == format!("{}/resource", site.origin) {
                            return Ok::<_, anyhow::Error>(());
                        }
                    }
                })
                .await??;
                ensure!(
                    tokio::time::timeout(Duration::from_millis(200), resource.notified())
                        .await
                        .is_err(),
                    "popup resource escaped before the Network reply"
                );
                release.send(()).map_err(|_| anyhow!("Network reply was not held"))?;
                tokio::time::timeout(Duration::from_secs(30), resource.notified()).await?;
                tabs.confirm_capture(None).await?;
                page.close().await?;
            }
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and cross-site history navigation"]
    async fn prior_document_frame_does_not_block_captures_after_navigation() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::{Header, Response};

        let frame = Site::new(|request| {
            let _ = request.respond(Response::from_string("child"));
        })?;
        let child = frame.origin.replace("127.0.0.1", "localhost");
        let start = format!(
            "<body id='start'><a href='/next'>Next</a><iframe src='{child}/frame'></iframe></body>"
        );
        let site = Site::new(move |request| {
            let body = if request.url() == "/next" {
                "<body id='next'>Next</body>"
            } else {
                &start
            };
            let _ = request.respond(
                Response::from_string(body)
                    .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
            );
        })?;
        let rule = serde_json::from_value(json!({"from":child,"headers":{"Referer":null}}))?;
        let options = super::super::browsers::LaunchOptions {
            request_overrides: true,
            ..Default::default()
        };
        let (mut browser, handler, directory) = launch_browser("frame-history", options).await?;
        let result: Result<()> = async {
            let page = browser.new_page("about:blank").await?;
            let client = Client::connect(&browser).await?;
            let storage = Arc::new(
                StorageState::install_with_client(client.clone(), &page, None, &site.origin)
                    .await?,
            );
            let policy = Policy::new(&[], &[rule])?;
            let original = policy.install_with_client(client.clone(), &page).await?;
            let mut tabs =
                Tabs::install(&page, storage, &Default::default(), None, false, policy).await?;
            page.goto(site.origin.as_str()).await?;
            tabs.confirm_capture(original.as_ref()).await?;
            let first = tabs
                .state
                .lock()
                .await
                .prepared
                .values()
                .flatten()
                .next()
                .ok_or_else(|| anyhow!("no OOPIF listener"))?
                .session
                .clone();
            page.find_element("a").await?.click().await?;
            tokio::time::timeout(Duration::from_secs(10), async {
                while page.find_element("#next").await.is_err() {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await?;
            tabs.timeout = Duration::from_secs(2);
            page.screenshot(chromiumoxide::page::ScreenshotParams::builder().build())
                .await?;
            tabs.confirm_capture(original.as_ref()).await?;
            page.evaluate("history.back(); true").await?;
            tokio::time::timeout(Duration::from_secs(10), async {
                while !tabs
                    .state
                    .lock()
                    .await
                    .prepared
                    .values()
                    .flatten()
                    .any(|listener| listener.session != first)
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await?;
            tabs.confirm_capture(original.as_ref()).await
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and a cross-site iframe"]
    async fn live_frame_session_loss_blocks_confirmation_until_target_removal() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::{Header, Response};

        let site = Site::new(|request| {
            let _ = request.respond(
                Response::from_string("<body>fixture</body>")
                    .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
            );
        })?;
        let child = site.origin.replace("127.0.0.1", "localhost");
        let rule = serde_json::from_value(json!({"from":child,"headers":{"Referer":null}}))?;
        let (mut browser, handler, directory) =
            launch_browser("lost-frame", Default::default()).await?;
        let result: Result<()> = async {
            for during_setup in [false, true] {
                let page = browser.new_page("about:blank").await?;
                let observer = Client::connect(&browser).await?;
                let (client, reject) = observer.clone().with_held_command("Fetch.enable", |_| {});
                let storage = Arc::new(
                    StorageState::install_with_client(client, &page, None, &site.origin).await?,
                );
                let mut tabs = Tabs::install(
                    &page,
                    storage,
                    &Default::default(),
                    None,
                    false,
                    Policy::new(&[], std::slice::from_ref(&rule))?,
                )
                .await?;
                page.goto(site.origin.as_str()).await?;
                let mut events = observer.subscribe();
                page.evaluate(format!(
                    "document.body.innerHTML = '<iframe src=\"{child}/frame\"></iframe>'; true"
                ))
                .await?;
                let (target, session, parent) =
                    tokio::time::timeout(Duration::from_secs(30), async {
                        loop {
                            let event = events.recv().await?;
                            if event.method == "Target.attachedToTarget"
                                && event.params["targetInfo"]["type"] == "iframe"
                            {
                                return Ok::<_, anyhow::Error>((
                                    event.params["targetInfo"]["targetId"].clone(),
                                    event.params["sessionId"].clone(),
                                    event.session_id,
                                ));
                            }
                        }
                    })
                    .await??;
                if !during_setup {
                    reject
                        .send(Ok(()))
                        .map_err(|_| anyhow!("frame setup not held"))?;
                    tabs.confirm_capture(None).await?;
                } else {
                    reject
                        .send(Err(anyhow!(
                            "CDP command failed: Session with given id not found."
                        )))
                        .map_err(|_| anyhow!("frame setup not held"))?;
                }
                if !during_setup {
                    observer
                        .call(
                            parent.as_deref(),
                            "Target.detachFromTarget",
                            json!({"sessionId":session}),
                        )
                        .await?;
                }
                let info = observer
                    .call(None, "Target.getTargetInfo", json!({"targetId":target}))
                    .await?;
                ensure!(
                    info["targetInfo"]["targetId"] == target,
                    "fixture frame vanished; during setup={during_setup}"
                );
                tabs.timeout = Duration::from_millis(300);
                let error = tabs.confirm_capture(None).await.err().ok_or_else(|| {
                    anyhow!("accepted live unprotected frame; during setup={during_setup}")
                })?;
                ensure!(error.to_string().contains("within 300ms"), "{error}");
                tabs.timeout = Duration::from_secs(5);
                page.evaluate("document.querySelector('iframe').remove(); true")
                    .await?;
                tabs.confirm_capture(None).await?;
                page.close().await?;
            }
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and loopback child targets"]
    async fn retired_override_sessions_wait_for_outstanding_continuations() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::{Header, Response};

        let site = Site::new(|request| {
            let html = if request.url() == "/frame" {
                "<script>fetch('/held').catch(() => {})</script>"
            } else {
                "<body>fixture</body>"
            };
            let _ = request.respond(
                Response::from_string(html)
                    .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
            );
        })?;
        let child = site.origin.replace("127.0.0.1", "localhost");
        let rule = serde_json::from_value(json!({"from":child,"headers":{"Referer":null}}))?;
        let (mut browser, handler, directory) =
            launch_browser("retired", Default::default()).await?;
        let result: Result<()> = async {
            for (popup, canceled) in [(true, false), (false, false), (true, true), (false, true)] {
                let page = browser.new_page("about:blank").await?;
                let observer = Client::connect(&browser).await?;
                let held = Arc::new(tokio::sync::Notify::new());
                let signal = held.clone();
                // Keep the reply outstanding before the connection records it;
                // delaying delivery to the listener would already latch the error.
                let (client, release) =
                    observer
                        .clone()
                        .with_held_command("Fetch.continueRequest", move |method| {
                            if method == "Fetch.continueRequest" {
                                signal.notify_one();
                            }
                        });
                let storage = Arc::new(
                    StorageState::install_with_client(client, &page, None, &site.origin).await?,
                );
                let tabs = Tabs::install(
                    &page,
                    storage,
                    &Default::default(),
                    None,
                    false,
                    Policy::new(&[], std::slice::from_ref(&rule))?,
                )
                .await?;
                page.goto(site.origin.as_str()).await?;
                if popup {
                    page.evaluate(
                        "setTimeout(() => window.child = window.open('about:blank'), 0); true",
                    )
                    .await?;
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while tabs.state.lock().await.prepared.len() < 2 {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await?;
                    let target = tabs
                        .state
                        .lock()
                        .await
                        .prepared
                        .keys()
                        .find(|id| **id != tabs.original)
                        .unwrap()
                        .clone();
                    page.evaluate("window.child.location = '/held'; true")
                        .await?;
                    tokio::time::timeout(Duration::from_secs(10), held.notified()).await?;
                    observer
                        .call(None, "Target.closeTarget", json!({"targetId": target}))
                        .await?;
                } else {
                    page.evaluate(format!(
                        "document.body.innerHTML = '<iframe src=\"{child}/frame\"></iframe>'; true"
                    ))
                    .await?;
                    tokio::time::timeout(Duration::from_secs(10), held.notified()).await?;
                    page.evaluate("document.querySelector('iframe').remove(); true")
                        .await?;
                }
                tokio::time::timeout(Duration::from_secs(10), async {
                    while tabs.state.lock().await.prepared.len() != 1 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                let mut confirmation = std::pin::pin!(tabs.confirm_capture(None));
                ensure!(
                    tokio::time::timeout(Duration::from_millis(100), confirmation.as_mut())
                        .await
                        .is_err(),
                    "confirmed before retired continuation settled; popup={popup}"
                );
                let message = if canceled {
                    "Target closed."
                } else {
                    "rejected continuation"
                };
                release
                    .send(Err(anyhow!("CDP command failed: {message}")))
                    .map_err(|_| anyhow!("command not held"))?;
                ensure!(
                    confirmation.await.is_ok() == canceled,
                    "wrong result for popup={popup}, canceled={canceled}"
                );
                page.close().await?;
            }
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and cross-site frame targets"]
    async fn capture_waits_for_replacement_frame_listener_within_the_original_deadline()
    -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::{Header, Response};
        let site = Site::new(|request| {
            let html = if request.url().starts_with("/frame") {
                "<script>fetch('/held').catch(() => {})</script>"
            } else {
                "<body>parent</body>"
            };
            let _ = request.respond(
                Response::from_string(html)
                    .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
            );
        })?;
        let child = site.origin.replace("127.0.0.1", "localhost");
        let rule = serde_json::from_value(
            json!({"from":format!("{child}/held"),"headers":{"Referer":null}}),
        )?;
        let (mut browser, handler, directory) =
            launch_browser("frame-replacement", Default::default()).await?;
        let result: Result<()> = async {
            let page = browser.new_page("about:blank").await?;
            let paused = Arc::new(tokio::sync::Notify::new());
            let signal = paused.clone();
            // The outer gate holds the first frame's continuation; the inner
            // one sees only the replacement's while the original is withheld.
            let (client, second) = Client::connect(&browser).await?.with_held_command("Fetch.continueRequest", |_| {});
            let (client, first) = client.with_held_command("Fetch.continueRequest", move |method| {
                if method == "Fetch.continueRequest" { signal.notify_one(); }
            });
            let storage = Arc::new(StorageState::install_with_client(client, &page, None, &site.origin).await?);
            let tabs = Tabs::install(&page, storage, &Default::default(), None, false, Policy::new(&[], &[rule])?).await?;
            page.goto(site.origin.as_str()).await?;
            let replace = |index| format!(r#"document.body.innerHTML = '<iframe src="{child}/frame{index}"></iframe>'; true"#);
            page.evaluate(replace(1)).await?;
            tokio::time::timeout(Duration::from_secs(30), paused.notified()).await?;
            let mut confirmation = std::pin::pin!(tabs.confirm_capture(None));
            ensure!(tokio::time::timeout(Duration::from_millis(100), confirmation.as_mut()).await.is_err());
            page.evaluate(replace(2)).await?;
            tokio::time::timeout(Duration::from_secs(30), paused.notified()).await?;
            first.send(Ok(())).map_err(|_| anyhow!("old frame not held"))?;
            ensure!(tokio::time::timeout(Duration::from_millis(100), confirmation.as_mut()).await.is_err(),
                "capture missed replacement listener");
            second.send(Err(anyhow!("CDP command failed: rejected continuation"))).map_err(|_| anyhow!("replacement not held"))?;
            ensure!(confirmation.await.unwrap_err().to_string().contains("request override"));
            Ok(())
        }.await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and loopback popups"]
    async fn protected_popup_detach_and_overflow_survive_listener_removal() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::Response;

        let site = Site::new(|request| {
            let _ = request.respond(Response::from_string("opener"));
        })?;
        let (mut browser, handler, directory) =
            launch_browser("popup-loss", Default::default()).await?;
        let result: Result<()> = async {
            #[derive(Clone, Copy, Debug, PartialEq)]
            enum End {
                Close,
                Detach,
                Overflow,
            }
            for overrides in [true, false] {
                for end in [End::Close, End::Detach, End::Overflow] {
                    let page = browser.new_page("about:blank").await?;
                    let client = Client::connect(&browser).await?;
                    let (tracker, probe) = if !overrides && end != End::Close {
                        let started = Arc::new(tokio::sync::Notify::new());
                        let signal = started.clone();
                        let (tracker, release) =
                            client
                                .clone()
                                .with_held_command("Target.getTargets", move |method| {
                                    if method == "Target.getTargets" {
                                        signal.notify_one();
                                    }
                                });
                        (tracker, Some((started, release)))
                    } else {
                        (client.clone(), None)
                    };
                    let storage = Arc::new(
                        StorageState::install_with_client(tracker, &page, None, &site.origin)
                            .await?,
                    );
                    let policy = if overrides {
                        let rule = serde_json::from_value(
                            json!({"from":site.origin,"headers":{"Referer":null}}),
                        )?;
                        Policy::new(&[], &[rule])?
                    } else {
                        Policy::new(
                            &[crate::types::BasicAuth {
                                origin: site.origin.clone(),
                                username: "user".into(),
                                password: "pass".into(),
                            }],
                            &[],
                        )?
                    };
                    let original = policy
                        .install_with_client(client.clone(), &page)
                        .await?
                        .unwrap();
                    let mut tabs =
                        Tabs::install(&page, storage, &Default::default(), None, false, policy)
                            .await?;
                    page.goto(site.origin.as_str()).await?;
                    page.evaluate("setTimeout(() => window.open('about:blank'), 0); true")
                        .await?;
                    let (target, session) = tokio::time::timeout(Duration::from_secs(30), async {
                        loop {
                            tabs.check().await?;
                            if let Some(pair) = tabs.state.lock().await.prepared.iter().find_map(
                                |(target, listener)| {
                                    listener
                                        .as_ref()
                                        .map(|listener| (target.clone(), listener.session.clone()))
                                },
                            ) {
                                return Ok::<_, anyhow::Error>(pair);
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await??;
                    if end == End::Close {
                        // A second CDP session detaching from this target must
                        // not retire the session that actually owns Fetch.
                        let other = client.attach(&target).await?;
                        client
                            .call(None, "Target.detachFromTarget", json!({"sessionId":other}))
                            .await?;
                        tabs.confirm_capture(Some(&original)).await?;
                        ensure!(tabs.state.lock().await.prepared.contains_key(&target));
                    } else if end == End::Overflow {
                        tabs.protected_setups.as_ref().unwrap().wait().await?;
                        client.overflow_request_queue(&session);
                        let state = tabs.state.lock().await;
                        ensure!(
                            state.prepared[&target].as_ref().unwrap().check().is_err(),
                            "overflow must be visible before the listener runs again"
                        );
                        if !overrides {
                            ensure!(
                                !tabs.capture_ready(&state)?,
                                "accepted the opener after a post-checkpoint loss"
                            );
                        }
                    }
                    if end == End::Detach {
                        client
                            .call(
                                None,
                                "Target.detachFromTarget",
                                json!({"sessionId":session.as_ref()}),
                            )
                            .await?;
                    } else if end == End::Close {
                        client
                            .call(None, "Target.closeTarget", json!({"targetId":target}))
                            .await?;
                    }
                    if let Some((started, release)) = probe {
                        tokio::time::timeout(Duration::from_secs(30), started.notified()).await?;
                        // Simulate the final health check after an earlier checkpoint:
                        // the tracker is still asking Chromium whether the popup exists.
                        tabs.active = target.clone();
                        ensure!(
                            tabs.check().await.is_err(),
                            "accepted the selected popup during {end:?} cleanup"
                        );
                        tabs.active = tabs.original.clone();
                        tabs.check().await?;
                        {
                            let state = tabs.state.lock().await;
                            ensure!(
                                !tabs.capture_ready(&state)?,
                                "accepted the opener before confirming {end:?} cleanup"
                            );
                        }
                        release
                            .send(Ok(()))
                            .map_err(|_| anyhow!("target probe not held"))?;
                    }
                    tokio::time::timeout(Duration::from_secs(30), async {
                        while tabs.state.lock().await.prepared.contains_key(&target) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await?;
                    let confirmed = tabs.confirm_capture(Some(&original)).await;
                    ensure!(
                        confirmed.is_err() == (overrides && end != End::Close),
                        "wrong outcome for {end:?}, overrides={overrides}: {confirmed:?}"
                    );
                    if overrides && end == End::Overflow {
                        ensure!(confirmed.unwrap_err().to_string().contains("overflow"));
                        ensure!(original.check().is_err());
                    } else {
                        original.check()?;
                    }
                    if end != End::Close {
                        tokio::time::timeout(Duration::from_secs(5), async {
                            while !popup_is_gone(&client, &target).await? {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            Ok::<_, anyhow::Error>(())
                        })
                        .await??;
                    }
                    page.close().await?;
                }
            }
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and a loopback popup"]
    async fn child_continuation_errors_survive_popup_removal() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::{Header, Response};

        let site = Site::new(|request| {
            let mut response = Response::from_string("<link rel=icon href='data:,'><body>fixture");
            if request.url() == "/auth" {
                response = response.with_status_code(401).with_header(
                    Header::from_bytes("WWW-Authenticate", "Basic realm=\"fixture\"").unwrap(),
                );
            }
            let _ = request.respond(
                response.with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
            );
        })?;
        let (mut browser, handler, directory) =
            launch_browser("child-continuation", Default::default()).await?;
        let result: Result<()> = async {
            for (method, path, close_before_delivery, overrides) in [
                ("Fetch.continueRequest", "/unmatched", true, false),
                ("Fetch.continueWithAuth", "/auth", true, false),
                ("Fetch.continueRequest", "/unmatched", true, true),
                ("Fetch.continueWithAuth", "/auth", true, true),
                ("Fetch.continueRequest", "/unmatched", false, true),
                ("Fetch.continueWithAuth", "/auth", false, true),
            ] {
                let page = browser.new_page("about:blank").await?;
                let observer = Client::connect(&browser).await?;
                let (client, received, release) =
                    observer.clone().with_held_reply(method, |params| {
                        // Force a real protocol rejection, not a canceled interception ID.
                        params["requestId"] = Value::Null;
                    });
                let storage = Arc::new(
                    StorageState::install_with_client(client, &page, None, &site.origin).await?,
                );
                let rules = [serde_json::from_value(
                    json!({"from":format!("{}/other",site.origin),"headers":{"Referer":null}}),
                )?];
                let policy = Policy::new(
                    &[crate::types::BasicAuth {
                        origin: site.origin.clone(),
                        username: "user".into(),
                        password: "pass".into(),
                    }],
                    if overrides { &rules } else { &[] },
                )?;
                let original = policy
                    .install_with_client(observer.clone(), &page)
                    .await?
                    .unwrap();
                let mut tabs =
                    Tabs::install(&page, storage, &Default::default(), None, false, policy).await?;
                page.goto(site.origin.as_str()).await?;
                page.evaluate(
                    "setTimeout(() => window.child = window.open('about:blank'), 0); true",
                )
                .await?;
                let target = tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        if let Some(target) = tabs
                            .state
                            .lock()
                            .await
                            .prepared
                            .keys()
                            .find(|id| **id != tabs.original)
                            .cloned()
                        {
                            break target;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                tabs.active = target.clone();
                page.evaluate(format!("window.child.location = '{path}'; true"))
                    .await?;
                ensure!(
                    !tokio::time::timeout(Duration::from_secs(30), received).await??,
                    "expected Chromium to reject {method}"
                );
                if close_before_delivery {
                    // Close from outside the Fetch listener while its reply is withheld.
                    observer
                        .call(None, "Target.closeTarget", json!({"targetId":target}))
                        .await?;
                } else {
                    release.send(()).map_err(|_| anyhow!("reply not held"))?;
                }
                tokio::time::timeout(Duration::from_secs(30), async {
                    while tabs.state.lock().await.prepared.contains_key(&target)
                        || !popup_is_gone(&observer, &target).await?
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .await??;
                ensure!(
                    tabs.check().await.is_err(),
                    "lost {method} failure after popup removal"
                );
                let error = tabs
                    .confirm_capture(Some(&original))
                    .await
                    .err()
                    .ok_or_else(|| anyhow!("lost selected popup {method} failure after removal"))?;
                ensure!(!error.to_string().contains("CDP command failed"));
                tabs.active = tabs.original.clone();
                ensure!(original.check().is_err() == overrides);
                ensure!(tabs.confirm_capture(Some(&original)).await.is_err() == overrides);
                page.close().await?;
            }
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and a loopback popup"]
    async fn basic_auth_popup_failures_are_contained_to_the_affected_tab() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tiny_http::Response;

        let site = Site::new(|request| {
            let _ = request.respond(Response::from_string("fixture"));
        })?;
        let policy = Policy::new(
            &[crate::types::BasicAuth {
                origin: site.origin.clone(),
                username: "user".into(),
                password: "pass".into(),
            }],
            &[],
        )?;
        let (mut browser, handler, directory) =
            launch_browser("auth-child", Default::default()).await?;
        let result: Result<()> = async {
            enum Failure {
                Setup,
                DetachedAfterClose,
                GoneBeforeClose,
                CloseDenied,
                Listener,
                ListenerCloseDenied,
                SelectedRejected,
                SelectedClosed,
                SelectedSucceeded,
            }
            for failure in [
                Failure::Setup,
                Failure::DetachedAfterClose,
                Failure::GoneBeforeClose,
                Failure::CloseDenied,
                Failure::Listener,
                Failure::ListenerCloseDenied,
                Failure::SelectedRejected,
                Failure::SelectedClosed,
                Failure::SelectedSucceeded,
            ] {
                let selected = matches!(
                    failure,
                    Failure::SelectedRejected
                        | Failure::SelectedClosed
                        | Failure::SelectedSucceeded
                );
                let during_setup = !selected
                    && !matches!(failure, Failure::Listener | Failure::ListenerCloseDenied);
                let disappears = matches!(failure, Failure::GoneBeforeClose);
                let denied = matches!(failure, Failure::CloseDenied | Failure::ListenerCloseDenied);
                let page = browser.new_page("about:blank").await?;
                let method = if during_setup {
                    "Emulation.setTouchEmulationEnabled"
                } else {
                    "Fetch.continueRequest"
                };
                let enabled = Arc::new(AtomicBool::new(false));
                let resumed = Arc::new(AtomicUsize::new(0));
                let closed = Arc::new(AtomicBool::new(false));
                let (enable, resume, close) = (enabled.clone(), resumed.clone(), closed.clone());
                let held = Arc::new(tokio::sync::Notify::new());
                let waiting = held.clone();
                let observer = Client::connect(&browser).await?;
                let (client, reject) =
                    observer
                        .clone()
                        .with_held_command(method, move |name| match name {
                            "Fetch.enable" => enable.store(true, Ordering::SeqCst),
                            "Runtime.runIfWaitingForDebugger" => {
                                resume.fetch_add(1, Ordering::SeqCst);
                            }
                            "Target.closeTarget" => close.store(true, Ordering::SeqCst),
                            name if name == method => waiting.notify_one(),
                            _ => {}
                        });
                let (client, hold_close) =
                    if disappears || denied || matches!(failure, Failure::Listener) {
                        let started = Arc::new(tokio::sync::Notify::new());
                        let signal = started.clone();
                        let (client, release) =
                            client.with_held_command("Target.closeTarget", move |name| {
                                if name == "Target.closeTarget" {
                                    signal.notify_one();
                                }
                            });
                        (client, Some((started, release)))
                    } else {
                        (client, None)
                    };
                let storage = Arc::new(
                    StorageState::install_with_client(client.clone(), &page, None, &site.origin)
                        .await?,
                );
                let mut tabs = Tabs::install(
                    &page,
                    storage,
                    &Default::default(),
                    None,
                    false,
                    policy.clone(),
                )
                .await?;
                page.goto(site.origin.as_str()).await?;
                page.evaluate(
                    "setTimeout(() => window.child = window.open('about:blank'), 0); true",
                )
                .await?;
                if !during_setup {
                    tokio::time::timeout(Duration::from_secs(30), async {
                        while tabs.state.lock().await.prepared.len() < 2 {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await?;
                    page.evaluate(format!("window.child.location = '{}'; true", site.origin))
                        .await?;
                    tokio::time::timeout(Duration::from_secs(30), held.notified()).await?;
                    // A healthy background request must not hold up the opener.
                    tabs.confirm_capture(None).await?;
                }
                if selected {
                    tabs.active = tabs
                        .state
                        .lock()
                        .await
                        .prepared
                        .keys()
                        .find(|id| **id != tabs.original)
                        .unwrap()
                        .clone();
                    {
                        let mut confirmation = std::pin::pin!(tabs.confirm_capture(None));
                        ensure!(
                            tokio::time::timeout(Duration::from_millis(100), confirmation.as_mut())
                                .await
                                .is_err(),
                            "confirmed the selected popup before its continuation finished"
                        );
                        if matches!(failure, Failure::SelectedClosed) {
                            observer
                                .call(None, "Target.closeTarget", json!({"targetId":tabs.active}))
                                .await?;
                        } else {
                            let response = if matches!(failure, Failure::SelectedRejected) {
                                Err(anyhow!("CDP command failed: rejected continuation"))
                            } else {
                                Ok(())
                            };
                            reject
                                .send(response)
                                .map_err(|_| anyhow!("continuation not held"))?;
                        }
                        ensure!(
                            confirmation.await.is_ok()
                                == matches!(failure, Failure::SelectedSucceeded),
                            "wrong selected popup outcome"
                        );
                    }
                    tabs.active = tabs.original.clone();
                    tabs.confirm_capture(None).await?;
                    page.close().await?;
                    continue;
                }
                if matches!(failure, Failure::DetachedAfterClose) {
                    tokio::time::timeout(Duration::from_secs(30), held.notified()).await?;
                    let target = tabs
                        .state
                        .lock()
                        .await
                        .owned
                        .keys()
                        .find(|id| **id != tabs.original)
                        .unwrap()
                        .clone();
                    observer
                        .call(None, "Target.closeTarget", json!({"targetId":target}))
                        .await?;
                    tokio::time::timeout(Duration::from_secs(30), async {
                        while !popup_is_gone(&observer, &target).await? {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        Ok::<_, anyhow::Error>(())
                    })
                    .await??;
                    reject
                        .send(Err(anyhow!(
                            "CDP command failed: Session with given id not found."
                        )))
                        .map_err(|_| anyhow!("setup command was not held"))?;
                    tabs.confirm_capture(None).await?;
                    ensure!(
                        !closed.load(Ordering::SeqCst),
                        "tried to close an already absent popup"
                    );
                    page.close().await?;
                    continue;
                }
                reject
                    .send(Err(anyhow!("CDP command failed: rejected {method}")))
                    .map_err(|_| anyhow!("setup command was not held"))?;
                if let Some((started, release)) = hold_close {
                    tokio::time::timeout(Duration::from_secs(30), started.notified()).await?;
                    let mut confirmation = std::pin::pin!(tabs.confirm_capture(None));
                    let premature =
                        tokio::time::timeout(Duration::from_millis(100), confirmation.as_mut())
                            .await
                            .is_ok();
                    ensure!(
                        !premature,
                        "confirmed the Basic Auth opener before cleanup finished"
                    );
                    if denied {
                        release
                            .send(Err(anyhow!("close rejected")))
                            .map_err(|_| anyhow!("close was not held"))?;
                        ensure!(confirmation.await.is_err(), "ignored an unconfirmed close");
                        page.close().await?;
                        continue;
                    }
                    if disappears {
                        let target = tabs
                            .state
                            .lock()
                            .await
                            .errors
                            .keys()
                            .next()
                            .unwrap()
                            .clone();
                        let (denied, reject_close) = observer
                            .clone()
                            .with_held_command("Target.closeTarget", |_| {});
                        reject_close.send(Err(anyhow!("close rejected"))).unwrap();
                        ensure!(
                            close_failed_popup(&denied, &target, tabs.timeout)
                                .await
                                .is_err(),
                            "ignored a rejected close for a still-live popup"
                        );
                        let mut events = observer.subscribe();
                        observer
                            .call(None, "Target.closeTarget", json!({"targetId":target}))
                            .await?;
                        tokio::time::timeout(Duration::from_secs(30), async {
                            loop {
                                let event = events.recv().await?;
                                if event.method == "Target.targetDestroyed"
                                    && event.params["targetId"] == target
                                {
                                    return Ok::<_, anyhow::Error>(());
                                }
                            }
                        })
                        .await??;
                    }
                    release
                        .send(Ok(()))
                        .map_err(|_| anyhow!("close was not held"))?;
                    confirmation.await?;
                    // A later popup must still be processed by the same tracker.
                    page.evaluate("setTimeout(() => window.open('about:blank'), 0); true")
                        .await?;
                    tokio::time::timeout(Duration::from_secs(30), async {
                        while tabs.state.lock().await.prepared.len() < 2 {
                            tabs.check().await?;
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        Ok::<_, anyhow::Error>(())
                    })
                    .await??;
                }
                let target = tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        let state = tabs.state.lock().await;
                        if let Some(target) = state.errors.keys().next()
                            && (closed.load(Ordering::SeqCst) || resumed.load(Ordering::SeqCst) > 1)
                        {
                            break target.clone();
                        }
                        drop(state);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                client.call(None, "Target.getTargets", json!({})).await?;
                ensure!(enabled.load(Ordering::SeqCst));
                if during_setup {
                    ensure!(
                        closed.load(Ordering::SeqCst),
                        "left a failed popup with Fetch enabled"
                    );
                    ensure!(
                        resumed.load(Ordering::SeqCst) == if disappears { 2 } else { 1 },
                        "resumed the popup again after failure"
                    );
                }
                tabs.confirm_capture(None).await?;
                ensure!(
                    closed.load(Ordering::SeqCst),
                    "the opener passed while the stopped popup remained open"
                );
                ensure!(popup_is_gone(&observer, &target).await?);
                tabs.active = target;
                ensure!(
                    tabs.check().await.is_err(),
                    "ignored unhealthy active popup"
                );
                page.close().await?;
            }
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium; run regressify install"]
    async fn blank_links_noopener_and_window_open_select_real_tabs() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::{Header, Response};

        let destination = Site::new(|request| {
            let _ = request.respond(Response::from_string(
                "<script>window.firstWidth = innerWidth;</script><body><button id='ready'>Ready</button></body>"
            ).with_header(Header::from_bytes("Content-Type", "text/html").unwrap()));
        })?;
        let destination_url = destination.origin.clone();
        let site = Site::new(move |request| {
            let _ = request.respond(Response::from_string(format!(r#"<body>
                <a id="blank" href="{destination_url}/quote?via=blank" target="_blank">Blank link</a>
                <a id="noopener" href="{destination_url}/quote?via=noopener" target="_blank" rel="noopener">No opener</a>
                <button id="script" onclick="const popup = window.open('about:blank'); setTimeout(() => popup.location.href = '{destination_url}/quote?via=script', 150)">Open</button>
                </body>"#)).with_header(Header::from_bytes("Content-Type", "text/html").unwrap()));
        })?;
        let (mut browser, handler, directory) = launch_browser(
            "tabs",
            super::super::browsers::LaunchOptions {
                viewport: Some((420, 240)),
                ..Default::default()
            },
        )
        .await?;
        let result: Result<()> = async {
            let page = browser.new_page("about:blank").await?;
            // Success paths keep the default budget; popup loads are slow under parallel load.
            let config = ResolvedConfig::default();
            let viewport = ViewportDef {
                label: "popup".into(),
                width: 420,
                height: 240,
            };
            let storage =
                Arc::new(StorageState::install(&browser, &page, None, &site.origin).await?);
            let mut tabs = Tabs::install(
                &page,
                storage,
                &config,
                Some(&viewport),
                false,
                Policy::default(),
            )
            .await?;
            page.goto(site.origin.as_str()).await?;
            for kind in ["blank", "noopener", "script"] {
                page.find_element(format!("#{kind}")).await?.click().await?;
                let action = SwitchTabAction {
                    switch_tab: TabTarget::New,
                    url: Some(format!("**/quote?via={kind}")),
                    viewport_names: None,
                };
                let (popup, _, first_visit) = tabs.switch(&browser, &action, &[]).await?;
                ensure!(
                    first_visit && popup.target_id() != page.target_id(),
                    "did not select the popup"
                );
                let width: u32 = popup.evaluate("window.firstWidth").await?.into_value()?;
                ensure!(
                    width == viewport.width,
                    "viewport was applied after popup scripts ran: {width}"
                );
                if kind != "script" {
                    let no_opener: bool = popup
                        .evaluate("window.opener === null")
                        .await?
                        .into_value()?;
                    ensure!(
                        no_opener,
                        "target=_blank or noopener semantics were changed"
                    );
                }
                let (original, _, first_visit) = tabs
                    .switch(
                        &browser,
                        &SwitchTabAction {
                            switch_tab: TabTarget::Previous,
                            url: None,
                            viewport_names: None,
                        },
                        &[],
                    )
                    .await?;
                ensure!(
                    !first_visit && original.target_id() == page.target_id(),
                    "previous did not restore the original tab"
                );
                popup.close().await?;
            }
            tabs.check().await?;
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium; run regressify install"]
    async fn tab_selection_filters_redirects_and_preserves_nested_history() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::{Header, Response, StatusCode};
        let frame_site = Site::new(|request| {
            let _ = request.respond(
                Response::from_string(
                    "<a id='nested' href='/nested' target='_blank'>Nested popup</a>",
                )
                .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
            );
        })?;
        let frame_origin = frame_site.origin.replace("127.0.0.1", "localhost");
        let iframe_origin = frame_origin.clone();
        let site = Site::new(move |request| {
            let response = if let Some(name) = request.url().strip_prefix("/redirect?") {
                Response::from_string("")
                    .with_status_code(StatusCode(302))
                    .with_header(
                        Header::from_bytes("Location", format!("/quote?tab={name}#ready")).unwrap(),
                    )
            } else {
                Response::from_string(format!(
                    r#"<button id="both" onclick="window.open('/redirect?first'); window.open('/redirect?second')">Open both</button>
                    <iframe id="child-frame" src="{iframe_origin}/frame"></iframe>"#
                ))
            };
            let _ = request.respond(
                response.with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
            );
        })?;
        let (mut browser, handler, directory) =
            launch_browser("tab-history", Default::default()).await?;
        let result: Result<()> = async {
            let page = browser.new_page("about:blank").await?;
            // Success paths keep the default budget; popup loads are slow under parallel load.
            let config = ResolvedConfig::default();
            let storage =
                Arc::new(StorageState::install(&browser, &page, None, &site.origin).await?);
            let mut tabs = Tabs::install(
                &page,
                storage.clone(),
                &config,
                None,
                false,
                Policy::default(),
            )
            .await?;
            page.goto(site.origin.as_str()).await?;
            page.find_element("#both").await?.click().await?;
            tokio::time::timeout(Duration::from_millis(config.element_timeout_ms), async {
                loop {
                    let response = tabs
                        .client
                        .call(None, "Target.getTargets", json!({}))
                        .await?;
                    if new_tab_candidates(
                        response["targetInfos"].as_array().unwrap(),
                        &tabs.active,
                        &tabs.visited,
                        None,
                    )
                    .len()
                        == 2
                    {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await??;
            let ambiguous = tabs
                .switch(
                    &browser,
                    &SwitchTabAction {
                        switch_tab: TabTarget::New,
                        url: None,
                        viewport_names: None,
                    },
                    &[],
                )
                .await
                .err()
                .expect("multiple matching tabs must not be chosen arbitrarily");
            ensure!(
                ambiguous.to_string().contains("More than one"),
                "wrong ambiguity error: {ambiguous}"
            );
            ensure!(
                tabs.active == page.target_id().as_ref(),
                "ambiguous selection changed the active tab"
            );
            let replacements = [serde_json::from_value::<UrlReplacement>(json!({
                "ref": "https://reference.invalid", "test": site.origin
            }))?];
            let (popup, runtime, _) = tabs
                .switch(
                    &browser,
                    &SwitchTabAction {
                        switch_tab: TabTarget::New,
                        url: Some("https://reference.invalid/quote?tab=first#ready".into()),
                        viewport_names: None,
                    },
                    &replacements,
                )
                .await?;
            let suite = crate::types::TestSuite::default();
            let scenario = crate::types::TestScenario::default();
            super::super::test_action::exec_test_action(
                super::super::test_action::ActionExecutionContext {
                    page: &popup,
                    runtime: &runtime,
                    storage: &storage,
                    test_suite: &suite,
                    scenario: &scenario,
                    config: &config,
                    url_replacements: &[],
                    viewport_label: None,
                    log_prefix: "nested-tab",
                },
                &crate::types::TestAction::Click(crate::types::ClickAction {
                    click: "#nested".into(),
                    frame: Some(crate::types::Frame::Single("#child-frame".into())),
                    viewport_names: None,
                    ..Default::default()
                }),
            )
            .await?;
            let (nested, nested_runtime, _) = tabs
                .switch(
                    &browser,
                    &SwitchTabAction {
                        switch_tab: TabTarget::New,
                        url: Some(format!("{frame_origin}/nested")),
                        viewport_names: None,
                    },
                    &[],
                )
                .await?;
            ensure!(
                nested.target_id() != popup.target_id(),
                "iframe link did not select a nested popup"
            );
            let close_action = CloseTabAction {
                close_tab: CloseTabTarget::Current,
                viewport_names: None,
            };
            let (previous, _, _) = tabs
                .close(
                    &browser,
                    &nested_runtime,
                    &TestAction::CloseTab(close_action.clone()),
                    &close_action,
                )
                .await?
                .expect("closing nested popup should return to opener");
            ensure!(
                previous.target_id() == popup.target_id(),
                "nested closeTab did not return to the opener"
            );
            let (original, _, _) = tabs
                .switch(
                    &browser,
                    &SwitchTabAction {
                        switch_tab: TabTarget::Original,
                        url: None,
                        viewport_names: None,
                    },
                    &[],
                )
                .await?;
            ensure!(
                original.target_id() == page.target_id(),
                "original did not select the initial scenario page"
            );
            let (previous, _, _) = tabs
                .switch(
                    &browser,
                    &SwitchTabAction {
                        switch_tab: TabTarget::Previous,
                        url: None,
                        viewport_names: None,
                    },
                    &[],
                )
                .await?;
            ensure!(
                previous.target_id() == popup.target_id(),
                "switching to original lost the prior selection"
            );
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium; run regressify install"]
    async fn missing_unrelated_and_closed_tabs_fail_without_switching() -> Result<()> {
        use super::super::browser_tests::launch_browser;
        let (mut browser, handler, directory) =
            launch_browser("tab-errors", Default::default()).await?;
        let result: Result<()> = async {
            let page = browser.new_page("about:blank").await?;
            let config = ResolvedConfig {
                element_timeout_ms: 300,
                ..Default::default()
            };
            let storage = Arc::new(
                StorageState::install(&browser, &page, None, "https://example.test").await?,
            );
            let mut tabs =
                Tabs::install(&page, storage, &config, None, false, Policy::default()).await?;
            let original_id = tabs.active.clone();
            let unrelated = browser.new_page("about:blank").await?;
            for action in [
                SwitchTabAction {
                    switch_tab: TabTarget::New,
                    url: None,
                    viewport_names: None,
                },
                SwitchTabAction {
                    switch_tab: TabTarget::Previous,
                    url: None,
                    viewport_names: None,
                },
                SwitchTabAction {
                    switch_tab: TabTarget::Original,
                    url: Some("**/quote".into()),
                    viewport_names: None,
                },
                SwitchTabAction {
                    switch_tab: TabTarget::New,
                    url: Some("{".into()),
                    viewport_names: None,
                },
            ] {
                ensure!(
                    tabs.switch(&browser, &action, &[]).await.is_err(),
                    "invalid tab switch succeeded"
                );
                ensure!(
                    tabs.active == original_id,
                    "failed tab switch changed the active tab"
                );
            }
            let original_runtime = Runtime::new(&browser, &page).await?;
            let close_original = CloseTabAction {
                close_tab: CloseTabTarget::Current,
                viewport_names: None,
            };
            ensure!(
                tabs.close(
                    &browser,
                    &original_runtime,
                    &TestAction::CloseTab(close_original.clone()),
                    &close_original
                )
                .await
                .is_err(),
                "closing original tab must fail"
            );
            page.close().await?;
            let error = tabs
                .switch(
                    &browser,
                    &SwitchTabAction {
                        switch_tab: TabTarget::Original,
                        url: None,
                        viewport_names: None,
                    },
                    &[],
                )
                .await
                .err()
                .expect("closed original tab must fail");
            ensure!(
                error.to_string().contains("closed"),
                "wrong closed-tab error: {error}"
            );
            unrelated.close().await?;
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }
}
