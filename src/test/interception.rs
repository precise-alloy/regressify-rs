use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, OnceLock},
};

use anyhow::{Result, anyhow};
#[cfg(test)]
use chromiumoxide::Browser;
use chromiumoxide::Page;
use serde_json::{Value, json};

use crate::{
    config::{
        basic_auth,
        request_overrides::{Changes, Rule},
    },
    types::{BasicAuth, RequestOverride},
};

use super::cdp::{Checkpoint, Client};

pub(super) struct Interception {
    pub session: Arc<str>,
    pub checkpoint: Checkpoint,
    task: tokio::task::JoinHandle<Result<()>>,
    failure: Arc<OnceLock<&'static str>>,
    popup_ready: Option<tokio::sync::oneshot::Sender<()>>,
}

// Fetch is session-scoped. Authentication and rewrites must share one listener:
// two listeners could race to resume the same request with different parameters.
#[derive(Clone, Default)]
pub(super) struct Policy {
    entries: Arc<[BasicAuth]>,
    rules: Arc<[Rule]>,
    failure: Arc<OnceLock<&'static str>>,
    // A document redirect can move from a child session to its parent before
    // the next pause. Network request IDs follow the chain across that swap.
    redirects: Arc<tokio::sync::Mutex<HashMap<String, RedirectPolicy>>>,
}

impl Policy {
    pub fn new(entries: &[BasicAuth], overrides: &[RequestOverride]) -> Result<Self> {
        if entries.is_empty() && overrides.is_empty() {
            return Ok(Self::default());
        }
        Ok(Self {
            entries: basic_auth::resolve(entries)?.into(),
            rules: overrides
                .iter()
                .map(Rule::compile)
                .collect::<Result<Vec<_>>>()?
                .into(),
            ..Self::default()
        })
    }

    fn commands(&self, popup: bool) -> Vec<(&'static str, Value)> {
        let mut commands = Vec::new();
        if self.overrides_requests() && !popup {
            // Frames need Network for stable IDs on CORS redirects. A paused popup
            // defers its Network reply, so it enables Network in its resume batch.
            commands.push(("Network.enable", json!({})));
        }
        if self.enabled() {
            commands.push((
                "Fetch.enable",
                json!({"handleAuthRequests": !self.entries.is_empty()}),
            ));
        }
        commands
    }

    pub fn overrides_requests(&self) -> bool {
        !self.rules.is_empty()
    }

    pub fn enabled(&self) -> bool {
        self.overrides_requests() || !self.entries.is_empty()
    }

    #[cfg(test)]
    pub async fn install(
        browser: &Browser,
        page: &Page,
        entries: &[BasicAuth],
    ) -> Result<Option<Interception>> {
        let client = Client::connect(browser).await?;
        Self::new(entries, &[])?
            .install_with_client(client, page)
            .await
    }

    pub(super) async fn install_with_client(
        &self,
        client: Client,
        page: &Page,
    ) -> Result<Option<Interception>> {
        if !self.enabled() {
            return Ok(None);
        }
        let session = client.attach(page.target_id().as_ref()).await?;
        self.install_session(client, &session, false).await
    }

    pub(super) async fn install_session(
        &self,
        client: Client,
        session: &str,
        popup: bool,
    ) -> Result<Option<Interception>> {
        let commands = self.commands(popup);
        if commands.is_empty() {
            return Ok(None);
        }
        let listener = self.listen(client.clone(), session, popup && self.overrides_requests());
        client.call_all(session, commands).await?;
        listener.check()?;
        Ok(Some(listener))
    }

    fn listen(&self, client: Client, session: &str, wait_for_popup: bool) -> Interception {
        let Self {
            entries,
            rules,
            failure,
            redirects,
        } = self.clone();
        let id: Arc<str> = session.into();
        let session = id.clone();
        let (mut events, checkpoint) = client.tracked_events();
        let (popup_ready, mut ready) = if wait_for_popup {
            let (send, receive) = tokio::sync::oneshot::channel();
            (Some(send), Some(receive))
        } else {
            (None, None)
        };
        let task = tokio::spawn(async move {
            let mut document_id = None;
            let mut attempted = HashSet::new();
            loop {
                let event = events
                    .recv()
                    .await
                    .map_err(|_| anyhow!("Fetch event stream closed or overflowed"))?;
                if event.session_id.as_deref() != Some(session.as_ref()) {
                    continue;
                }
                match event.method.as_str() {
                    "Network.requestWillBeSent"
                        if ready.is_some()
                            && document_id.is_none()
                            && event.params["type"] == "Document" =>
                    {
                        document_id = event.params["requestId"].as_str().map(str::to_owned);
                    }
                    "Network.loadingFinished" | "Network.loadingFailed" => {
                        if let Some(id) = event.params["requestId"].as_str() {
                            redirects.lock().await.remove(id);
                        }
                    }
                    "Fetch.requestPaused" => {
                        // Chromium can defer Network.enable's reply until the initial
                        // document commits. Only that document may use its matching
                        // Network event as proof that tracking is already active.
                        let tracked_document = event.params["resourceType"] == "Document"
                            && document_id
                                .as_deref()
                                .is_some_and(|id| event.params["networkId"] == id);
                        if !tracked_document && let Some(ack) = ready.take() {
                            ack.await
                                .map_err(|_| anyhow!("Popup setup was cancelled"))?;
                        }
                        let params =
                            continuation(&event.params, &rules, &mut *redirects.lock().await);
                        let pass_through = params.as_ref().is_ok_and(|params| {
                            params.get("url").is_none() && params.get("headers").is_none()
                        });
                        let result = match params {
                            Ok(params) => {
                                client
                                    .call(Some(&session), "Fetch.continueRequest", params)
                                    .await
                            }
                            Err(error) => Err(error),
                        };
                        if let Err(error) = result {
                            if is_canceled_request_error(&error) {
                                continue;
                            }
                            if pass_through {
                                return Err(error);
                            }
                            // Do not send the original request on failure or leave navigation paused.
                            failure.get_or_init(|| "Cannot apply browser request override");
                            let failed = json!({"requestId":event.params["requestId"],"errorReason":"Failed"});
                            if let Err(error) = client
                                .call(Some(&session), "Fetch.failRequest", failed)
                                .await
                                && !is_canceled_request_error(&error)
                            {
                                return Err(error);
                            }
                        }
                    }
                    "Fetch.authRequired" => {
                        let request_id = event.params["requestId"]
                            .as_str()
                            .ok_or_else(|| anyhow!("Missing auth request ID"))?;
                        let challenge = &event.params["authChallenge"];
                        let origin = challenge["origin"]
                            .as_str()
                            .and_then(|origin| reqwest::Url::parse(origin).ok())
                            .map(|url| url.origin().ascii_serialization());
                        let entry = entries
                            .iter()
                            .find(|entry| Some(entry.origin.as_str()) == origin.as_deref());
                        let response = auth_response(
                            entry,
                            challenge,
                            attempted.insert(request_id.to_string()),
                        );
                        if let Err(error) = client
                            .call(
                                Some(&session),
                                "Fetch.continueWithAuth",
                                json!({"requestId": request_id, "authChallengeResponse": response}),
                            )
                            .await
                            && !is_canceled_request_error(&error)
                        {
                            return Err(error);
                        }
                    }
                    _ => {}
                }
            }
        });
        Interception {
            session: id,
            checkpoint,
            task,
            failure: self.failure.clone(),
            popup_ready,
        }
    }
}

impl Interception {
    pub fn confirm_popup_setup(&mut self) -> Result<()> {
        if let Some(ready) = self.popup_ready.take() {
            ready
                .send(())
                .map_err(|_| anyhow!("Popup request handler stopped during setup"))?;
        }
        self.check()
    }

    pub fn check(&self) -> Result<()> {
        if let Some(message) = self.failure.get() {
            return Err(anyhow!("{message}"));
        }
        if self.task.is_finished() {
            return Err(anyhow!(
                "Browser request handler stopped before the scenario completed"
            ));
        }
        Ok(())
    }
}

impl Drop for Interception {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) fn target_detached(error: &anyhow::Error) -> bool {
    // A closed popup or discarded frame can disappear between a pause and its reply.
    matches!(
        error.to_string().as_str(),
        "CDP command failed: Session with given id not found."
            | "CDP command failed: Target closed."
            | "CDP command failed: Inspected target navigated or closed"
    )
}

fn is_canceled_request_error(error: &anyhow::Error) -> bool {
    // A subresource request can be aborted by the page (e.g. AbortController or navigation)
    // while Fetch.requestPaused is in flight. Chromium rejects the stale requestId with a
    // protocol error, which must not stop the Fetch listener for subsequent requests.
    target_detached(error)
        || matches!(
            error.to_string().as_str(),
            "CDP command failed: Invalid InterceptionId."
                | "CDP command failed: Invalid InterceptionId"
                | "CDP command failed: Invalid requestId"
        )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RedirectPolicy {
    ClearReferer,
    FilterSourceHeaders,
}

fn continuation(
    event: &Value,
    rules: &[Rule],
    redirects: &mut HashMap<String, RedirectPolicy>,
) -> Result<Value> {
    let mut params = json!({"requestId":event["requestId"]});
    let request = &event["request"];
    let Some(source) = request["url"]
        .as_str()
        .filter(|_| !rules.is_empty())
        .and_then(|url| reqwest::Url::parse(url).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
    else {
        return Ok(params);
    };
    let Changes { url, mut headers } = rules
        .iter()
        .find_map(|rule| rule.apply(&source).transpose())
        .transpose()?
        .unwrap_or_default();

    // A CORS redirect can start a new Fetch job without redirectedRequestId.
    // Its Network ID survives, even with intervening OPTIONS requests.
    let network = event["networkId"].as_str();
    // Network tracking may become available only after the first pause.
    let previous = network.and_then(|id| redirects.remove(id)).or_else(|| {
        event["redirectedRequestId"]
            .as_str()
            .and_then(|id| redirects.remove(id))
    });
    let filter = previous == Some(RedirectPolicy::FilterSourceHeaders)
        || url
            .as_ref()
            .is_some_and(|url| url.origin() != source.origin());
    if filter || previous.is_some() || headers.contains_key("referer") {
        // Without a Network ID, link ordinary Fetch redirects by their previous job.
        let id = network
            .or_else(|| event["requestId"].as_str())
            .ok_or_else(|| anyhow!("Missing Fetch request ID"))?;
        let policy = if filter {
            RedirectPolicy::FilterSourceHeaders
        } else {
            RedirectPolicy::ClearReferer
        };
        redirects.insert(id.to_owned(), policy);
        // Unlike ordinary header overrides, an explicit Referer sticks across
        // redirects. Only a rule on this hop may set it again.
        headers.entry("referer".into()).or_insert(None);
    }
    if let Some(url) = url {
        params["url"] = json!(url.as_str());
    } else if event["redirectedRequestId"].is_string() && headers.contains_key("referer") {
        // Chromium's FollowRedirect only diffs ordinary headers. Reassert the
        // current URL to apply the separately stored referrer before this hop.
        params["url"] = request["url"].clone();
    }
    if filter || !headers.is_empty() {
        params["headers"] = request_headers(&request["headers"], headers, filter)?;
    }
    Ok(params)
}

fn request_headers(
    original: &Value,
    overrides: BTreeMap<String, Option<String>>,
    filter: bool,
) -> Result<Value> {
    let original = original
        .as_object()
        .ok_or_else(|| anyhow!("Missing request headers"))?;
    let mut headers = Vec::new();
    for (name, value) in original {
        let key = name.to_ascii_lowercase();
        // Let Chromium apply its referrer policy. Copying the original Referer as
        // an explicit override can disclose a full page URL on a later redirect.
        if key == "referer" || overrides.contains_key(&key) {
            continue;
        }
        // Keep browser-generated CORS preflight metadata, not the application
        // header values or credentials of the original destination.
        if filter
            && !matches!(
                key.as_str(),
                "accept"
                    | "accept-language"
                    | "content-type"
                    | "content-encoding"
                    | "origin"
                    | "access-control-request-method"
                    | "access-control-request-headers"
                    | "range"
                    | "user-agent"
                    | "cache-control"
                    | "pragma"
            )
        {
            continue;
        }
        // CDP represents repeated header fields as newline-separated values.
        for value in value
            .as_str()
            .ok_or_else(|| anyhow!("Invalid request header"))?
            .split('\n')
        {
            headers.push(json!({"name":name,"value":value}));
        }
    }
    // Only an explicit empty value clears Chromium's separately stored referrer.
    if matches!(overrides.get("referer"), Some(None)) {
        headers.push(json!({"name":"Referer","value":""}));
    }
    for (name, value) in overrides {
        if let Some(value) = value {
            headers.push(json!({"name":name,"value":value}));
        }
    }
    Ok(Value::Array(headers))
}

fn auth_response(entry: Option<&BasicAuth>, challenge: &Value, first_attempt: bool) -> Value {
    if first_attempt
        && challenge["source"] == "Server"
        && challenge["scheme"]
            .as_str()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("basic"))
        && let Some(entry) = entry
    {
        json!({"response": "ProvideCredentials", "username": entry.username, "password": entry.password})
    } else {
        json!({"response": "CancelAuth"})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(values: Value) -> Vec<Rule> {
        serde_json::from_value::<Vec<RequestOverride>>(values)
            .unwrap()
            .iter()
            .map(|rule| Rule::compile(rule).unwrap())
            .collect()
    }

    #[test]
    fn first_match_only_preserves_unmatched_requests_and_unmodified_headers() {
        let rules = rules(json!([
            {"from":r"https://cdn\.example/v(2)","regex":true,"to":"https://cdn.example/v1"},
            {"from":"https://cdn.example/v2","headers":{"X":"second"}},
            {"from":"https://cdn.example/v1","to":"https://cdn.example/v0"}
        ]));
        let run = |url| {
            continuation(
                &json!({"requestId":"id","request":{"url":url}}),
                &rules,
                &mut HashMap::new(),
            )
            .unwrap()
        };
        assert_eq!(
            run("https://cdn.example/v2"),
            json!({"requestId":"id","url":"https://cdn.example/v1"})
        );
        for url in [
            "https://cdn.example/v2?other",
            "data:,hello",
            "https://cdn.example/v20",
        ] {
            assert_eq!(run(url), json!({"requestId":"id"}));
        }
    }

    #[test]
    fn cross_origin_drops_original_credentials_and_private_headers() {
        let event = json!({"requestId":"id","request":{
            "url":"https://cdn.example/v2", "method":"PUT",
            "headers":{"Cookie":"private","Authorization":"private","X-App":"private",
                "Referer":"private","Content-Type":"text/plain","User-Agent":"test"}
        }});
        let params = continuation(&event, &rules(json!([{
            "from":"https://cdn.example/v2","to":"https://other.example/v1", "headers":{"X-Test":"one"}
        }])), &mut HashMap::new()).unwrap();
        assert!(!params.to_string().contains("private"));
        let headers = params["headers"].as_array().unwrap();
        assert!(headers.contains(&json!({"name":"Content-Type","value":"text/plain"})));
        assert!(headers.contains(&json!({"name":"x-test","value":"one"})));
        assert!(headers.contains(&json!({"name":"Referer","value":""})));
        assert!(
            continuation(
                &event,
                &rules(json!([{
                    "from":".*","regex":true,"to":"http://other.example/"
                }])),
                &mut HashMap::new()
            )
            .is_err()
        );
    }

    #[test]
    fn redirect_policy_moves_from_fetch_to_network_id_on_the_first_available_hop() {
        let rules = rules(json!([
            {"from":"https://first.example/a", "to":"https://other.example/b"},
            {"from":"https://first.example/c", "headers":{"Referer":"https://ref.example/"}}
        ]));
        for (path, filter) in [("a", true), ("c", false)] {
            let mut state = HashMap::new();
            let first = json!({"requestId":"fetch-1","request":{
                "url":format!("https://first.example/{path}"),"headers":{}
            }});
            continuation(&first, &rules, &mut state).unwrap();
            for (id, parent) in [("fetch-2", Some("fetch-1")), ("fetch-3", None)] {
                let event = json!({"requestId":id,"networkId":"network","redirectedRequestId":parent,
                    "request":{"url":"https://other.example/hop","headers":{"Referer":"old","X-App":"custom"}}});
                let params = continuation(&event, &rules, &mut state).unwrap();
                let headers = params["headers"].as_array().expect("redirect policy lost");
                assert!(headers.contains(&json!({"name":"Referer","value":""})));
                assert_eq!(headers.iter().any(|h| h["name"] == "X-App"), !filter);
            }
            assert!(!state.contains_key("fetch-1"));
        }
    }

    #[test]
    fn redirected_requests_inherit_filtering_not_the_original_rule() {
        let rules = rules(json!([
            {"from":"https://source.example/start","to":"https://other.example/one","headers":{"X-Hop":"first"}},
            {"from":"https://third.example/last","headers":{"X-Hop":"last"}}
        ]));
        let mut restricted = HashMap::new();
        let mut hop = |id: &str, parent: Option<&str>, url: &str| {
            let event = json!({"requestId":id,"redirectedRequestId":parent,"request":{
                "url":url,"headers":{"X-Private":"private","Referer":"private"}
            }});
            let params = continuation(&event, &rules, &mut restricted).unwrap();
            assert!(!params.to_string().contains("private"));
            params
        };
        assert!(
            hop("a", None, "https://source.example/start")
                .to_string()
                .contains("first")
        );
        assert_eq!(
            hop("independent", None, "https://other.example/two"),
            json!({"requestId":"independent"})
        );
        let second = hop("b", Some("a"), "https://other.example/two");
        assert_eq!(second["headers"], json!([{"name":"Referer","value":""}]));
        assert!(
            hop("c", Some("b"), "https://third.example/last")
                .to_string()
                .contains("last")
        );
        assert_eq!(
            restricted,
            HashMap::from([("c".into(), RedirectPolicy::FilterSourceHeaders)])
        );
    }

    #[test]
    fn credentials_are_never_sent_to_proxies_unknown_origins_or_repeated_challenges() {
        let entry = BasicAuth {
            origin: "https://example.com".into(),
            username: "user".into(),
            password: "secret".into(),
        };
        let server = json!({"source": "Server", "scheme": "basic"});
        assert_eq!(
            auth_response(Some(&entry), &server, true)["response"],
            "ProvideCredentials"
        );
        for response in [
            auth_response(None, &server, true),
            auth_response(Some(&entry), &server, false),
            auth_response(
                Some(&entry),
                &json!({"source": "Proxy", "scheme": "basic"}),
                true,
            ),
            auth_response(
                Some(&entry),
                &json!({"source": "Server", "scheme": "digest"}),
                true,
            ),
        ] {
            assert_eq!(response, json!({"response": "CancelAuth"}));
        }
    }

    #[test]
    fn canceled_request_protocol_errors_do_not_abort_authentication_loop() {
        for message in [
            "Session with given id not found.",
            "Target closed.",
            "Inspected target navigated or closed",
        ] {
            let error = anyhow!("CDP command failed: {message}");
            assert!(target_detached(&error) && is_canceled_request_error(&error));
        }
        assert!(!is_canceled_request_error(&anyhow!(
            "CDP command failed: Invalid header"
        )));
        assert!(is_canceled_request_error(&anyhow!(
            "CDP command failed: Invalid InterceptionId."
        )));
        assert!(!is_canceled_request_error(&anyhow!(
            "CDP connection closed during Fetch.continueRequest"
        )));
        assert!(!is_canceled_request_error(&anyhow!(
            "Timed out waiting for CDP Fetch.continueRequest"
        )));
    }
}
