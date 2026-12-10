use super::*;
use serde_json::json;
use std::{path::PathBuf, process::Command, sync::Arc, time::Instant};

const TOKEN: &str = "phc_test_project";
const DEADLINE: Duration = Duration::from_secs(10);

fn request(server: &tiny_http::Server) -> (tiny_http::Request, Value) {
    let mut request = server
        .recv_timeout(DEADLINE)
        .unwrap()
        .expect("loopback request");
    assert_eq!(request.method().as_str(), "POST");
    assert_eq!(request.url(), "/i/v1/analytics/events");
    let authorization = request
        .headers()
        .iter()
        .find(|header| header.field.equiv("Authorization"))
        .expect("project bearer token");
    assert_eq!(authorization.value.as_str(), format!("Bearer {TOKEN}"));
    let payload: Value = serde_json::from_reader(request.as_reader()).unwrap();
    assert!(payload.get("api_key").is_none());
    assert_eq!(payload["batch"].as_array().unwrap().len(), 1);
    (request, payload["batch"][0].clone())
}

fn acknowledge(request: tiny_http::Request, id: &str) {
    let body = json!({"results": { (id): {"result": "ok"} }});
    request
        .respond(tiny_http::Response::from_string(body.to_string()))
        .unwrap();
}

fn put(outbox: &Outbox, object: &str) -> Uuid {
    let event = anonymous_event(object, "finished", json!({"n": 17})).unwrap();
    let id = event.id;
    outbox.push(event).unwrap();
    id
}

#[tokio::test]
async fn statuses_retry_only_transient_errors_and_ack_only_the_sent_item() {
    let root = tempfile::tempdir().unwrap();
    let outbox = Outbox::new(root.path().into());
    let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
    let host = format!("http://{}", server.server_addr());
    let mut client = None;
    for (status, retry) in [
        (200, false),
        (400, false),
        (401, false),
        (403, false),
        (307, false),
        (408, true),
        (429, true),
        (500, true),
        (503, true),
    ] {
        let id = put(&outbox, "suite");
        let receiver = server.clone();
        let response = std::thread::spawn(move || {
            let (req, event) = request(&receiver);
            assert_eq!(event["uuid"], id.to_string());
            assert_eq!(event["event"], "regressify_suite_finished");
            assert_eq!(event["options"]["process_person_profile"], false);
            assert_eq!(event["properties"]["$geoip_disable"], true);
            if status == 200 {
                acknowledge(req, &id.to_string());
            } else {
                req.respond(tiny_http::Response::empty(status)).unwrap();
            }
        });
        deliver_one(&outbox, &mut client, &host, TOKEN, REQUEST_TIMEOUT)
            .await
            .unwrap();
        response.join().unwrap();
        let next = outbox
            .select(Utc::now().timestamp_millis() + 60_000)
            .unwrap();
        assert_eq!(
            matches!(next, Selection::Ready(p) if p.id == id),
            retry,
            "status {status}"
        );
        outbox.purge().unwrap();
    }
}

#[tokio::test]
async fn a_clock_rollback_after_selection_does_not_cost_an_attempt_or_the_event() {
    let root = tempfile::tempdir().unwrap();
    let outbox = Outbox::new(root.path().into());
    let mut event = anonymous_event("site", "deployed", json!({})).unwrap();
    let later = Utc::now().timestamp_millis() + 60_000;
    event.created_ms = later;
    let id = event.id;
    outbox.push(event).unwrap();
    let Selection::Ready(item) = outbox.select(later).unwrap() else {
        panic!("not selected")
    };
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let host = format!("http://{}", server.server_addr());
    let mut client = None;
    deliver_selected(
        &outbox,
        &mut client,
        &host,
        TOKEN,
        Duration::from_millis(200),
        item,
    )
    .await
    .unwrap();
    assert!(client.is_none());
    assert!(server.try_recv().unwrap().is_none());
    assert!(matches!(
        outbox.select(Utc::now().timestamp_millis()).unwrap(),
        Selection::Wait(_)
    ));
    assert!(matches!(outbox.select(later).unwrap(), Selection::Ready(p)
        if p.id == id && p.created_ms == later && p.attempts == 0 && p.due_ms == 0));
}

#[tokio::test]
async fn a_purge_between_selection_and_dispatch_prevents_the_request() {
    let root = tempfile::tempdir().unwrap();
    let outbox = Outbox::new(root.path().into());
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let host = format!("http://{}", server.server_addr());
    put(&outbox, "suite");
    let Selection::Ready(item) = outbox.select(Utc::now().timestamp_millis()).unwrap() else {
        panic!("not selected")
    };
    outbox.purge().unwrap();
    deliver_selected(
        &outbox,
        &mut None,
        &host,
        TOKEN,
        Duration::from_millis(200),
        item,
    )
    .await
    .unwrap();
    assert!(server.try_recv().unwrap().is_none());
    assert!(outbox.is_empty().unwrap());
}

#[tokio::test]
async fn connection_failures_and_stalled_requests_remain_queued() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let stalled = tiny_http::Server::http("127.0.0.1:0").unwrap();
    for address in [
        socket.local_addr().unwrap().to_string(),
        stalled.server_addr().to_string(),
    ] {
        let root = tempfile::tempdir().unwrap();
        let outbox = Outbox::new(root.path().into());
        let id = put(&outbox, "test");
        let started = Instant::now();
        deliver_one(
            &outbox,
            &mut None,
            &format!("http://{address}"),
            TOKEN,
            Duration::from_millis(200),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < DEADLINE);
        assert!(
            matches!(outbox.select(Utc::now().timestamp_millis() + 60_000).unwrap(),
            Selection::Ready(p) if p.id == id && p.attempts == 1)
        );
    }
    assert!(stalled.try_recv().unwrap().is_some());
}

#[test]
fn interrupted_sender_replays_the_original_event_without_blocking_producers() {
    const CHILD: &str = "REGRESSIFY_TEST_ANALYTICS_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let outbox = Outbox::new(root.clone());
        let host = std::env::var("REGRESSIFY_TEST_ANALYTICS_HOST").unwrap();
        let sender = spawn_worker(outbox.clone(), &host, TOKEN).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(enqueue(
                outbox,
                anonymous_event("suite", "finished", json!({"n":17})).unwrap(),
                || false,
                move |_| {
                    let _ = sender.try_send(());
                },
            ));
        std::fs::write(root.join("producer-returned"), []).unwrap();
        // Keep the process alive until the parent interrupts the in-flight request.
        std::thread::park_timeout(DEADLINE * 3);
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let outbox = Outbox::new(root.path().into());
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let host = format!("http://{}", server.server_addr());
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "analytics::delivery_tests::interrupted_sender_replays_the_original_event_without_blocking_producers"])
        .env(CHILD, root.path()).env("REGRESSIFY_TEST_ANALYTICS_HOST", &host)
        .spawn().unwrap();
    let (in_flight, original) = request(&server);
    let until = Instant::now() + DEADLINE;
    while !root.path().join("producer-returned").exists() {
        assert!(Instant::now() < until, "Producer waited for HTTP");
        std::thread::sleep(Duration::from_millis(10));
    }
    // A second process can enqueue while the request is stalled, but cannot send it twice.
    assert!(outbox.try_sender().unwrap().is_none());
    let second_id = put(&outbox, "report");
    child.kill().unwrap();
    child.wait().unwrap();
    drop(in_flight);
    let sender = spawn_worker(outbox.clone(), &host, TOKEN).unwrap();
    for previous in [Some(&original), None] {
        let (req, event) = request(&server);
        if let Some(original) = previous {
            assert_eq!(&event, original);
        } else {
            assert_eq!(event["uuid"], second_id.to_string());
            assert_eq!(event["event"], "regressify_report_finished");
        }
        acknowledge(req, event["uuid"].as_str().unwrap());
    }
    let until = Instant::now() + DEADLINE;
    while !outbox.is_empty().unwrap() {
        assert!(Instant::now() < until, "Acknowledged item was not removed");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(sender);
}

#[test]
#[ignore = "exercises the real 30-second HTTP deadline and retry backoff"]
fn real_worker_retries_three_times_then_defers_the_timed_out_event() {
    let root = tempfile::tempdir().unwrap();
    let outbox = Outbox::new(root.path().into());
    let id = put(&outbox, "report");
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let sender = spawn_worker(
        outbox.clone(),
        &format!("http://{}", server.server_addr()),
        TOKEN,
    )
    .unwrap();
    let (mut req, mut event) = request(&server);
    for (status, min_backoff) in [(503, Duration::from_secs(1)), (429, Duration::from_secs(2))] {
        assert_eq!(event["uuid"], id.to_string());
        let responded = Instant::now();
        req.respond(tiny_http::Response::empty(status)).unwrap();
        (req, event) = request(&server);
        assert!(
            responded.elapsed() + Duration::from_millis(30) >= min_backoff,
            "Retried {status} too early"
        );
    }
    assert_eq!(event["uuid"], id.to_string());
    let started = Instant::now();
    loop {
        if let Selection::Wait(delay) = outbox.select(Utc::now().timestamp_millis()).unwrap() {
            assert!(delay > Duration::from_secs(290));
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(35),
            "Request did not time out"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        started.elapsed() >= Duration::from_secs(29),
        "Request timed out early"
    );
    assert!(
        matches!(outbox.select(Utc::now().timestamp_millis() + 300_000).unwrap(),
        Selection::Ready(p) if p.id == id && p.attempts == 0)
    );
    drop(req);
    drop(sender);
}

#[tokio::test]
async fn a_saved_opt_out_blocks_retained_retries_even_when_its_purge_failed() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("analytics-disabled");
    let outbox =
        Outbox::new(root.path().join("analytics")).with_opt_out_marker(Some(marker.clone()));
    // A pending retry: one transient failure already recorded.
    let id = put(&outbox, "suite");
    outbox
        .finish(id, true, Utc::now().timestamp_millis() - 60_000)
        .unwrap();
    // Without an opt-out, dispatch proceeds.
    assert_eq!(
        outbox.dispatch_if_pending(id, async { 7 }).await.unwrap(),
        Some(7)
    );
    // The marker was saved but its purge failed, so the retry is still queued.
    std::fs::write(&marker, []).unwrap();
    let dispatched = outbox
        .dispatch_if_pending(id, async { panic!("Must not dispatch after opt-out") })
        .await
        .unwrap();
    assert!(dispatched.is_none());
    assert!(!outbox.is_empty().unwrap());
    // A running sender idles and retries the purge instead of uploading the retry.
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let host = format!("http://{}", server.server_addr());
    let wait = deliver_one(&outbox, &mut None, &host, TOKEN, REQUEST_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(wait, POLL_INTERVAL);
    assert!(server.try_recv().unwrap().is_none());
    assert!(outbox.is_empty().unwrap());
}

#[test]
fn an_opt_out_waits_for_a_dispatch_that_passed_its_check_before_the_marker_existed() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("analytics-disabled");
    let outbox =
        Outbox::new(root.path().join("analytics")).with_opt_out_marker(Some(marker.clone()));
    let id = put(&outbox, "suite");
    let (entered, in_lock) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let dispatcher = {
        let outbox = outbox.clone();
        std::thread::spawn(move || {
            // The first poll runs under the queue lock, after the marker check passed.
            let request = std::future::poll_fn(move |_| {
                entered.send(()).unwrap();
                released.recv().unwrap();
                std::task::Poll::Ready(1)
            });
            futures::executor::block_on(outbox.dispatch_if_pending(id, request)).unwrap()
        })
    };
    in_lock.recv_timeout(DEADLINE).unwrap();
    let opting_out = {
        let (outbox, marker) = (outbox.clone(), marker.clone());
        std::thread::spawn(move || {
            set_opt_out_using(true, Some(outbox), || set_marker_opt_out(&marker, true))
        })
    };
    // Opt-out cannot record the marker, or return, while that dispatch holds the lock.
    std::thread::sleep(Duration::from_millis(300));
    assert!(!marker.exists());
    assert!(!opting_out.is_finished());
    release.send(()).unwrap();
    assert_eq!(dispatcher.join().unwrap(), Some(1));
    opting_out.join().unwrap().unwrap();
    assert!(marker.is_file());
    assert!(outbox.is_empty().unwrap());
}
