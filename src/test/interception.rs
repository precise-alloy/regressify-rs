use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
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

use super::cdp::{Checkpoint, Client, RequestFailure, RequestRegistration, RequestTarget};

pub(super) struct Interception {
    pub session: Arc<str>,
    pub checkpoint: Checkpoint,
    pub failure: RequestFailure,
    original_session: Option<RequestRegistration>,
    task: tokio::task::JoinHandle<Result<()>>,
    popup_ready: Option<tokio::sync::oneshot::Sender<()>>,
}

// Fetch is session-scoped. Authentication and rewrites must share one listener:
// two listeners could race to resume the same request with different parameters.
#[derive(Clone, Default)]
pub(super) struct Policy {
    entries: Arc<[BasicAuth]>,
    rules: Arc<[Rule]>,
    failure: RequestFailure,
    // A document redirect can move from a child session to its parent before
    // the next pause. Network request IDs follow the chain across that swap.
    redirects: Arc<tokio::sync::Mutex<Redirects>>,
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

    pub fn override_failure(&self) -> Option<RequestFailure> {
        self.overrides_requests().then(|| self.failure.clone())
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
        self.install_session(
            client,
            &session,
            RequestTarget::Original,
            page.target_id().as_ref(),
        )
        .await
    }

    pub(super) async fn install_session(
        &self,
        client: Client,
        session: &str,
        target: RequestTarget,
        target_id: &str,
    ) -> Result<Option<Interception>> {
        let commands = self.commands(target == RequestTarget::Popup);
        if commands.is_empty() {
            return Ok(None);
        }
        let listener = self.listen(client.clone(), session, target, target_id)?;
        client.call_all(session, commands).await?;
        listener.check()?;
        Ok(Some(listener))
    }

    fn listen(
        &self,
        client: Client,
        session: &str,
        target: RequestTarget,
        target_id: &str,
    ) -> Result<Interception> {
        let Self {
            entries,
            rules,
            redirects,
            ..
        } = self.clone();
        let id: Arc<str> = session.into();
        let session = id.clone();
        // Override failures outlive child sessions. Basic Auth alone only
        // affects the listener for the tab that lost the event.
        let listener_failure = self.override_failure().unwrap_or_default();
        let failure = listener_failure.clone();
        let (mut events, checkpoint) =
            client.request_events(id.clone(), failure.clone(), target)?;
        // A stopped Basic Auth listener is a tab-local failure, but the original
        // session can still detach later. Observe it until scenario teardown.
        let original_session = if target == RequestTarget::Original {
            events.take_registration()
        } else {
            None
        };
        let (popup_ready, mut ready) =
            if target == RequestTarget::Popup && self.overrides_requests() {
                let (send, receive) = tokio::sync::oneshot::channel();
                (Some(send), Some((target_id.to_owned(), receive)))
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
                    .map_err(|_| anyhow!("Fetch event stream closed"))?;
                // Chromium uses the popup target ID for its main frame.
                // Same-session iframes also emit Document events.
                let popup_main_frame = ready.as_ref().is_some_and(|(main_frame, _)| {
                    event.params["frameId"].as_str() == Some(main_frame.as_str())
                });
                match event.method.as_str() {
                    "Network.requestWillBeSent"
                        if popup_main_frame
                            && document_id.is_none()
                            && event.params["type"] == "Document" =>
                    {
                        document_id = event.params["requestId"].as_str().map(str::to_owned);
                    }
                    "Network.loadingFinished" | "Network.loadingFailed" => {
                        if let Some(id) = event.params["requestId"].as_str() {
                            redirects.lock().await.take(Some(id), None);
                        }
                    }
                    "Fetch.requestPaused" => {
                        // Chromium can defer Network.enable's reply until the initial
                        // document commits. Only its matching Network event proves
                        // that tracking is already active.
                        let tracked_document = popup_main_frame
                            && event.params["resourceType"] == "Document"
                            && document_id
                                .as_deref()
                                .is_some_and(|id| event.params["networkId"] == id);
                        if !tracked_document && let Some((_, ack)) = ready.take() {
                            ack.await
                                .map_err(|_| anyhow!("Popup setup was cancelled"))?;
                        }
                        let params =
                            continuation(&event.params, &rules, &mut *redirects.lock().await);
                        let submitted = params.is_ok();
                        let pass_through = params.as_ref().is_ok_and(|params| {
                            params.get("url").is_none() && params.get("headers").is_none()
                        });
                        let message = if pass_through {
                            "Cannot continue browser request"
                        } else {
                            "Cannot apply browser request override"
                        };
                        let result = match params {
                            Ok(params) => {
                                client
                                    .continue_fetch(
                                        &session,
                                        "Fetch.continueRequest",
                                        params,
                                        &failure,
                                        message,
                                    )
                                    .await
                            }
                            Err(error) => Err(error),
                        };
                        if let Err(error) = result {
                            // Compilation and timeout failures have no CDP reply.
                            let canceled = is_canceled_request_error(&error);
                            if !canceled {
                                failure.record(message);
                            }
                            if submitted && let Some(id) = event.params["requestId"].as_str() {
                                redirects.lock().await.take(None, Some(id));
                            }
                            if canceled {
                                continue;
                            }
                            if pass_through {
                                return Err(error);
                            }
                            // Do not send the original request on failure or leave navigation paused.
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
                        let message = "Cannot continue browser authentication";
                        if let Err(error) = client
                            .continue_fetch(
                                &session,
                                "Fetch.continueWithAuth",
                                json!({"requestId": request_id, "authChallengeResponse": response}),
                                &failure,
                                message,
                            )
                            .await
                            && !is_canceled_request_error(&error)
                        {
                            failure.record(message);
                            return Err(error);
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(Interception {
            session: id,
            checkpoint,
            task,
            original_session,
            failure: listener_failure,
            popup_ready,
        })
    }
}

impl Interception {
    pub fn check_original_session(&self) -> Result<()> {
        anyhow::ensure!(
            self.original_session
                .as_ref()
                .is_some_and(RequestRegistration::attached),
            "Original page lost its Fetch session"
        );
        Ok(())
    }

    pub fn confirm_popup_setup(&mut self) -> Result<()> {
        if let Some(ready) = self.popup_ready.take() {
            ready
                .send(())
                .map_err(|_| anyhow!("Popup request handler stopped during setup"))?;
        }
        self.check()
    }

    pub fn check(&self) -> Result<()> {
        self.failure.check()?;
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

pub(super) fn is_canceled_request_error(error: &anyhow::Error) -> bool {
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

// Fetch-only requests may never receive a terminal Network event. Bound the
// shared capture state without discarding a still-live redirect's protections.
const MAX_REDIRECT_CHAINS: usize = 4096;

#[derive(Default)]
struct Redirects {
    by_fetch: HashMap<String, (RedirectPolicy, Option<String>)>,
    by_network: HashMap<String, String>,
}

impl Redirects {
    // Each hop replaces the prior Fetch ID. Keep the last known Network ID
    // through Fetch-only hops so terminal events can still clear both indexes.
    fn take(
        &mut self,
        network: Option<&str>,
        prior: Option<&str>,
    ) -> Option<(RedirectPolicy, Option<String>)> {
        let fetch = network
            .and_then(|id| self.by_network.get(id).map(String::as_str))
            .or(prior)?;
        let entry = self.by_fetch.remove(fetch)?;
        if let Some(id) = &entry.1 {
            self.by_network.remove(id);
        }
        Some(entry)
    }

    fn track(
        &mut self,
        fetch: &str,
        network: Option<String>,
        policy: RedirectPolicy,
    ) -> Result<()> {
        anyhow::ensure!(
            self.by_fetch.len() < MAX_REDIRECT_CHAINS,
            "request override redirect tracking limit exceeded"
        );
        anyhow::ensure!(
            !self.by_fetch.contains_key(fetch)
                && network
                    .as_ref()
                    .is_none_or(|id| !self.by_network.contains_key(id)),
            "request override redirect ID is already in use"
        );
        if let Some(id) = &network {
            self.by_network.insert(id.clone(), fetch.to_owned());
        }
        self.by_fetch.insert(fetch.to_owned(), (policy, network));
        Ok(())
    }
}

fn continuation(event: &Value, rules: &[Rule], redirects: &mut Redirects) -> Result<Value> {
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
    let previous = redirects.take(network, event["redirectedRequestId"].as_str());
    let filter = matches!(previous, Some((RedirectPolicy::FilterSourceHeaders, _)))
        || url
            .as_ref()
            .is_some_and(|url| url.origin() != source.origin());
    if filter || previous.is_some() || headers.contains_key("referer") {
        let fetch = event["requestId"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing Fetch request ID"))?;
        let policy = if filter {
            RedirectPolicy::FilterSourceHeaders
        } else {
            RedirectPolicy::ClearReferer
        };
        let network = network
            .map(str::to_owned)
            .or_else(|| previous.and_then(|(_, id)| id));
        redirects.track(fetch, network, policy)?;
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
                &mut Redirects::default(),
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
        }])), &mut Redirects::default()).unwrap();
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
                &mut Redirects::default()
            )
            .is_err()
        );
    }

    #[test]
    fn fetch_only_chains_fail_closed_at_capacity_without_evicting_redirects() {
        let rules = rules(
            json!([{"from":"https://source.example/start", "to":"https://other.example/one"}]),
        );
        let mut redirects = Redirects::default();
        let start = |id| {
            json!({"requestId":format!("request-{id}"),"request":{
                "url":"https://source.example/start","headers":{}
            }})
        };
        for id in 0..MAX_REDIRECT_CHAINS {
            continuation(&start(id), &rules, &mut redirects).unwrap();
        }
        assert!(continuation(&start(MAX_REDIRECT_CHAINS), &rules, &mut redirects).is_err());
        let hop = json!({"requestId":"next", "redirectedRequestId":"request-0","networkId":"net",
            "request":{"url":"https://other.example/two","headers":{"X-Private":"private"}}});
        let params = continuation(&hop, &rules, &mut redirects).unwrap();
        assert_eq!(params["headers"], json!([{"name":"Referer","value":""}]));
        redirects.take(Some("net"), None);
        assert!(
            redirects
                .track(
                    "request-1",
                    Some("other".into()),
                    RedirectPolicy::ClearReferer
                )
                .is_err()
        );
        assert!(!redirects.by_network.contains_key("other"));
        continuation(&start(MAX_REDIRECT_CHAINS), &rules, &mut redirects).unwrap();
    }

    #[test]
    fn fetch_only_redirect_keeps_a_network_policy_for_subsequent_hops() {
        let rules = rules(json!([
            {"from":"https://first.example/a","to":"https://other.example/one"},
            {"from":"https://first.example/b","headers":{"Referer":"https://ref.example/"}}
        ]));
        for (path, filtered) in [("a", true), ("b", false)] {
            let mut state = Default::default();
            let start = json!({"requestId":"first","networkId":"stable","request":{
                "url":format!("https://first.example/{path}"),"headers":{}
            }});
            continuation(&start, &rules, &mut state).unwrap();
            for event in [
                json!({"requestId":"second","redirectedRequestId":"first"}),
                json!({"requestId":"third","networkId":"stable"}),
                json!({"requestId":"fourth","redirectedRequestId":"third","networkId":"changed"}),
            ] {
                let mut event = event;
                event["request"] = json!({"url":"https://other.example/hop",
                    "headers":{"X-Original":"custom","Referer":"old"}});
                let params = continuation(&event, &rules, &mut state).unwrap();
                let headers = params["headers"].as_array().expect("lost redirect policy");
                assert!(headers.contains(&json!({"name":"Referer","value":""})));
                assert_eq!(headers.iter().any(|h| h["name"] == "X-Original"), !filtered);
                assert_eq!(state.by_network.len(), 1);
                assert_eq!(state.by_fetch.len(), 1);
            }
            assert!(state.take(Some("stable"), None).is_none());
            assert!(state.take(Some("changed"), None).is_some());
            assert!(state.by_fetch.is_empty() && state.by_network.is_empty());
        }
    }

    #[test]
    fn redirect_policy_moves_from_fetch_to_network_id_on_the_first_available_hop() {
        let rules = rules(json!([
            {"from":"https://first.example/a", "to":"https://other.example/b"},
            {"from":"https://first.example/c", "headers":{"Referer":"https://ref.example/"}}
        ]));
        for (path, filter) in [("a", true), ("c", false)] {
            let mut state = Redirects::default();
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
            assert!(!state.by_fetch.contains_key("fetch-1"));
            assert!(state.take(Some("network"), None).is_some());
            assert!(state.by_fetch.is_empty() && state.by_network.is_empty());
        }
    }

    #[test]
    fn redirected_requests_inherit_filtering_not_the_original_rule() {
        let rules = rules(json!([
            {"from":"https://source.example/start","to":"https://other.example/one","headers":{"X-Hop":"first"}},
            {"from":"https://third.example/last","headers":{"X-Hop":"last"}}
        ]));
        let mut restricted = Redirects::default();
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
            restricted.take(None, Some("c")),
            Some((RedirectPolicy::FilterSourceHeaders, None))
        );
        assert!(restricted.by_fetch.is_empty() && restricted.by_network.is_empty());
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
