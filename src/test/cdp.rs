use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use chromiumoxide::{
    Browser, Command, Connection,
    cdp::browser_protocol::target::SessionId,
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

struct Request {
    session: Option<String>,
    method: &'static str,
    params: Value,
    reply: oneshot::Sender<Result<Value>>,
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

pub(super) struct TrackedEvents {
    events: broadcast::Receiver<Event>,
    checks: mpsc::Receiver<oneshot::Sender<()>>,
    pending: Option<(usize, oneshot::Sender<()>)>,
}

impl TrackedEvents {
    fn new(events: broadcast::Receiver<Event>) -> (Self, Checkpoint) {
        let (sender, checks) = mpsc::channel(1);
        (
            Self {
                events,
                checks,
                pending: None,
            },
            Checkpoint(sender),
        )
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

#[derive(Clone)]
pub(super) struct Client {
    browser_ws: Arc<str>,
    requests: mpsc::Sender<Request>,
    events: broadcast::Sender<Event>,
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
        let (events, _) = broadcast::channel(1024);
        let event_sender = events.clone();
        let task = tokio::spawn(async move {
            let mut pending: HashMap<CallId, oneshot::Sender<Result<Value>>> = HashMap::new();
            loop {
                tokio::select! {
                    request = receiver.recv() => {
                        let Some(request) = request else { break };
                        match connection.submit_command(request.method.into(), request.session.map(SessionId::from), request.params) {
                            Ok(id) => { pending.insert(id, request.reply); }
                            Err(_) => { let _ = request.reply.send(Err(anyhow!("Cannot serialize CDP command"))); }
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
                                    let _ = reply.send(result);
                                }
                            }
                            Some(Ok(Message::Event(event))) => { let _ = event_sender.send(event); }
                            _ => break,
                        }
                    }
                }
                pending.retain(|_, reply| !reply.is_closed());
            }
            for (_, reply) in pending {
                let _ = reply.send(Err(anyhow!("CDP connection closed")));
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
        self.events.subscribe()
    }

    pub fn tracked_events(&self) -> (TrackedEvents, Checkpoint) {
        TrackedEvents::new(self.subscribe())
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
                                let _ = request.reply.send(Err(error));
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
    ) -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        // Forward the command immediately, withholding only its real response.
        let (sender, mut receiver) = mpsc::channel::<Request>(64);
        let downstream = std::mem::replace(&mut self.requests, sender);
        let (received, held) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        tokio::spawn(async move {
            let mut gate = Some((received, wait));
            while let Some(mut request) = receiver.recv().await {
                if request.method == method
                    && let Some((received, wait)) = gate.take()
                {
                    let (reply, response) = oneshot::channel();
                    let original = std::mem::replace(&mut request.reply, reply);
                    tokio::spawn(async move {
                        if let Ok(result) = response.await {
                            let _ = received.send(());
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
                        reply,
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
        let (reply, response) = oneshot::channel();
        tokio::time::timeout(timeout, async {
            self.requests
                .send(Request {
                    session: session.map(str::to_string),
                    method,
                    params,
                    reply,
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

    #[tokio::test]
    async fn capture_checkpoint_drains_the_backlog_without_waiting_for_idle() {
        let (sender, receiver) = broadcast::channel(4);
        let (mut events, checkpoint) = TrackedEvents::new(receiver);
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
        let (mut events, checkpoint) = TrackedEvents::new(receiver);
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
