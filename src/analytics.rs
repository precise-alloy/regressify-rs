mod outbox;

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{Mutex, mpsc},
    time::Duration,
};

use chrono::Utc;
use outbox::{Outbox, Pending, Selection};
use posthog_rs::{Client, ClientOptionsBuilder, Error, Event};
use serde_json::Value;
use uuid::Uuid;

const HOST: &str = "https://us.i.posthog.com";
const PROJECT_TOKEN: &str = "phc_rFcdnV8w5LESQjpYoi2Psy7npbXMicUtNt32CnUpg4yk";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_secs(30);

static WORKER: Mutex<Option<mpsc::SyncSender<()>>> = Mutex::new(None);

fn local_outbox() -> Option<Outbox> {
    // Test-launched binaries are not cfg(test). They must neither replay nor
    // purge the user's queue, even when the child inherits DO_NOT_TRACK.
    if std::env::var_os("REGRESSIFY_TEST_NO_ANALYTICS").as_deref() == Some(OsStr::new("1")) {
        return None;
    }
    Some(
        Outbox::new(
            directories::BaseDirs::new()?
                .data_local_dir()
                .join("regressify")
                .join("analytics"),
        )
        .with_opt_out_marker(opt_out_marker()),
    )
}

/// Resume pending delivery without collecting a launch event. Opt-out purges
/// synchronously so even a short-lived CLI invocation honors it before exit.
pub fn start() {
    if cfg!(test) {
        return;
    }
    if let Some(outbox) = local_outbox() {
        start_using(outbox, opted_out());
    }
}

fn start_using(outbox: Outbox, disabled: bool) {
    if disabled {
        let _ = outbox.purge();
    } else {
        wake(outbox);
    }
}

/// `DO_NOT_TRACK=1` or the stored opt-out marker. Performs filesystem I/O.
fn opted_out() -> bool {
    environment_opted_out() || opt_out_marker().is_some_and(|marker| marker_opts_out(&marker))
}

/// The Windows installer, install.sh, and the desktop About toggle create this empty file
/// when the user opts out; it is the only stored copy of that choice. It must stay in sync
/// with `{localappdata}\regressify` in installer/regressify.iss and the data directory
/// computed by website/public/install.sh. It sits beside the `analytics` outbox directory.
pub fn opt_out_marker() -> Option<PathBuf> {
    // Like the outbox, test-launched binaries must not read or change the user's choice.
    if std::env::var_os("REGRESSIFY_TEST_NO_ANALYTICS").as_deref() == Some(OsStr::new("1")) {
        return None;
    }
    directories::BaseDirs::new().map(|directories| {
        directories
            .data_local_dir()
            .join("regressify")
            .join("analytics-disabled")
    })
}

/// Whether `DO_NOT_TRACK=1` disables tracking regardless of the stored choice.
pub fn environment_opted_out() -> bool {
    do_not_track(std::env::var_os("DO_NOT_TRACK").as_deref())
}

fn do_not_track(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

/// Whether the marker at `marker` disables tracking. Performs filesystem I/O.
/// Any entry counts, and so does an error other than NotFound: when the opt-out cannot be
/// ruled out, privacy wins over delivering events.
pub fn marker_opts_out(marker: &Path) -> bool {
    match std::fs::symlink_metadata(marker) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Records (`true`) or clears (`false`) the opt-out marker for the About toggle. Opting out
/// also purges pending events, as `DO_NOT_TRACK=1` does at launch. Performs filesystem I/O.
pub fn set_opt_out(marker: &Path, opt_out: bool) -> std::io::Result<()> {
    // Unit tests never touch the user's queue; they exercise the outbox through
    // set_opt_out_using with a temporary one.
    set_opt_out_using(
        opt_out,
        if cfg!(test) { None } else { local_outbox() },
        || set_marker_opt_out(marker, opt_out),
    )
}

/// `write` records the marker; tests inject failures that are portable across platforms.
fn set_opt_out_using(
    opt_out: bool,
    outbox: Option<Outbox>,
    write: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    match outbox {
        // Ordering the marker write against dispatch needs the queue lock (Outbox::opt_out).
        Some(outbox) if opt_out => outbox.opt_out(write),
        _ => write(),
    }
}

fn set_marker_opt_out(marker: &Path, opt_out: bool) -> std::io::Result<()> {
    if opt_out {
        // An entry that already opts out is kept as is. Check first: Windows reports
        // create_new on an existing directory as PermissionDenied, not AlreadyExists.
        if marker_opts_out(marker) {
            return Ok(());
        }
        if let Some(parent) = marker.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // create_new never follows or truncates an entry created since the check above.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(marker)
        {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
            _ => Ok(()),
        }
    } else {
        // remove_file deletes a symlink itself, never its target. A directory fails here,
        // so the caller can report that tracking remains disabled.
        match std::fs::remove_file(marker) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

/// Queue an anonymous `regressify_[object]_[verb]` event. Callers must exclude
/// credentials and personal data. Only the local write is awaited, never HTTP.
/// Skipped with `DO_NOT_TRACK=1` or while the opt-out marker exists.
pub async fn capture(object: &str, verb: &str, properties: Value) {
    if cfg!(test) || opted_out() {
        return;
    }
    let (Some(outbox), Some(event)) = (local_outbox(), anonymous_event(object, verb, properties))
    else {
        return;
    };
    enqueue(outbox, event, opted_out, wake).await;
}

/// The early `opted_out` check in `capture` avoids work; the recheck under the queue lock
/// is what keeps an opt-out recorded meanwhile (e.g. from About) from being followed by a
/// queued, and then delivered, event.
async fn enqueue(
    outbox: Outbox,
    event: Pending,
    opted_out: impl FnOnce() -> bool + Send + 'static,
    wake: impl FnOnce(Outbox) + Send + 'static,
) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let _ = runtime
            .spawn_blocking(move || {
                if let Ok(true) = outbox.push_unless(event, opted_out) {
                    wake(outbox);
                }
            })
            .await;
    }
}

fn wake(outbox: Outbox) {
    if let Ok(mut worker) = WORKER.lock() {
        wake_or_restart(&mut worker, || spawn_worker(outbox, HOST, PROJECT_TOKEN));
    }
}

fn wake_or_restart(
    worker: &mut Option<mpsc::SyncSender<()>>,
    spawn: impl FnOnce() -> std::io::Result<mpsc::SyncSender<()>>,
) {
    if let Some(sender) = worker
        && !matches!(
            sender.try_send(()),
            Err(mpsc::TrySendError::Disconnected(_))
        )
    {
        return;
    }
    // A new worker checks the queue before waiting for its first signal.
    *worker = spawn().ok();
}

fn valid_part(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn anonymous_event(object: &str, verb: &str, properties: Value) -> Option<Pending> {
    if !valid_part(object) || !valid_part(verb) {
        return None;
    }
    let Value::Object(mut properties) = properties else {
        return None;
    };
    properties.insert("app_version".into(), env!("CARGO_PKG_VERSION").into());
    Some(Pending {
        id: Uuid::new_v4(),
        created_ms: Utc::now().timestamp_millis(),
        object: object.to_owned(),
        verb: verb.to_owned(),
        properties,
        attempts: 0,
        due_ms: 0,
    })
}

impl Pending {
    fn wire_event(&self) -> Result<Event, PrepareError> {
        if !valid_part(&self.object) || !valid_part(&self.verb) {
            return Err(PrepareError::Invalid);
        }
        // Both identifiers are event-scoped. Replay never creates a new identity.
        let mut event = Event::new(
            format!("regressify_{}_{}", self.object, self.verb),
            self.id.to_string(),
        );
        event.set_uuid(self.id);
        let timestamp = chrono::DateTime::from_timestamp_millis(self.created_ms)
            .ok_or(PrepareError::Invalid)?;
        // The clock can move behind the selected event. Defer it without spending a retry.
        if timestamp > Utc::now() {
            return Err(PrepareError::FutureTimestamp);
        }
        event
            .set_timestamp(timestamp)
            .map_err(|_| PrepareError::Invalid)?;
        for (key, value) in &self.properties {
            event
                .insert_prop(key, value)
                .map_err(|_| PrepareError::Invalid)?;
        }
        event
            .insert_prop("$process_person_profile", false)
            .map_err(|_| PrepareError::Invalid)?;
        event
            .insert_prop("$geoip_disable", true)
            .map_err(|_| PrepareError::Invalid)?;
        Ok(event)
    }
}

#[derive(Debug)]
enum PrepareError {
    Invalid,
    FutureTimestamp,
}

fn spawn_worker(outbox: Outbox, host: &str, token: &str) -> std::io::Result<mpsc::SyncSender<()>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let (host, token) = (host.to_owned(), token.to_owned());
    std::thread::Builder::new()
        .name("analytics".into())
        .spawn(move || {
            // Own the runtime and silence its entire lifetime, including HTTP cleanup.
            tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let mut client = None;
                loop {
                    let wait = runtime
                        .block_on(deliver_one(
                            &outbox,
                            &mut client,
                            &host,
                            &token,
                            REQUEST_TIMEOUT,
                        ))
                        .unwrap_or(POLL_INTERVAL);
                    if matches!(
                        receiver.recv_timeout(wait.min(POLL_INTERVAL)),
                        Err(mpsc::RecvTimeoutError::Disconnected)
                    ) {
                        break;
                    }
                }
            });
        })?;
    Ok(sender)
}

async fn deliver_one(
    outbox: &Outbox,
    client: &mut Option<Client>,
    host: &str,
    token: &str,
    timeout: Duration,
) -> anyhow::Result<Duration> {
    // Only senders take this lock. Neither capture nor opt-out waits on the network.
    let Some(_sender) = outbox.try_sender()? else {
        return Ok(POLL_INTERVAL);
    };
    // A saved opt-out whose purge failed leaves events behind. Retry the purge and idle
    // instead of selecting them; dispatch_if_pending also refuses them under the lock.
    if outbox.opted_out() {
        let _ = outbox.purge();
        return Ok(POLL_INTERVAL);
    }
    let item = match outbox.select(Utc::now().timestamp_millis())? {
        Selection::Wait(delay) => return Ok(delay),
        Selection::Ready(item) => item,
    };
    deliver_selected(outbox, client, host, token, timeout, item).await?;
    Ok(Duration::ZERO)
}

async fn deliver_selected(
    outbox: &Outbox,
    client: &mut Option<Client>,
    host: &str,
    token: &str,
    timeout: Duration,
    item: Pending,
) -> anyhow::Result<()> {
    let event = match item.wire_event() {
        Ok(event) => event,
        Err(PrepareError::FutureTimestamp) => return Ok(()),
        Err(PrepareError::Invalid) => {
            return outbox.finish(item.id, false, Utc::now().timestamp_millis());
        }
    };
    let client = match client {
        Some(client) => client,
        None => {
            let builder = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never());
            #[cfg(test)]
            let builder = builder.no_proxy();
            let http = builder.build()?;
            // The SDK also creates an idle transport thread. Supply its client
            // so a fallible TLS/runtime setup cannot log outside our silent scope.
            let (host, token) = (host.to_owned(), token.to_owned());
            let options = tokio::task::spawn_blocking(move || {
                tracing::subscriber::with_default(
                    tracing::subscriber::NoSubscriber::default(),
                    || -> anyhow::Result<_> {
                        let builder = reqwest::blocking::Client::builder();
                        #[cfg(test)]
                        let builder = builder.no_proxy();
                        Ok(ClientOptionsBuilder::default()
                            .host(host.as_str())
                            .api_key(token)
                            .request_timeout_seconds(REQUEST_TIMEOUT.as_secs())
                            .max_capture_attempts(1)
                            .http_client(http)
                            .blocking_http_client(builder.build()?)
                            .disable_geoip(true)
                            .is_server(false)
                            .on_error(|_| {})
                            .build()?)
                    },
                )
            })
            .await??;
            client.insert(posthog_rs::client(options).await)
        }
    };
    let send = tokio::time::timeout(timeout, client.capture_immediate(event));
    let Some(result) = outbox.dispatch_if_pending(item.id, send).await? else {
        return Ok(());
    };
    let retry = match result {
        Ok(Ok(summary)) => summary.submitted() != 1 || !summary.all_persisted(),
        Ok(Err(error)) => retryable(&error),
        Err(_) => true,
    };
    outbox.finish(item.id, retry, Utc::now().timestamp_millis())
}

fn retryable(error: &Error) -> bool {
    match error {
        Error::RateLimit | Error::ServerError { .. } => true,
        Error::Connection(message) => {
            // The SDK exposes unmapped HTTP statuses (including 403 and
            // 408) as Connection, with this prefix, rather than a typed status.
            let status = message
                .strip_prefix("Unexpected HTTP status ")
                .and_then(|rest| rest.split_once(':'))
                .and_then(|(code, _)| code.parse::<u16>().ok());
            matches!(status, None | Some(408 | 429 | 500..=599))
        }
        Error::BadRequest(_)
        | Error::Unauthorized
        | Error::BillingLimitExceeded(_)
        | Error::InvalidTimestamp(_)
        | Error::Serialization(_) => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anonymous_events_preserve_properties_without_person_profiles() {
        let event = anonymous_event(
            "site",
            "deployed",
            json!({
                "url": "https://reports.example.com/",
                "provider": "netlify",
                "$process_person_profile": true,
                "$geoip_disable": false,
            }),
        )
        .unwrap()
        .wire_event()
        .unwrap();
        assert_eq!(event.event_name(), "regressify_site_deployed");
        assert!(uuid::Uuid::parse_str(event.distinct_id()).is_ok());
        assert_eq!(event.properties()["url"], "https://reports.example.com/");
        assert_eq!(event.properties()["provider"], "netlify");
        assert_eq!(event.properties()["app_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(event.properties()["$process_person_profile"], false);
        assert_eq!(event.properties()["$geoip_disable"], true);
    }

    #[test]
    fn events_have_independent_anonymous_identities() {
        let first = anonymous_event("application", "started", json!({})).unwrap();
        let second = anonymous_event("application", "started", json!({})).unwrap();
        assert_ne!(first.id, second.id);
    }

    #[test]
    fn non_object_properties_are_not_captured() {
        for properties in [Value::Null, json!([]), json!("invalid"), json!(1)] {
            assert!(anonymous_event("application", "started", properties).is_none());
        }
    }

    #[test]
    fn event_names_always_use_the_regressify_object_verb_format() {
        for (object, verb) in [("site", "deployed"), ("test_suite", "run_started")] {
            let event = anonymous_event(object, verb, json!({}))
                .unwrap()
                .wire_event()
                .unwrap();
            assert_eq!(event.event_name(), format!("regressify_{object}_{verb}"));
            assert!(!event.event_name().contains(' '));
        }
        for (object, verb) in [
            ("", "started"),
            ("site", ""),
            ("regressify site", "deployed"),
            ("site", "deployed url"),
            ("site\n", "deployed"),
            ("site", "deployed\0"),
        ] {
            assert!(anonymous_event(object, verb, json!({})).is_none());
        }
    }

    #[test]
    fn missing_runtime_skips_tracking() {
        let root = tempfile::tempdir().unwrap();
        futures::executor::block_on(enqueue(
            Outbox::new(root.path().join("analytics")),
            anonymous_event("application", "started", json!({})).unwrap(),
            || false,
            |_| panic!("Must not start a sender"),
        ));
        assert!(!root.path().join("analytics").exists());
    }

    #[test]
    fn a_later_wake_recovers_failed_or_disconnected_workers_but_notifies_live_ones_once() {
        let mut worker = None;
        wake_or_restart(&mut worker, || {
            Err(std::io::Error::other("thread unavailable"))
        });
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        wake_or_restart(&mut worker, || Ok(sender));
        let (sender, receiver) = mpsc::sync_channel(1);
        wake_or_restart(&mut worker, || Ok(sender));
        for _ in 0..2 {
            wake_or_restart(&mut worker, || panic!("must reuse the live worker"));
        }
        assert_eq!(receiver.try_recv(), Ok(()));
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    #[test]
    fn do_not_track_is_respected() {
        assert!(do_not_track(Some(OsStr::new("1"))));
        for value in [None, Some(OsStr::new("")), Some(OsStr::new("0"))] {
            assert!(!do_not_track(value));
        }
    }

    #[test]
    fn installer_marker_opts_out_regardless_of_its_kind() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, "").unwrap();
        let folder = directory.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        for marker in [&file, &folder] {
            assert!(marker_opts_out(marker));
        }
    }

    #[test]
    fn unreadable_marker_locations_opt_out_but_missing_markers_do_not() {
        let directory = tempfile::tempdir().unwrap();
        // Each path makes the lookup fail with an error other than NotFound, so the
        // opt-out cannot be ruled out. Windows reports a file used as a parent as
        // NotFound, so it uses an invalid file name instead.
        #[cfg(unix)]
        let unreadable = {
            let parent = directory.path().join("regressify");
            std::fs::write(&parent, "").unwrap();
            parent.join("analytics-disabled")
        };
        #[cfg(windows)]
        let unreadable = directory.path().join("analytics<disabled");
        assert!(marker_opts_out(&unreadable));
        assert!(!marker_opts_out(
            &directory.path().join("missing").join("analytics-disabled")
        ));
        // An unreadable location is left alone rather than written through.
        set_marker_opt_out(&unreadable, true).unwrap();
    }

    #[test]
    fn marker_toggle_creates_and_clears_the_opt_out() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory
            .path()
            .join("missing")
            .join("regressify")
            .join("analytics-disabled");
        set_marker_opt_out(&marker, false).unwrap();
        assert!(!marker_opts_out(&marker));
        set_marker_opt_out(&marker, true).unwrap();
        assert!(marker.is_file());
        assert!(marker_opts_out(&marker));
        assert_eq!(std::fs::read(&marker).unwrap(), b"");
        set_marker_opt_out(&marker, true).unwrap();
        assert!(marker_opts_out(&marker));
        set_marker_opt_out(&marker, false).unwrap();
        assert!(!marker.exists());
        assert!(!marker_opts_out(&marker));
        set_marker_opt_out(&marker, false).unwrap();
    }

    #[test]
    fn marker_toggle_preserves_existing_entries_and_reports_undeletable_ones() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("analytics-disabled");
        std::fs::write(&file, "kept").unwrap();
        set_marker_opt_out(&file, true).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"kept");
        let folder = directory.path().join("folder-marker");
        std::fs::create_dir(&folder).unwrap();
        set_marker_opt_out(&folder, true).unwrap();
        assert!(set_marker_opt_out(&folder, false).is_err());
        assert!(marker_opts_out(&folder));
    }

    #[test]
    fn marker_lives_in_the_shared_regressify_data_directory() {
        let marker = opt_out_marker().unwrap();
        assert_eq!(marker.file_name().unwrap(), "analytics-disabled");
        assert_eq!(marker.parent().unwrap().file_name().unwrap(), "regressify");
        assert_eq!(
            marker.parent().unwrap().parent().unwrap(),
            directories::BaseDirs::new().unwrap().data_local_dir()
        );
    }

    #[test]
    fn opting_out_purges_pending_events_but_opting_in_keeps_them() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory
            .path()
            .join("regressify")
            .join("analytics-disabled");
        let outbox = || Outbox::new(directory.path().join("regressify").join("analytics"));
        outbox()
            .push(anonymous_event("site", "deployed", json!({})).unwrap())
            .unwrap();
        set_opt_out_using(false, Some(outbox()), || set_marker_opt_out(&marker, false)).unwrap();
        assert!(!outbox().is_empty().unwrap());
        set_opt_out_using(true, Some(outbox()), || set_marker_opt_out(&marker, true)).unwrap();
        assert!(marker.is_file());
        assert!(outbox().is_empty().unwrap());
    }

    #[test]
    fn a_failed_opt_out_write_reports_the_error_and_keeps_pending_events() {
        let directory = tempfile::tempdir().unwrap();
        let outbox = || Outbox::new(directory.path().join("analytics"));
        outbox()
            .push(anonymous_event("site", "deployed", json!({})).unwrap())
            .unwrap();
        // Inject the failure: filesystem fixtures differ by platform (Unix reports a file
        // used as a parent as NotADirectory, which already counts as opted out).
        let result = set_opt_out_using(true, Some(outbox()), || {
            Err(std::io::Error::other("marker write failed"))
        });
        assert_eq!(result.unwrap_err().to_string(), "marker write failed");
        assert!(!outbox().is_empty().unwrap());
    }

    #[tokio::test]
    async fn an_enqueue_that_loses_the_race_with_opt_out_is_dropped_under_the_queue_lock() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("analytics-disabled");
        let outbox = || Outbox::new(directory.path().join("analytics"));
        let event = || anonymous_event("site", "deployed", json!({})).unwrap();
        let recheck = || {
            let marker = marker.clone();
            move || marker_opts_out(&marker)
        };
        // Before opt-out the write lands and wakes a sender; the opt-out purge erases it.
        let woke = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = woke.clone();
        enqueue(outbox(), event(), recheck(), move |_| {
            flag.store(true, std::sync::atomic::Ordering::SeqCst)
        })
        .await;
        assert!(woke.load(std::sync::atomic::Ordering::SeqCst));
        set_opt_out_using(true, Some(outbox()), || set_marker_opt_out(&marker, true)).unwrap();
        assert!(outbox().is_empty().unwrap());
        // capture's early check passed before the opt-out, so its write runs afterwards:
        // the recheck under the queue lock must drop it without waking a sender.
        enqueue(outbox(), event(), recheck(), |_| {
            panic!("Must not wake a sender after opt-out")
        })
        .await;
        assert!(outbox().is_empty().unwrap());
    }

    #[test]
    fn fixture_process_cannot_resolve_the_real_outbox() {
        const FLAG: &str = "REGRESSIFY_TEST_NO_ANALYTICS";
        if std::env::var(FLAG).as_deref() == Ok("1") {
            // Resolving a path does no I/O, even if this regression fails.
            assert!(local_outbox().is_none());
            assert!(opt_out_marker().is_none());
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "analytics::tests::fixture_process_cannot_resolve_the_real_outbox",
            ])
            .env(FLAG, "1")
            .env("DO_NOT_TRACK", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn unit_tests_never_initialize_the_production_client() {
        capture("site", "deployed", json!({})).await;
        start();
        assert!(WORKER.lock().unwrap().is_none());
    }
}

#[cfg(test)]
mod delivery_tests;
