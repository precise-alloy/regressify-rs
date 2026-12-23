use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use anyhow::{Result, anyhow};
use chromiumoxide::{
    Browser, Command, Connection,
    cdp::browser_protocol::target::SessionId,
    error::CdpError,
    types::{CallId, EventMessage, Message, Method, MethodId},
};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Event {
    pub method: String,
    pub session_id: Option<String>,
    pub params: Value,
}

impl Method for Event {
    fn identifier(&self) -> MethodId {
        self.method.clone().into()
    }
}

impl EventMessage for Event {
    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }
}

// Chromium can expose binary uploads as unpaired UTF-16 escapes in the
// deprecated request.postData text preview. Chromium owns the actual bytes:
// recover only these events and never supply a replacement body to Fetch.
fn recover_upload_event(text: &str) -> Option<Event> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Upload<'a> {
        method: String,
        session_id: String,
        #[serde(borrow)]
        params: Params<'a>,
    }

    #[derive(Deserialize)]
    struct Params<'a> {
        #[serde(borrow)]
        request: UploadRequest<'a>,
        #[serde(flatten)]
        fields: serde_json::Map<String, Value>,
    }

    #[derive(Deserialize)]
    struct UploadRequest<'a> {
        // RawValue validates JSON escapes without converting them to Rust text.
        #[serde(borrow, rename = "postData")]
        preview: &'a serde_json::value::RawValue,
        #[serde(flatten)]
        fields: serde_json::Map<String, Value>,
    }

    let Upload {
        method,
        session_id,
        params,
    } = serde_json::from_str(text).ok()?;
    if !matches!(
        method.as_str(),
        "Fetch.requestPaused" | "Fetch.authRequired" | "Network.requestWillBeSent"
    ) || !params.request.preview.get().starts_with('"')
        || !params.fields.get("requestId")?.is_string()
        || !params.request.fields.get("url")?.is_string()
        || !params.request.fields.get("headers")?.is_object()
    {
        return None;
    }
    let mut fields = params.fields;
    fields.insert("request".into(), Value::Object(params.request.fields));
    Some(Event {
        method,
        session_id: Some(session_id),
        params: Value::Object(fields),
    })
}

struct Request {
    session: Option<String>,
    method: &'static str,
    params: Value,
    reply: PendingReply,
}

struct PendingReply {
    sender: oneshot::Sender<Result<Value>>,
    continuation: Option<FetchContinuation>,
}

struct FetchContinuation {
    failure: RequestFailure,
    session: Arc<str>,
    message: &'static str,
    deadline: tokio::time::Instant,
}

impl FetchContinuation {
    fn new(
        failure: &RequestFailure,
        session: Arc<str>,
        message: &'static str,
        deadline: tokio::time::Instant,
    ) -> Result<Self> {
        // One serial listener owns each session. The reply, not the listener,
        // retires this entry, even if its target disappears in the meantime.
        anyhow::ensure!(
            failure
                .0
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session.clone()),
            "Concurrent Fetch continuations on one session"
        );
        Ok(Self {
            failure: failure.clone(),
            session,
            message,
            deadline,
        })
    }

    fn expire_if_due(&self) -> bool {
        if tokio::time::Instant::now() < self.deadline {
            return false;
        }
        self.failure.record(self.message);
        true
    }
}

impl Drop for FetchContinuation {
    fn drop(&mut self) {
        self.failure
            .0
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.session);
    }
}

impl PendingReply {
    fn before_deadline(self) -> Option<Self> {
        if self
            .continuation
            .as_ref()
            .is_some_and(FetchContinuation::expire_if_due)
        {
            // Expiry must be visible before retiring the pending entry and
            // waking the listener, even if it already stopped waiting.
            drop(self.continuation);
            let _ = self
                .sender
                .send(Err(anyhow!("Timed out waiting for CDP Fetch continuation")));
            return None;
        }
        Some(self)
    }

    fn send(self, result: Result<Value>) {
        // A reply may be the first event after the deadline, before pruning.
        let Some(reply) = self.before_deadline() else {
            return;
        };
        if let Some(continuation) = reply.continuation
            && let Err(error) = &result
            && !super::interception::is_canceled_request_error(error)
        {
            continuation.failure.record(continuation.message);
        }
        let _ = reply.sender.send(result);
    }

    fn should_retain(&self) -> bool {
        // Detached listeners no longer own a receiver. Keep observing their
        // submitted continuations only until the original command deadline.
        if !self.sender.is_closed() {
            return true;
        }
        self.continuation
            .as_ref()
            .is_some_and(|continuation| !continuation.expire_if_due())
    }
}

struct ConnectionTask(tokio::task::JoinHandle<()>);

impl Drop for ConnectionTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
pub(super) struct Checkpoint(mpsc::Sender<oneshot::Sender<()>>);

impl Checkpoint {
    pub async fn wait(&self) -> Result<()> {
        let (reply, done) = oneshot::channel();
        self.0
            .send(reply)
            .await
            .map_err(|_| anyhow!("CDP listener stopped before capture confirmation"))?;
        done.await
            .map_err(|_| anyhow!("CDP listener stopped during capture confirmation"))
    }
}

#[derive(Clone, Default)]
pub(super) struct RequestFailure(Arc<RequestHealth>);

#[derive(Default)]
struct RequestHealth {
    error: OnceLock<&'static str>,
    pending: Mutex<HashSet<Arc<str>>>,
}

impl RequestFailure {
    pub fn record(&self, message: &'static str) {
        let _ = self.0.error.set(message);
    }

    pub fn check(&self) -> Result<()> {
        match self.0.error.get() {
            Some(message) => Err(anyhow!("{message}")),
            None => Ok(()),
        }
    }

    pub fn has_retired_continuation(&self, live: impl Fn(&str) -> bool) -> bool {
        self.0
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|id| !live(id))
    }
}

enum EventQueue {
    Targets(broadcast::Receiver<Event>),
    Requests(mpsc::Receiver<Event>),
}

impl EventQueue {
    fn len(&self) -> usize {
        match self {
            Self::Targets(events) => events.len(),
            Self::Requests(events) => events.len(),
        }
    }

    async fn recv(&mut self) -> Result<Event, broadcast::error::RecvError> {
        match self {
            Self::Targets(events) => events.recv().await,
            Self::Requests(events) => events
                .recv()
                .await
                .ok_or(broadcast::error::RecvError::Closed),
        }
    }
}

pub(super) struct TrackedEvents {
    events: EventQueue,
    checks: mpsc::Receiver<oneshot::Sender<()>>,
    pending: Option<(usize, oneshot::Sender<()>)>,
    route: Option<RequestRegistration>,
}

impl TrackedEvents {
    fn new(events: EventQueue) -> (Self, Checkpoint) {
        let (sender, checks) = mpsc::channel(1);
        (
            Self {
                events,
                checks,
                pending: None,
                route: None,
            },
            Checkpoint(sender),
        )
    }

    pub fn take_registration(&mut self) -> Option<RequestRegistration> {
        self.route.take()
    }

    pub async fn recv(&mut self) -> Result<Event, broadcast::error::RecvError> {
        loop {
            // The serial consumer calls recv again only after finishing its
            // current command. Drain a fixed backlog, not future page traffic.
            if let Some((remaining, reply)) = self.pending.take() {
                if remaining > 0 {
                    self.pending = Some((remaining - 1, reply));
                    return self.events.recv().await;
                }
                let _ = reply.send(());
            }
            tokio::select! {
                biased;
                Some(reply) = self.checks.recv() => self.pending = Some((self.events.len(), reply)),
                event = self.events.recv() => return event,
            }
        }
    }
}

pub(super) struct RequestRegistration {
    router: Arc<EventRouter>,
    session: Arc<str>,
}

impl RequestRegistration {
    pub fn attached(&self) -> bool {
        self.router.request_handler_active(&self.session)
    }
}

impl Drop for RequestRegistration {
    fn drop(&mut self) {
        let route = self
            .router
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.session);
        if route.and_then(|route| route.target) == Some(RequestTarget::Popup) {
            self.router.popup_handler_lost(&self.session);
        }
    }
}

const EVENT_CAPACITY: usize = 1024;
pub(super) const POPUP_HANDLER_LOST: &str = "Regressify.popupHandlerLost";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestTarget {
    Original,
    Popup,
    Frame,
}

struct RequestRoute {
    sender: mpsc::Sender<Event>,
    failure: RequestFailure,
    target: Option<RequestTarget>,
}

struct EventRouter {
    general: broadcast::Sender<Event>,
    targets: broadcast::Sender<Event>,
    sessions: Mutex<HashMap<Arc<str>, RequestRoute>>,
    #[cfg(test)]
    pauses: broadcast::Sender<Event>,
}

impl EventRouter {
    fn new() -> Self {
        Self {
            general: broadcast::channel(EVENT_CAPACITY).0,
            targets: broadcast::channel(EVENT_CAPACITY).0,
            sessions: Mutex::default(),
            #[cfg(test)]
            pauses: broadcast::channel(EVENT_CAPACITY).0,
        }
    }

    fn request_events(
        self: &Arc<Self>,
        session: Arc<str>,
        failure: RequestFailure,
        target: RequestTarget,
    ) -> Result<(TrackedEvents, Checkpoint)> {
        let (sender, receiver) = mpsc::channel(EVENT_CAPACITY);
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow!("CDP request router unavailable"))?;
        anyhow::ensure!(
            !sessions.contains_key(&session),
            "Duplicate CDP request listener"
        );
        sessions.insert(
            session.clone(),
            RequestRoute {
                sender,
                failure,
                target: Some(target),
            },
        );
        let (mut events, checkpoint) = TrackedEvents::new(EventQueue::Requests(receiver));
        events.route = Some(RequestRegistration {
            router: self.clone(),
            session,
        });
        Ok((events, checkpoint))
    }

    fn request_handler_active(&self, session: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session)
            .is_some_and(|route| route.target.is_some())
    }

    fn popup_handler_lost(&self, session: &str) {
        // Queue local loss alongside detach events so the same target checkpoint
        // waits for cleanup without draining healthy background requests.
        let _ = self.targets.send(Event {
            method: POPUP_HANDLER_LOST.into(),
            session_id: None,
            params: json!({"sessionId": session}),
        });
    }

    fn dispatch(&self, event: Event) {
        // Route inline on the connection task: a forwarding task could lag
        // behind a later command reply and let a checkpoint miss a pause.
        if event.method == "Target.detachedFromTarget"
            && let Some(id) = event.params["sessionId"].as_str()
            && let Some(route) = self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(id)
        {
            // Invalidate before publishing the detach, even before Tabs subscribes.
            // The original Fetch session has no replacement. Rendering can
            // continue on a separate session, so a screenshot is not proof of health.
            let target = route.target.take();
            if target == Some(RequestTarget::Original) {
                route.failure.record("Original page lost its Fetch session");
            }
        }
        if self.targets.receiver_count() > 0
            && matches!(
                event.method.as_str(),
                "Target.attachedToTarget" | "Target.detachedFromTarget" | "Target.targetDestroyed"
            )
        {
            let _ = self.targets.send(event.clone());
        }
        if let Some(id) = event.session_id.as_deref()
            && (event.method.starts_with("Fetch.") || event.method.starts_with("Network."))
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(route) = sessions.get_mut(id) {
                #[cfg(test)]
                if event.method == "Fetch.requestPaused" && self.pauses.receiver_count() > 0 {
                    let _ = self.pauses.send(event.clone());
                }
                if matches!(
                    event.method.as_str(),
                    "Fetch.requestPaused"
                        | "Fetch.authRequired"
                        | "Network.loadingFinished"
                        | "Network.loadingFailed"
                ) || (event.method == "Network.requestWillBeSent"
                    && event.params["type"] == "Document")
                {
                    // Record loss at enqueue time. Detach can abort a listener
                    // before it gets another chance to detect a full queue.
                    if let Err(mpsc::error::TrySendError::Full(lost)) = route.sender.try_send(event)
                    {
                        route.failure.record("Fetch event queue overflowed");
                        if route.target == Some(RequestTarget::Popup)
                            && let Some(id) = lost.session_id.as_deref()
                        {
                            route.target = None;
                            self.popup_handler_lost(id);
                        }
                    }
                }
                return;
            }
        }
        // Navigation and other consumers attach their own non-Fetch sessions.
        let _ = self.general.send(event);
    }
}

#[derive(Clone)]
pub(super) struct Client {
    browser_ws: Arc<str>,
    requests: mpsc::Sender<Request>,
    events: Arc<EventRouter>,
    _task: Arc<ConnectionTask>,
}

impl Client {
    pub async fn connect(browser: &Browser) -> Result<Self> {
        Self::connect_to(Arc::from(browser.websocket_address().as_str())).await
    }

    pub async fn isolated_connection(&self) -> Result<Self> {
        Self::connect_to(self.browser_ws.clone()).await
    }

    async fn connect_to(browser_ws: Arc<str>) -> Result<Self> {
        let mut connection = tokio::time::timeout(
            Duration::from_secs(30),
            Connection::<Event>::connect(browser_ws.as_ref()),
        )
        .await??;
        let (requests, mut receiver) = mpsc::channel::<Request>(64);
        let events = Arc::new(EventRouter::new());
        let event_sender = events.clone();
        let task = tokio::spawn(async move {
            let mut pending: HashMap<CallId, PendingReply> = HashMap::new();
            loop {
                tokio::select! {
                    request = receiver.recv() => {
                        let Some(request) = request else { break };
                        // A timeout does not retract a queued request. Never resume
                        // a pause or answer an auth challenge after its deadline.
                        if let Some(reply) = request.reply.before_deadline() {
                            match connection.submit_command(request.method.into(), request.session.map(SessionId::from), request.params) {
                                Ok(id) => { pending.insert(id, reply); }
                                Err(_) => reply.send(Err(anyhow!("Cannot serialize CDP command"))),
                            }
                        }
                    }
                    message = connection.next() => {
                        match message {
                            Some(Ok(Message::Response(response))) => {
                                if let Some(reply) = pending.remove(&response.id) {
                                    let result = match response.error {
                                        Some(error) => Err(anyhow!("CDP command failed: {}", error.message)),
                                        None => Ok(response.result.unwrap_or(Value::Null)),
                                    };
                                    reply.send(result);
                                }
                            }
                            Some(Ok(Message::Event(event))) => event_sender.dispatch(event),
                            Some(Err(CdpError::InvalidMessage(text, error))) if error.is_syntax() => {
                                let Some(event) = recover_upload_event(&text) else { break };
                                event_sender.dispatch(event);
                            }
                            _ => break,
                        }
                    }
                }
                pending.retain(|_, reply| reply.should_retain());
            }
            for (_, reply) in pending {
                reply.send(Err(anyhow!("CDP connection closed")));
            }
        });
        Ok(Self {
            browser_ws,
            requests,
            events,
            _task: Arc::new(ConnectionTask(task)),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.general.subscribe()
    }

    pub fn target_events(&self) -> (TrackedEvents, Checkpoint) {
        TrackedEvents::new(EventQueue::Targets(self.events.targets.subscribe()))
    }

    pub fn request_handler_active(&self, session: &str) -> bool {
        self.events.request_handler_active(session)
    }

    pub fn request_events(
        &self,
        session: Arc<str>,
        failure: RequestFailure,
        target: RequestTarget,
    ) -> Result<(TrackedEvents, Checkpoint)> {
        self.events.request_events(session, failure, target)
    }

    #[cfg(test)]
    pub fn observe_pauses(&self) -> broadcast::Receiver<Event> {
        self.events.pauses.subscribe()
    }

    #[cfg(test)]
    pub fn overflow_request_queue(&self, session: &str) {
        // No yield on the single-threaded test runtime: the listener cannot
        // consume any of these events before its capacity is exceeded.
        for _ in 0..=EVENT_CAPACITY {
            self.events.dispatch(Event {
                method: "Network.loadingFinished".into(),
                session_id: Some(session.into()),
                params: json!({"requestId":"fixture"}),
            });
        }
    }

    #[cfg(test)]
    pub(super) fn with_held_command(
        mut self,
        method: &'static str,
        mut observe: impl FnMut(&'static str) + Send + 'static,
    ) -> (Self, oneshot::Sender<Result<()>>) {
        // Withhold the command itself, simulating unavailable or rejected setup.
        let (sender, mut receiver) = mpsc::channel::<Request>(64);
        let downstream = std::mem::replace(&mut self.requests, sender);
        let (release, wait) = oneshot::channel::<Result<()>>();
        tokio::spawn(async move {
            let mut wait = Some(wait);
            while let Some(request) = receiver.recv().await {
                observe(request.method);
                if request.method == method
                    && let Some(wait) = wait.take()
                {
                    let downstream = downstream.clone();
                    tokio::spawn(async move {
                        match wait.await {
                            Ok(Ok(())) => {
                                let _ = downstream.send(request).await;
                            }
                            Ok(Err(error)) => {
                                request.reply.send(Err(error));
                            }
                            Err(_) => {}
                        }
                    });
                } else if downstream.send(request).await.is_err() {
                    break;
                }
            }
        });
        (self, release)
    }

    #[cfg(test)]
    pub(super) fn with_held_reply(
        mut self,
        method: &'static str,
        prepare: impl FnOnce(&mut Value) + Send + 'static,
    ) -> (Self, oneshot::Receiver<bool>, oneshot::Sender<()>) {
        // Forward the command immediately, withholding only its real response.
        let (sender, mut receiver) = mpsc::channel::<Request>(64);
        let downstream = std::mem::replace(&mut self.requests, sender);
        let (received, held) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        tokio::spawn(async move {
            let mut gate = Some((received, wait, prepare));
            while let Some(mut request) = receiver.recv().await {
                if request.method == method
                    && let Some((received, wait, prepare)) = gate.take()
                {
                    prepare(&mut request.params);
                    let (reply, response) = oneshot::channel();
                    let original = std::mem::replace(&mut request.reply.sender, reply);
                    tokio::spawn(async move {
                        if let Ok(result) = response.await {
                            let _ = received.send(result.is_ok());
                            let _ = wait.await;
                            let _ = original.send(result);
                        }
                    });
                }
                if downstream.send(request).await.is_err() {
                    break;
                }
            }
        });
        (self, held, release)
    }

    pub async fn execute<C: Command>(&self, session: &str, command: C) -> Result<C::Response> {
        let std::borrow::Cow::Borrowed(method) = command.identifier() else {
            anyhow::bail!("CDP command identifier must be static");
        };
        let result = self
            .call(Some(session), method, serde_json::to_value(command)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn call(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> Result<Value> {
        self.call_with_timeout(session, method, params, Duration::from_secs(30))
            .await
    }

    pub async fn call_all(
        &self,
        session: &str,
        commands: Vec<(&'static str, Value)>,
    ) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut responses = Vec::with_capacity(commands.len());
            for (method, params) in commands {
                let (reply, response) = oneshot::channel();
                self.requests
                    .send(Request {
                        session: Some(session.to_string()),
                        method,
                        params,
                        reply: PendingReply {
                            sender: reply,
                            continuation: None,
                        },
                    })
                    .await
                    .map_err(|_| anyhow!("CDP connection closed during {method}"))?;
                responses.push((method, response));
            }
            // Paused targets can defer setup replies until runIfWaitingForDebugger.
            // Send the complete ordered batch before awaiting any of its replies.
            for (method, response) in responses {
                response
                    .await
                    .map_err(|_| anyhow!("CDP connection closed during {method}"))??;
            }
            Ok(())
        })
        .await
        .map_err(|_| anyhow!("Timed out initializing CDP target"))?
    }

    pub async fn call_with_timeout(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.call_inner(session, method, params, timeout, None)
            .await
    }

    pub async fn continue_fetch(
        &self,
        session: &Arc<str>,
        method: &'static str,
        params: Value,
        failure: &RequestFailure,
        message: &'static str,
    ) -> Result<Value> {
        let timeout = Duration::from_secs(30);
        let continuation = FetchContinuation::new(
            failure,
            session.clone(),
            message,
            tokio::time::Instant::now() + timeout,
        )?;
        self.call_inner(Some(session), method, params, timeout, Some(continuation))
            .await
    }

    async fn call_inner(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
        timeout: Duration,
        continuation: Option<FetchContinuation>,
    ) -> Result<Value> {
        let (reply, response) = oneshot::channel();
        tokio::time::timeout(timeout, async {
            self.requests
                .send(Request {
                    session: session.map(str::to_string),
                    method,
                    params,
                    reply: PendingReply {
                        sender: reply,
                        continuation,
                    },
                })
                .await
                .map_err(|_| anyhow!("CDP connection closed during {}", method))?;
            response
                .await
                .map_err(|_| anyhow!("CDP connection closed during {}", method))?
        })
        .await
        .map_err(|_| anyhow!("Timed out waiting for CDP {}", method))?
    }

    pub async fn attach(&self, target: &str) -> Result<String> {
        let response = self
            .call(
                None,
                "Target.attachToTarget",
                json!({"targetId": target, "flatten": true}),
            )
            .await?;
        response
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("CDP did not return an attached session"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_recovery_preserves_routing_and_ignores_only_the_text_preview() {
        for method in [
            "Fetch.requestPaused",
            "Fetch.authRequired",
            "Network.requestWillBeSent",
        ] {
            let mut envelope = json!({
                "method":method, "sessionId":"popup",
                "params":{
                    "requestId":"request", "networkId":"network", "redirectedRequestId":"prior",
                    "frameId":"frame", "resourceType":"Fetch", "type":"Fetch",
                    "authChallenge":{"source":"Server","scheme":"basic","origin":"https://example.test"},
                    "request":{
                        "url":"https://example.test/upload","method":"POST","headers":{"X-Test":"one"},
                        "hasPostData":true,"postDataEntries":[{"bytes":"7aCA"}],"postData":"BODY"
                    }
                }
            });
            let text = envelope.to_string();
            envelope["params"]["request"]
                .as_object_mut()
                .unwrap()
                .remove("postData");
            for preview in [r"\ud800", r"prefix\udc00suffix", r"\uD83D\uDE80\uDFFF"] {
                let raw = text.replace("BODY", preview);
                assert!(
                    serde_json::from_str::<Message<Event>>(&raw)
                        .unwrap_err()
                        .is_syntax()
                );
                let event = recover_upload_event(&raw).unwrap();
                assert_eq!(event.method, method);
                assert_eq!(event.session_id.as_deref(), Some("popup"));
                assert_eq!(event.params, envelope["params"]);
            }
        }
    }

    #[test]
    fn upload_recovery_rejects_unrelated_or_malformed_messages() {
        let raw = r#"{"sessionId":"session","method":"Fetch.requestPaused","params":{"requestId":"id","request":{"url":"https://example.test/","headers":{"X-Test":"ok"},"postData":"\ud800"}}}"#;
        for invalid in [
            raw.replace("Fetch.requestPaused", "Runtime.consoleAPICalled"),
            raw.replace("\"sessionId\":\"session\"", "\"id\":1"),
            raw.replace("requestId", "other"),
            raw.replace("postData", "unrelated"),
            raw.replace("example.test", r"bad\udc00"),
            raw.replace("\"ok\"", r#""\ud800""#),
            raw.replace(r"\ud800", r"\uZZZZ"),
            raw.replace(r"\ud800", r"\x00"),
            raw.replace(r#""\ud800""#, r#"["\ud800"]"#),
            raw.trim_end_matches('}').to_owned(),
        ] {
            assert!(recover_upload_event(&invalid).is_none());
        }
    }

    #[tokio::test]
    #[ignore = "requires managed Chromium and a loopback authentication challenge"]
    async fn expired_queued_continuations_leave_requests_paused() -> Result<()> {
        use super::super::browser_tests::{Site, launch_browser};
        use tiny_http::{Header, Response};

        let site = Site::new(|request| {
            let mut response = Response::from_string("<link rel=icon href='data:,'><body>fixture")
                .with_header(Header::from_bytes("Content-Type", "text/html").unwrap());
            if request.url() == "/auth" {
                response = response.with_status_code(401).with_header(
                    Header::from_bytes("WWW-Authenticate", "Basic realm=\"fixture\"").unwrap(),
                );
            }
            let _ = request.respond(response);
        })?;
        let (mut browser, handler, directory) =
            launch_browser("queued-fetch", Default::default()).await?;
        let result: Result<()> = async {
            let page = browser.new_page(site.origin.as_str()).await?;
            let client = Client::connect(&browser).await?;
            let session = client.attach(page.target_id().as_ref()).await?;
            let mut events = client.subscribe();
            client
                .call(
                    Some(&session),
                    "Fetch.enable",
                    json!({"handleAuthRequests":true}),
                )
                .await?;
            page.evaluate("fetch('/auth').catch(() => {}); true")
                .await?;
            for (event, method) in [
                ("Fetch.requestPaused", "Fetch.continueRequest"),
                ("Fetch.authRequired", "Fetch.continueWithAuth"),
            ] {
                let id = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let message = events.recv().await?;
                        if message.method == event
                            && message.session_id.as_deref() == Some(&session)
                        {
                            return Ok::<_, anyhow::Error>(message.params["requestId"].clone());
                        }
                    }
                })
                .await??;
                let mut params = json!({"requestId":id});
                if method == "Fetch.continueWithAuth" {
                    params["authChallengeResponse"] = json!({"response":"CancelAuth"});
                }
                let failure = RequestFailure::default();
                let (sender, receiver) = oneshot::channel();
                let reply = PendingReply {
                    sender,
                    continuation: Some(FetchContinuation::new(
                        &failure,
                        session.as_str().into(),
                        "expired continuation",
                        tokio::time::Instant::now(),
                    )?),
                };
                client
                    .requests
                    .send(Request {
                        session: Some(session.clone()),
                        method,
                        params: params.clone(),
                        reply,
                    })
                    .await
                    .map_err(|_| anyhow!("command queue closed"))?;
                let error = tokio::time::timeout(Duration::from_secs(10), receiver)
                    .await??
                    .unwrap_err();
                anyhow::ensure!(
                    error.to_string().contains("Timed out") && failure.check().is_err()
                );
                anyhow::ensure!(!failure.has_retired_continuation(|_| false));
                // A timeout reply alone cannot prove that the command was not sent.
                // Chromium must still accept the same pause ID exactly once.
                client.call(Some(&session), method, params).await?;
            }
            page.close().await?;
            Ok(())
        }
        .await;
        browser.close().await?;
        handler.await?;
        let _ = std::fs::remove_dir_all(directory);
        result
    }

    #[test]
    fn detached_fetch_replies_distinguish_rejection_from_cancellation() {
        let failure = RequestFailure::default();
        let detached = |failure: &RequestFailure, deadline| {
            let (sender, receiver) = oneshot::channel();
            drop(receiver);
            PendingReply {
                sender,
                continuation: Some(
                    FetchContinuation::new(
                        failure,
                        "fixture".into(),
                        "Cannot continue browser request",
                        deadline,
                    )
                    .unwrap(),
                ),
            }
        };
        let now = tokio::time::Instant::now();
        let deadline = now + Duration::from_secs(30);
        for result in [
            Ok(Value::Null),
            Err(anyhow!("CDP command failed: Invalid InterceptionId.")),
            Err(anyhow!("CDP command failed: Target closed.")),
        ] {
            detached(&failure, deadline).send(result);
            failure.check().unwrap();
            assert!(!failure.has_retired_continuation(|_| false));
        }
        let rejected = detached(&failure, deadline);
        assert!(rejected.should_retain());
        assert!(failure.has_retired_continuation(|_| false));
        rejected.send(Err(anyhow!("CDP command failed: private-sentinel")));
        assert_eq!(
            failure.check().unwrap_err().to_string(),
            "Cannot continue browser request"
        );
        let expired = RequestFailure::default();
        assert!(!detached(&expired, now).should_retain());
        assert!(expired.check().is_err());
        assert!(!expired.has_retired_continuation(|_| false));
        let queued = RequestFailure::default();
        assert!(detached(&queued, now).before_deadline().is_none());
        assert!(queued.check().is_err());
        assert!(!queued.has_retired_continuation(|_| false));

        // A response can be the first connection event after the deadline,
        // so no pruning pass has observed expiry yet.
        for result in [
            Ok(Value::Null),
            Err(anyhow!("CDP command failed: Target closed.")),
            Err(anyhow!("CDP command failed: Invalid InterceptionId.")),
        ] {
            let late = RequestFailure::default();
            detached(&late, now).send(result);
            assert!(
                late.check().is_err(),
                "late reply cleared the pending capture"
            );
            assert!(!late.has_retired_continuation(|_| false));
        }
    }

    #[test]
    fn expired_fetch_reply_notifies_a_still_listening_handler() {
        let failure = RequestFailure::default();
        let (sender, mut receiver) = oneshot::channel();
        let reply = PendingReply {
            sender,
            continuation: Some(
                FetchContinuation::new(
                    &failure,
                    "fixture".into(),
                    "Cannot continue browser request",
                    tokio::time::Instant::now(),
                )
                .unwrap(),
            ),
        };
        reply.send(Ok(Value::Null));
        assert!(receiver.try_recv().unwrap().is_err());
        assert!(failure.check().is_err());
        assert!(!failure.has_retired_continuation(|_| false));
    }

    #[test]
    fn original_detach_is_sticky_even_before_tab_tracking_starts() {
        let router = Arc::new(EventRouter::new());
        let failure = RequestFailure::default();
        let _original = router
            .request_events("main".into(), failure.clone(), RequestTarget::Original)
            .unwrap();
        let _frame = router
            .request_events("frame".into(), failure.clone(), RequestTarget::Frame)
            .unwrap();
        let detach = |id| {
            router.dispatch(Event {
                method: "Target.detachedFromTarget".into(),
                session_id: None,
                params: json!({"sessionId":id}),
            })
        };
        detach("other");
        detach("frame");
        failure.check().unwrap();
        detach("main");
        assert!(failure.check().is_err());
    }

    #[test]
    fn popup_loss_notifies_the_tracker_once_on_exit_or_first_overflow() {
        let router = Arc::new(EventRouter::new());
        let mut targets = router.targets.subscribe();
        for (id, overflow) in [("stopped", false), ("overloaded", true)] {
            let (events, _) = router
                .request_events(id.into(), RequestFailure::default(), RequestTarget::Popup)
                .unwrap();
            if overflow {
                for _ in 0..EVENT_CAPACITY + 3 {
                    router.dispatch(Event {
                        method: "Fetch.requestPaused".into(),
                        session_id: Some(id.into()),
                        params: Value::Null,
                    });
                }
                assert_eq!(targets.len(), 1);
            }
            drop(events);
            let loss = targets.try_recv().unwrap();
            assert_eq!(loss.method, POPUP_HANDLER_LOST);
            assert_eq!(loss.params["sessionId"], id);
            assert!(targets.is_empty());
        }
    }

    #[tokio::test]
    async fn request_queue_ignores_busy_peers_and_preserves_checkpoint_order() {
        let router = Arc::new(EventRouter::new());
        let child_failure = RequestFailure::default();
        let peer_failure = RequestFailure::default();
        let (mut requests, checkpoint) = router
            .request_events("child".into(), child_failure.clone(), RequestTarget::Frame)
            .unwrap();
        let (peer, _) = router
            .request_events("peer".into(), peer_failure.clone(), RequestTarget::Frame)
            .unwrap();
        let mut general = router.general.subscribe();
        let mut targets = router.targets.subscribe();
        let send = |session: &str, method: &str, id: u32| {
            router.dispatch(Event {
                method: method.into(),
                session_id: Some(session.into()),
                params: json!({"id":id}),
            });
        };
        send("child", "Fetch.requestPaused", 1);
        assert_eq!(requests.recv().await.unwrap().params["id"], 1);
        // While the first continuation is outstanding, unrelated traffic must
        // not displace the next pause or its terminal event.
        send("child", "Fetch.requestPaused", 2);
        for id in 0..1200 {
            send("peer", "Fetch.requestPaused", id);
            send("child", "Network.dataReceived", id);
            send("peer", "Network.loadingFinished", id);
        }
        send("child", "Network.loadingFinished", 3);
        drop(peer);
        assert!(
            peer_failure
                .check()
                .unwrap_err()
                .to_string()
                .contains("overflow")
        );
        child_failure.check().unwrap();
        let mut done = std::pin::pin!(checkpoint.wait());
        assert!(futures::poll!(&mut done).is_pending());
        assert_eq!(requests.recv().await.unwrap().params["id"], 2);
        send("child", "Fetch.authRequired", 4);
        assert_eq!(requests.recv().await.unwrap().params["id"], 3);
        assert!(futures::poll!(&mut done).is_pending());
        assert_eq!(requests.recv().await.unwrap().params["id"], 4);
        assert!(matches!(
            futures::poll!(&mut done),
            std::task::Poll::Ready(Ok(()))
        ));
        send("runtime", "Network.loadingFinished", 5);
        send("child", "Target.detachedFromTarget", 6);
        assert_eq!(general.try_recv().unwrap().params["id"], 5);
        assert_eq!(targets.try_recv().unwrap().params["id"], 6);
        assert!(
            router
                .request_events(
                    "child".into(),
                    RequestFailure::default(),
                    RequestTarget::Frame
                )
                .is_err()
        );
        drop(requests);
        assert!(
            router
                .request_events(
                    "child".into(),
                    RequestFailure::default(),
                    RequestTarget::Frame
                )
                .is_ok()
        );
    }

    #[tokio::test]
    async fn capture_checkpoint_drains_the_backlog_without_waiting_for_idle() {
        let (sender, receiver) = broadcast::channel(4);
        let (mut events, checkpoint) = TrackedEvents::new(EventQueue::Targets(receiver));
        let send = |id| {
            sender
                .send(Event {
                    method: "Fetch.requestPaused".into(),
                    session_id: None,
                    params: json!(id),
                })
                .unwrap()
        };
        send(1);
        assert_eq!(events.recv().await.unwrap().params, 1);
        send(2);
        let mut done = std::pin::pin!(checkpoint.wait());
        assert!(futures::poll!(&mut done).is_pending());
        assert_eq!(events.recv().await.unwrap().params, 2);
        send(3);
        assert!(futures::poll!(&mut done).is_pending());
        assert_eq!(events.recv().await.unwrap().params, 3);
        assert!(matches!(
            futures::poll!(&mut done),
            std::task::Poll::Ready(Ok(()))
        ));
    }

    #[tokio::test]
    async fn capture_checkpoint_fails_if_the_listener_loses_events() {
        let (sender, receiver) = broadcast::channel(1);
        let (mut events, checkpoint) = TrackedEvents::new(EventQueue::Targets(receiver));
        let mut done = std::pin::pin!(checkpoint.wait());
        assert!(futures::poll!(&mut done).is_pending());
        for _ in 0..2 {
            sender
                .send(Event {
                    method: "Target.attachedToTarget".into(),
                    session_id: None,
                    params: Value::Null,
                })
                .unwrap();
        }
        assert!(matches!(
            events.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
        drop(events);
        assert!(done.await.is_err());
    }
}
