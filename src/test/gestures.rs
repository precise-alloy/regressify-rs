use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use chromiumoxide::{
    Command,
    cdp::browser_protocol::input::{
        CancelDraggingParams, DispatchDragEventParams, DispatchDragEventType,
        DispatchMouseEventParams, DispatchMouseEventType, DispatchTouchEventParams,
        DispatchTouchEventType, DragData, MouseButton, SetInterceptDragsParams, TouchPoint,
    },
};
use serde_json::{Value, json};

use crate::diagnostics::record::SafeValue;
use crate::types::{
    ActionPoint, ClickAction, DragAction, DragMode, DropFilesAction, HoverAction, PinchAction,
    PointerButton, PointerModifier, WaitAction, WaitState, WheelAction,
};

use super::{
    actionability::{self, ActionabilityConfig, PointSample, cdp_with_timeout},
    cdp::{Client, Event},
    keyboard::{key_event, parse_press_key},
    runtime::Target,
};

#[derive(Clone)]
struct CleanupCommand {
    method: &'static str,
    params: Value,
}

fn command_data<C: Command>(command: C) -> Result<CleanupCommand> {
    let std::borrow::Cow::Borrowed(method) = command.identifier() else {
        anyhow::bail!("CDP input command identifier must be static");
    };
    let mut params = serde_json::to_value(command)?;
    // The pinned bindings omit empty arrays that CDP still requires for end/drop events.
    if method == DispatchTouchEventParams::IDENTIFIER && params.get("touchPoints").is_none() {
        params["touchPoints"] = json!([]);
    }
    if method == DispatchDragEventParams::IDENTIFIER && params["data"].get("items").is_none() {
        params["data"]["items"] = json!([]);
    }
    Ok(CleanupCommand { method, params })
}

pub(super) struct InputGuard {
    client: Client,
    session: String,
    timeout: Duration,
    cleanup: Vec<Option<CleanupCommand>>,
}

impl InputGuard {
    pub fn new(target: &Target, config: &ActionabilityConfig) -> Self {
        let (client, session) = target.input_connection();
        Self {
            client,
            session,
            timeout: Duration::from_millis(config.actionability_timeout_ms),
            cleanup: Vec::new(),
        }
    }

    pub fn release_on_exit<C: Command>(&mut self, command: C) -> Result<usize> {
        let index = self.cleanup.len();
        self.cleanup.push(Some(command_data(command)?));
        Ok(index)
    }

    pub fn released(&mut self, index: usize) {
        self.cleanup[index] = None;
    }

    pub async fn send<C: Command>(&self, command: C) -> Result<()> {
        let command = command_data(command)?;
        self.client
            .call_with_timeout(
                Some(&self.session),
                command.method,
                command.params,
                self.timeout,
            )
            .await?;
        Ok(())
    }

    pub async fn finish(mut self, result: Result<()>) -> Result<()> {
        let mut failure = None;
        while let Some(command) = self.cleanup.last().cloned() {
            let Some(command) = command else {
                self.cleanup.pop();
                continue;
            };
            if let Err(error) = self
                .client
                .call_with_timeout(
                    Some(&self.session),
                    command.method,
                    command.params,
                    self.timeout,
                )
                .await
            {
                failure.get_or_insert(error);
            }
            self.cleanup.pop();
        }
        match (result, failure) {
            (result, None) => result,
            (Ok(()), Some(error)) => Err(error.context("Failed to release browser input state")),
            (Err(error), Some(cleanup)) => {
                Err(error.context(format!("Browser input cleanup also failed: {cleanup}")))
            }
        }
    }
}

impl Drop for InputGuard {
    fn drop(&mut self) {
        let commands: Vec<_> = self.cleanup.drain(..).rev().flatten().collect();
        if commands.is_empty() {
            return;
        }
        // Scenario cancellation drops the gesture future. Release owned input even on that path.
        let client = self.client.clone();
        let session = self.session.clone();
        let timeout = self.timeout.min(Duration::from_secs(3));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                for command in commands {
                    if client
                        .call_with_timeout(Some(&session), command.method, command.params, timeout)
                        .await
                        .is_err()
                    {
                        crate::progress::scenario_log!(
                            "WARNING: cancelled browser interaction could not release input state"
                        );
                    }
                }
            });
        } else {
            crate::progress::scenario_log!(
                "WARNING: browser input cleanup requires a running async runtime"
            );
        }
    }
}

fn modifier_mask(modifiers: Option<&[PointerModifier]>) -> i64 {
    modifiers
        .unwrap_or_default()
        .iter()
        .fold(0, |mask, modifier| {
            mask | match modifier {
                PointerModifier::Alt => 1,
                PointerModifier::Control => 2,
                PointerModifier::Meta => 4,
                PointerModifier::Shift => 8,
                PointerModifier::ControlOrMeta => {
                    if cfg!(target_os = "macos") {
                        4
                    } else {
                        2
                    }
                }
            }
        })
}

async fn hold_modifiers(
    guard: &mut InputGuard,
    modifiers: Option<&[PointerModifier]>,
) -> Result<i64> {
    let mask = modifier_mask(modifiers);
    let mut held = 0;
    for (name, bit) in [("Alt", 1), ("Control", 2), ("Meta", 4), ("Shift", 8)] {
        if mask & bit != 0 {
            let stroke = parse_press_key(name)?;
            guard.release_on_exit(key_event(&stroke, held, false)?)?;
            held |= bit;
            guard.send(key_event(&stroke, held, true)?).await?;
        }
    }
    Ok(mask)
}

fn mouse(
    kind: DispatchMouseEventType,
    point: ActionPoint,
    button: PointerButton,
    pressed: bool,
    count: i64,
    modifiers: i64,
) -> Result<DispatchMouseEventParams> {
    let (button, bit) = match button {
        PointerButton::Left => (MouseButton::Left, 1),
        PointerButton::Middle => (MouseButton::Middle, 4),
        PointerButton::Right => (MouseButton::Right, 2),
    };
    DispatchMouseEventParams::builder()
        .r#type(kind)
        .x(point.x)
        .y(point.y)
        .button(button)
        .buttons(if pressed { bit } else { 0 })
        .click_count(count)
        .modifiers(modifiers)
        .build()
        .map_err(anyhow::Error::msg)
}

async fn point(
    target: &Target,
    selector: &str,
    position: Option<ActionPoint>,
    prepare: bool,
    config: &ActionabilityConfig,
) -> Result<ActionPoint> {
    let info = if prepare {
        actionability::ensure_actionable_at(target, selector, &None, position, config).await?
    } else {
        actionability::current_actionable_point(target, selector, position, None, config).await?
    };
    Ok(info.position())
}

async fn offset_end(
    target: &Target,
    start: ActionPoint,
    offset: ActionPoint,
    config: &ActionabilityConfig,
) -> Result<ActionPoint> {
    let frame = cdp_with_timeout(
        Duration::from_millis(config.actionability_timeout_ms),
        "projecting gesture endpoint",
        target.frame_offset(),
    )
    .await?;
    let end = ActionPoint {
        x: start.x + offset.x,
        y: start.y + offset.y,
    };
    ensure!(
        end.x.is_finite() && end.y.is_finite(),
        "Gesture endpoint must be finite"
    );
    let (x, y) = (end.x - frame.0, end.y - frame.1);
    let visible: bool = cdp_with_timeout(
        Duration::from_millis(config.actionability_timeout_ms),
        "checking gesture endpoint",
        target.evaluate(format!(
            "({x} >= 0 && {y} >= 0 && {x} < innerWidth && {y} < innerHeight)"
        )),
    )
    .await?
    .into_value()?;
    ensure!(
        visible,
        "Gesture endpoint is outside the selected document's viewport"
    );
    cdp_with_timeout(
        Duration::from_millis(config.actionability_timeout_ms),
        "checking gesture endpoint frame coverage",
        target.check_frame_coverage(x, y),
    )
    .await?;
    Ok(end)
}

fn path_point(start: ActionPoint, end: ActionPoint, step: u64, steps: u64) -> ActionPoint {
    let fraction = step as f64 / steps as f64;
    ActionPoint {
        x: start.x + (end.x - start.x) * fraction,
        y: start.y + (end.y - start.y) * fraction,
    }
}

pub(super) enum Approach {
    Hover(i64),
    BeforeInput(i64),
}

// Subtracting the combined frame offset and adding each fractional offset
// back separately can round a verified hit to an adjacent floating-point value.
fn same_pointer_point(a: ActionPoint, b: ActionPoint) -> bool {
    (a.x - b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6
}

/// Remember actual entry in the isolated world. A post-move miss alone cannot
/// distinguish a hover preview from a pointer that hit an unrelated overlay.
async fn watch_hover(
    target: &Target,
    selector: &str,
    deadline: tokio::time::Instant,
) -> Result<()> {
    let script = format!(
        r#"(() => {{
        const element = document.querySelector({});
        if (!element) throw new Error('Hover target disappeared');
        const probe = globalThis.__regressifyHover = {{ entered: false }};
        const options = {{capture:true, once:true, signal:AbortSignal.timeout({})}};
        const observe = event => {{
            if (event.isTrusted && event.composedPath().includes(element)) probe.entered = true;
        }};
        window.addEventListener('pointerover', observe, options);
        window.addEventListener('pointermove', observe, options);
    }})()"#,
        serde_json::to_string(selector)?,
        deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_millis()
            .min(i32::MAX as u128)
    );
    tokio::time::timeout_at(deadline, target.evaluate(script))
        .await
        .map_err(|_| anyhow!("Timed out observing hover on '{selector}'"))??;
    Ok(())
}

/// Mouse entry can open an overlay or move its own target. Only retry the
/// approach; replaying a press could activate a control twice.
pub(super) async fn move_to(
    guard: &InputGuard,
    target: &Target,
    selector: &str,
    position: Option<ActionPoint>,
    mut point: ActionPoint,
    approach: Approach,
    config: &ActionabilityConfig,
) -> Result<ActionPoint> {
    let deadline = tokio::time::Instant::now() + guard.timeout;
    let modifiers = match approach {
        Approach::Hover(mask) | Approach::BeforeInput(mask) => mask,
    };
    // A keydown handler can move the target or cover it before the first move.
    if modifiers != 0 {
        point = actionability::wait_for_actionable_point(
            target, selector, &None, position, config, deadline,
        )
        .await?
        .position();
    }
    loop {
        ensure!(
            tokio::time::Instant::now() < deadline,
            "Element '{selector}' kept moving under the pointer"
        );
        if matches!(approach, Approach::Hover(_)) {
            watch_hover(target, selector, deadline).await?;
        }
        let command = DispatchMouseEventParams::builder()
            .r#type(DispatchMouseEventType::MouseMoved)
            .x(point.x)
            .y(point.y)
            .modifiers(modifiers)
            .build()
            .map_err(anyhow::Error::msg)?;
        tokio::time::timeout_at(deadline, guard.send(command))
            .await
            .map_err(|_| anyhow!("Timed out moving pointer to '{selector}'"))??;
        // Hover can itself replace or cover the trigger. A following press
        // still needs a live hit, but not a motionless hover animation.
        let sample = tokio::time::timeout_at(
            deadline,
            actionability::pointer_sample(target, selector, position, Some(point), config),
        )
        .await
        .map_err(|_| anyhow!("Timed out checking pointer target '{selector}'"))??;
        match sample {
            PointSample::Ready(info) if same_pointer_point(info.position(), point) => {
                return Ok(point);
            }
            // Only a covered or vanished preview needs evidence of entry. Page
            // listeners can block the probe even when the live hit is valid.
            PointSample::Waiting(SafeValue::Unobscured | SafeValue::Visible, _)
                if matches!(approach, Approach::Hover(_)) =>
            {
                let entered = tokio::time::timeout_at(
                    deadline,
                    target.evaluate("globalThis.__regressifyHover?.entered === true"),
                )
                .await
                .map_err(|_| anyhow!("Timed out verifying hover on '{selector}'"))??
                .into_value::<bool>()?;
                ensure!(entered, "Pointer did not enter '{selector}'");
                return Ok(point);
            }
            _ => {}
        }
        point = actionability::wait_for_actionable_point(
            target, selector, &None, position, config, deadline,
        )
        .await?
        .position();
    }
}

pub(super) async fn press_and_release(
    guard: &mut InputGuard,
    point: ActionPoint,
    button: PointerButton,
    count: i64,
    modifiers: i64,
) -> Result<()> {
    let release = mouse(
        DispatchMouseEventType::MouseReleased,
        point,
        button,
        false,
        count,
        modifiers,
    )?;
    let cleanup = guard.release_on_exit(release.clone())?;
    guard
        .send(mouse(
            DispatchMouseEventType::MousePressed,
            point,
            button,
            true,
            count,
            modifiers,
        )?)
        .await?;
    guard.send(release).await?;
    guard.released(cleanup);
    Ok(())
}

/// A preceding click or endpoint lookup after pointer entry can invalidate the hit.
/// Refuse a stale press rather than redirecting it to the selector's new center.
pub(super) async fn verify_pointer_hit(
    target: &Target,
    selector: &str,
    position: Option<ActionPoint>,
    point: ActionPoint,
    config: &ActionabilityConfig,
) -> Result<()> {
    let current =
        actionability::current_actionable_point(target, selector, position, Some(point), config)
            .await?
            .position();
    verify_same_point(selector, current, point)
}

pub(super) fn verify_same_point(
    selector: &str,
    current: ActionPoint,
    point: ActionPoint,
) -> Result<()> {
    ensure!(
        same_pointer_point(current, point),
        "Element '{selector}' moved before mouse-down"
    );
    Ok(())
}

pub(super) async fn click(
    target: &Target,
    action: &ClickAction,
    config: &ActionabilityConfig,
) -> Result<()> {
    let point = point(target, &action.click, action.position, true, config).await?;
    let button = action.button.unwrap_or_default();
    let mut guard = InputGuard::new(target, config);
    let result = async {
        let modifiers = hold_modifiers(&mut guard, action.modifiers.as_deref()).await?;
        let point = move_to(
            &guard,
            target,
            &action.click,
            action.position,
            point,
            Approach::BeforeInput(modifiers),
            config,
        )
        .await?;
        for count in 1..=action.click_count.unwrap_or(1) {
            if count > 1 {
                verify_pointer_hit(target, &action.click, action.position, point, config).await?;
            }
            press_and_release(&mut guard, point, button, count.into(), modifiers).await?;
        }
        Ok(())
    }
    .await;
    guard.finish(result).await
}

pub(super) async fn hover(
    target: &Target,
    action: &HoverAction,
    config: &ActionabilityConfig,
) -> Result<()> {
    let point = point(target, &action.hover, action.position, true, config).await?;
    let mut guard = InputGuard::new(target, config);
    let result = async {
        let modifiers = hold_modifiers(&mut guard, action.modifiers.as_deref()).await?;
        move_to(
            &guard,
            target,
            &action.hover,
            action.position,
            point,
            Approach::Hover(modifiers),
            config,
        )
        .await?;
        Ok(())
    }
    .await;
    guard.finish(result).await
}

pub(super) async fn wheel(
    target: &Target,
    action: &WheelAction,
    config: &ActionabilityConfig,
) -> Result<()> {
    let point = point(target, &action.wheel, action.position, true, config).await?;
    let mut guard = InputGuard::new(target, config);
    let result = async {
        let modifiers = hold_modifiers(&mut guard, action.modifiers.as_deref()).await?;
        let point = move_to(
            &guard,
            target,
            &action.wheel,
            action.position,
            point,
            Approach::BeforeInput(modifiers),
            config,
        )
        .await?;
        let command = DispatchMouseEventParams::builder()
            .r#type(DispatchMouseEventType::MouseWheel)
            .x(point.x)
            .y(point.y)
            .delta_x(action.delta_x.unwrap_or(0.0))
            .delta_y(action.delta_y.unwrap_or(0.0))
            .modifiers(modifiers)
            .build()
            .map_err(anyhow::Error::msg)?;
        guard.send(command).await
    }
    .await;
    guard.finish(result).await
}

fn drag_event(
    kind: DispatchDragEventType,
    point: ActionPoint,
    data: &DragData,
    modifiers: i64,
) -> DispatchDragEventParams {
    DispatchDragEventParams {
        r#type: kind,
        x: point.x,
        y: point.y,
        data: data.clone(),
        modifiers: Some(modifiers),
    }
}

fn intercepted(event: Event, session: &str) -> Result<Option<DragData>> {
    if event.session_id.as_deref() != Some(session) || event.method != "Input.dragIntercepted" {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_value(event.params["data"].clone()).context("Invalid native drag data")?,
    ))
}

async fn drag_endpoint(
    target: &Target,
    action: &DragAction,
    start: ActionPoint,
    config: &ActionabilityConfig,
) -> Result<ActionPoint> {
    let end = match (&action.to, action.offset) {
        (Some(to), None) => point(target, to, action.to_position, false, config)
            .await
            .context("Both drag endpoints must be visible together")?,
        (None, Some(offset)) => offset_end(target, start, offset, config).await?,
        _ => anyhow::bail!("drag requires exactly one of to or offset"),
    };
    ensure!(
        start.x != end.x || start.y != end.y,
        "Drag endpoints must differ"
    );
    Ok(end)
}

pub(super) async fn drag(
    target: &Target,
    action: &DragAction,
    config: &ActionabilityConfig,
) -> Result<()> {
    if let Some(to) = &action.to {
        point(target, to, action.to_position, true, config).await?;
    }
    let start = point(target, &action.drag, action.position, true, config).await?;
    // Reject impossible destinations before modifier or move events reach the page.
    drag_endpoint(target, action, start, config).await?;
    let native = match action.mode.unwrap_or_default() {
        DragMode::Pointer => false,
        DragMode::Html5 => true,
        DragMode::Auto => {
            let selector = serde_json::to_string(&action.drag)?;
            cdp_with_timeout(Duration::from_millis(config.actionability_timeout_ms), "detecting native draggable", target.evaluate(format!("(() => {{ const el = document.querySelector({selector}); if (!el) throw new Error('Drag source disappeared'); return !!(el.draggable || el.closest('[draggable=\"true\"]')); }})()"))).await?.into_value::<bool>()?
        }
    };
    let mut guard = InputGuard::new(target, config);
    let mut events = guard.client.subscribe();
    let result = async {
        let modifiers = hold_modifiers(&mut guard, action.modifiers.as_deref()).await?;
        if native {
            guard.release_on_exit(SetInterceptDragsParams::new(false))?;
            guard.send(SetInterceptDragsParams::new(true)).await?;
        }
        let start = move_to(
            &guard,
            target,
            &action.drag,
            action.position,
            start,
            Approach::BeforeInput(modifiers),
            config,
        )
        .await?;
        let end = drag_endpoint(target, action, start, config).await?;
        verify_pointer_hit(target, &action.drag, action.position, start, config).await?;
        let release = mouse(
            DispatchMouseEventType::MouseReleased,
            end,
            PointerButton::Left,
            false,
            1,
            modifiers,
        )?;
        let mouse_cleanup = guard.release_on_exit(release.clone())?;
        if native {
            guard.release_on_exit(CancelDraggingParams {})?;
        }
        guard
            .send(mouse(
                DispatchMouseEventType::MousePressed,
                start,
                PointerButton::Left,
                true,
                1,
                modifiers,
            )?)
            .await?;
        let duration = action.duration.unwrap_or(300);
        let steps = duration.div_ceil(16).clamp(2, 240);
        let started = tokio::time::Instant::now();
        let mut data = None;
        for step in 1..=steps {
            tokio::time::sleep_until(started + Duration::from_millis(duration * step / steps))
                .await;
            let point = path_point(start, end, step, steps);
            if let Some(data) = &data {
                guard
                    .send(drag_event(
                        DispatchDragEventType::DragOver,
                        point,
                        data,
                        modifiers,
                    ))
                    .await?;
            } else {
                guard
                    .send(mouse(
                        DispatchMouseEventType::MouseMoved,
                        point,
                        PointerButton::Left,
                        true,
                        0,
                        modifiers,
                    )?)
                    .await?;
                if native {
                    loop {
                        match events.try_recv() {
                            Ok(event) => {
                                if let Some(captured) = intercepted(event, &guard.session)? {
                                    guard
                                        .send(drag_event(
                                            DispatchDragEventType::DragEnter,
                                            point,
                                            &captured,
                                            modifiers,
                                        ))
                                        .await?;
                                    data = Some(captured);
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                            Err(_) => {
                                anyhow::bail!("Native drag event stream closed or overflowed")
                            }
                        }
                    }
                }
            }
        }
        if native {
            let data = match data {
                Some(data) => data,
                None => {
                    let data = tokio::time::timeout(
                        Duration::from_millis(config.actionability_timeout_ms),
                        async {
                            loop {
                                let event = events.recv().await.map_err(|_| {
                                    anyhow!("Native drag event stream closed or overflowed")
                                })?;
                                if let Some(data) = intercepted(event, &guard.session)? {
                                    return Ok::<_, anyhow::Error>(data);
                                }
                            }
                        },
                    )
                    .await
                    .map_err(|_| anyhow!("The source did not start a native HTML5 drag"))??;
                    guard
                        .send(drag_event(
                            DispatchDragEventType::DragEnter,
                            end,
                            &data,
                            modifiers,
                        ))
                        .await?;
                    data
                }
            };
            guard
                .send(drag_event(
                    DispatchDragEventType::DragOver,
                    end,
                    &data,
                    modifiers,
                ))
                .await?;
            guard
                .send(drag_event(
                    DispatchDragEventType::Drop,
                    end,
                    &data,
                    modifiers,
                ))
                .await?;
        }
        guard.send(release).await?;
        guard.released(mouse_cleanup);
        Ok(())
    }
    .await;
    guard.finish(result).await
}

pub(super) async fn drop_files(
    target: &Target,
    action: &DropFilesAction,
    files: Vec<String>,
    config: &ActionabilityConfig,
) -> Result<()> {
    let point = point(target, &action.drop_files, action.position, true, config).await?;
    let mut data = DragData::new(Vec::new(), 1);
    data.files = Some(files);
    let mut guard = InputGuard::new(target, config);
    guard.release_on_exit(CancelDraggingParams {})?;
    let result = async {
        for kind in [
            DispatchDragEventType::DragEnter,
            DispatchDragEventType::DragOver,
            DispatchDragEventType::Drop,
        ] {
            guard.send(drag_event(kind, point, &data, 0)).await?;
        }
        Ok(())
    }
    .await;
    guard.finish(result).await
}

fn touch_event(
    kind: DispatchTouchEventType,
    point: Option<ActionPoint>,
) -> DispatchTouchEventParams {
    DispatchTouchEventParams {
        r#type: kind,
        touch_points: point
            .map(|point| TouchPoint::new(point.x, point.y))
            .into_iter()
            .collect(),
        modifiers: None,
        timestamp: None,
    }
}

fn multi_touch_event(
    kind: DispatchTouchEventType,
    points: &[(i32, ActionPoint)],
) -> Result<DispatchTouchEventParams> {
    let mut touch_points = Vec::with_capacity(points.len());
    for &(id, point) in points {
        touch_points.push(
            TouchPoint::builder()
                .x(point.x)
                .y(point.y)
                .id(f64::from(id))
                .build()
                .map_err(anyhow::Error::msg)?,
        );
    }
    Ok(DispatchTouchEventParams {
        r#type: kind,
        touch_points,
        modifiers: None,
        timestamp: None,
    })
}

pub(super) fn pinch_endpoints(
    center: ActionPoint,
    scale: f64,
) -> Result<((ActionPoint, ActionPoint), (ActionPoint, ActionPoint))> {
    ensure!(
        scale.is_finite() && (0.1..=10.0).contains(&scale) && (scale - 1.0).abs() >= f64::EPSILON,
        "pinch.scale must be between 0.1 and 10.0 and not equal to 1.0"
    );
    const MAX_RADIUS: f64 = 40.0;
    let (start_radius, end_radius) = if scale > 1.0 {
        (MAX_RADIUS / scale, MAX_RADIUS)
    } else {
        (MAX_RADIUS, MAX_RADIUS * scale)
    };
    let start_left = ActionPoint {
        x: center.x - start_radius,
        y: center.y,
    };
    let start_right = ActionPoint {
        x: center.x + start_radius,
        y: center.y,
    };
    let end_left = ActionPoint {
        x: center.x - end_radius,
        y: center.y,
    };
    let end_right = ActionPoint {
        x: center.x + end_radius,
        y: center.y,
    };
    Ok(((start_left, start_right), (end_left, end_right)))
}

pub(super) async fn pinch(
    target: &Target,
    action: &PinchAction,
    config: &ActionabilityConfig,
) -> Result<()> {
    let center = point(target, &action.pinch, action.position, true, config).await?;
    let ((start_left, start_right), (end_left, end_right)) = pinch_endpoints(center, action.scale)?;
    for candidate in [start_left, start_right, end_left, end_right] {
        offset_end(
            target,
            center,
            ActionPoint {
                x: candidate.x - center.x,
                y: candidate.y - center.y,
            },
            config,
        )
        .await?;
    }
    let enabled: bool = cdp_with_timeout(
        Duration::from_millis(config.actionability_timeout_ms),
        "checking touch capability",
        target.evaluate("navigator.maxTouchPoints > 0"),
    )
    .await?
    .into_value()?;
    ensure!(
        enabled,
        "Touch capability must be enabled before navigation for this capture"
    );
    let duration = action.duration.unwrap_or(300);
    let mut guard = InputGuard::new(target, config);
    // Chromium's ForwardEmulatedTouchEvent and DispatchTouchEvent both increment
    // RenderWidgetHostInputEventRouter::active_touches_ for a second touch point (+3 total
    // for 2 fingers), whereas releasing 2 points only decrements it by 2, leaving
    // touch_target_ locked to the current frame. Releasing an extra untracked point ID
    // while both fingers are still active decrements active_touches_ back to 0.
    let cleanup_cancel =
        guard.release_on_exit(touch_event(DispatchTouchEventType::TouchCancel, None))?;
    let cleanup_extra = guard.release_on_exit(multi_touch_event(
        DispatchTouchEventType::TouchEnd,
        &[(2, start_right)],
    )?)?;
    let result = async {
        guard
            .send(multi_touch_event(
                DispatchTouchEventType::TouchStart,
                &[(0, start_left), (1, start_right)],
            )?)
            .await?;
        let steps = duration.div_ceil(16).clamp(2, 240);
        let started = tokio::time::Instant::now();
        for step in 1..=steps {
            tokio::time::sleep_until(started + Duration::from_millis(duration * step / steps))
                .await;
            let left = path_point(start_left, end_left, step, steps);
            let right = path_point(start_right, end_right, step, steps);
            guard
                .send(multi_touch_event(
                    DispatchTouchEventType::TouchMove,
                    &[(0, left), (1, right)],
                )?)
                .await?;
        }
        guard
            .send(multi_touch_event(
                DispatchTouchEventType::TouchEnd,
                &[(2, end_right)],
            )?)
            .await?;
        guard.released(cleanup_extra);
        guard
            .send(touch_event(DispatchTouchEventType::TouchEnd, None))
            .await?;
        guard.released(cleanup_cancel);
        Ok(())
    }
    .await;
    guard.finish(result).await
}

pub(super) async fn touch(
    target: &Target,
    selector: &str,
    position: Option<ActionPoint>,
    offset: Option<ActionPoint>,
    duration: u64,
    config: &ActionabilityConfig,
) -> Result<()> {
    let start = point(target, selector, position, true, config).await?;
    let end = if let Some(offset) = offset {
        offset_end(target, start, offset, config).await?
    } else {
        start
    };
    let enabled: bool = cdp_with_timeout(
        Duration::from_millis(config.actionability_timeout_ms),
        "checking touch capability",
        target.evaluate("navigator.maxTouchPoints > 0"),
    )
    .await?
    .into_value()?;
    ensure!(
        enabled,
        "Touch capability must be enabled before navigation for this capture"
    );
    let mut guard = InputGuard::new(target, config);
    let cleanup = guard.release_on_exit(touch_event(DispatchTouchEventType::TouchCancel, None))?;
    let result = async {
        guard
            .send(touch_event(DispatchTouchEventType::TouchStart, Some(start)))
            .await?;
        if offset.is_some() {
            let steps = duration.div_ceil(16).clamp(2, 240);
            let started = tokio::time::Instant::now();
            for step in 1..=steps {
                tokio::time::sleep_until(started + Duration::from_millis(duration * step / steps))
                    .await;
                guard
                    .send(touch_event(
                        DispatchTouchEventType::TouchMove,
                        Some(path_point(start, end, step, steps)),
                    ))
                    .await?;
            }
        } else {
            tokio::time::sleep(Duration::from_millis(duration)).await;
        }
        guard
            .send(touch_event(DispatchTouchEventType::TouchEnd, None))
            .await?;
        guard.released(cleanup);
        Ok(())
    }
    .await;
    guard.finish(result).await
}

pub(super) async fn wait_condition(
    target: &Target,
    selector: &str,
    action: &WaitAction,
    config: &ActionabilityConfig,
) -> Result<()> {
    let state = action.state.unwrap_or_default();
    let condition = match state {
        WaitState::Visible => {
            if action.text.is_some() || action.contains_text.is_some() || action.value.is_some() {
                SafeValue::Content
            } else {
                SafeValue::Visible
            }
        }
        WaitState::Hidden => SafeValue::Hidden,
        WaitState::Attached => SafeValue::Exists,
        WaitState::Detached => SafeValue::Detached,
        WaitState::Enabled => SafeValue::Enabled,
        WaitState::Disabled => SafeValue::Disabled,
    };
    let options = json!({ "selector": selector, "state": state, "text": action.text, "containsText": action.contains_text, "value": action.value });
    let visibility = actionability::visibility_script(selector, &None);
    let enabled = actionability::enabled_script(selector, &None);
    let script = format!(
        r#"(() => {{
        const options = {options};
        const el = document.querySelector(options.selector);
        const normalize = value => value.replace(/\s+/g, ' ').trim();
        if (!el) return options.state === 'hidden' || options.state === 'detached';
        const visible = ({visibility}).visible;
        const disabled = ({enabled}).disabled;
        const matches = {{ visible, hidden: !visible, attached: true, detached: false, enabled: !disabled, disabled }};
        if (!matches[options.state]) return false;
        if (options.text !== null && normalize(el.innerText ?? el.textContent ?? '') !== normalize(options.text)) return false;
        if (options.containsText !== null && !normalize(el.innerText ?? el.textContent ?? '').includes(normalize(options.containsText))) return false;
        if (options.value !== null && (!['INPUT','TEXTAREA','SELECT'].includes(el.tagName) || el.value !== options.value)) return false;
        return true;
    }})()"#
    );
    actionability::diagnostic_condition(condition, selector, async {
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(config.element_timeout_ms);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            ensure!(
                !remaining.is_zero(),
                "Timed out waiting for the requested element state/text/value"
            );
            let matched: bool = cdp_with_timeout(
                remaining,
                "checking element state/text/value",
                target.evaluate(script.clone()),
            )
            .await?
            .into_value()?;
            if matched {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(config.poll_interval_ms).min(remaining)).await;
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_empty_cdp_arrays_are_preserved() {
        let touch = command_data(touch_event(DispatchTouchEventType::TouchEnd, None)).unwrap();
        assert_eq!(touch.params["touchPoints"], json!([]));
        let drag = command_data(drag_event(
            DispatchDragEventType::Drop,
            ActionPoint { x: 1.0, y: 2.0 },
            &DragData::new(vec![], 1),
            0,
        ))
        .unwrap();
        assert_eq!(drag.params["data"]["items"], json!([]));
    }

    #[test]
    fn projected_hits_tolerate_roundoff_but_not_subpixel_movement() {
        let point = ActionPoint {
            x: 0.6 + 0.1 + 0.1,
            y: 42.0,
        };
        let local = point.x - (0.1 + 0.1);
        let projected = ActionPoint {
            x: local + 0.1 + 0.1,
            ..point
        };
        assert!(same_pointer_point(point, projected));
        assert!(!same_pointer_point(
            point,
            ActionPoint {
                y: point.y + 0.01,
                ..projected
            }
        ));
    }

    #[test]
    fn gesture_paths_and_modifier_masks_are_deterministic() {
        let point = path_point(
            ActionPoint { x: 10.0, y: 20.0 },
            ActionPoint { x: 30.0, y: 0.0 },
            1,
            2,
        );
        assert_eq!((point.x, point.y), (20.0, 10.0));
        assert_eq!(
            modifier_mask(Some(&[
                PointerModifier::Shift,
                PointerModifier::Control,
                PointerModifier::Control
            ])),
            10
        );
        let center = ActionPoint { x: 100.0, y: 80.0 };
        let ((start_left, start_right), (end_left, end_right)) =
            pinch_endpoints(center, 2.0).unwrap();
        let start_span = start_right.x - start_left.x;
        let end_span = end_right.x - end_left.x;
        assert!(((end_span / start_span) - 2.0).abs() < 1e-6);
        let multi = command_data(
            multi_touch_event(
                DispatchTouchEventType::TouchStart,
                &[(0, start_left), (1, start_right)],
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(multi.params["touchPoints"].as_array().unwrap().len(), 2);
        assert_eq!(multi.params["touchPoints"][0]["id"], json!(0.0));
        assert_eq!(multi.params["touchPoints"][1]["id"], json!(1.0));
    }
}
