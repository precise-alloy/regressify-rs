use std::{
    collections::HashMap,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use tiny_http::{HTTPVersion, Header, Method, Response, StatusCode};

use crate::types::BasicAuth;

use super::{
    browsers::{LaunchOptions, prepare_browser},
    interception::Policy,
};

pub(crate) async fn launch_browser(
    log_prefix: &str,
    options: LaunchOptions,
) -> Result<(chromiumoxide::Browser, tokio::task::JoinHandle<()>, PathBuf)> {
    let executable = prepare_browser(Some(false)).await?;
    super::browsers::launch_browser(&Some(executable), log_prefix, options)
        .await
        .map_err(|error| anyhow!("{error}"))
}

/// A fixture request with the subset of `tiny_http::Request` the handlers use.
/// Like tiny_http, the body streams from the socket on demand, the unread
/// remainder is drained after responding, and unanswered requests get a 500.
pub(crate) struct Request {
    url: String,
    method: Method,
    headers: Vec<Header>,
    version: HTTPVersion,
    body: Option<Body>,
    reply: Option<mpsc::Sender<(Vec<u8>, Option<Body>)>>,
}

impl Request {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn method(&self) -> &Method {
        &self.method
    }

    pub fn headers(&self) -> &[Header] {
        &self.headers
    }

    pub fn as_reader(&mut self) -> &mut dyn Read {
        self.body
            .as_mut()
            .expect("the body is owned by the request until it responds")
    }

    pub fn respond<R: Read>(mut self, response: Response<R>) -> std::io::Result<()> {
        self.send(response)
    }

    fn send<R: Read>(&mut self, response: Response<R>) -> std::io::Result<()> {
        let mut bytes = Vec::new();
        response.raw_print(
            &mut bytes,
            self.version.clone(),
            &self.headers,
            self.method == Method::Head,
            None,
        )?;
        if let Some(reply) = self.reply.take() {
            let _ = reply.send((bytes, self.body.take()));
        }
        Ok(())
    }
}

/// One accepted socket shared without `TcpStream::try_clone`: on Windows its
/// duplicates are inheritable, so a child process spawned by a concurrent test
/// could keep the connection open after the fixture closes it.
#[derive(Clone)]
struct Connection(Arc<TcpStream>);

impl Read for Connection {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        (&*self.0).read(buffer)
    }
}

impl Write for Connection {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        (&*self.0).write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        (&*self.0).flush()
    }
}

/// Request body framed by `Content-Length` or chunked transfer encoding.
struct Body {
    reader: BufReader<Connection>,
    remaining: u64,
    chunked: bool,
    started: bool,
    done: bool,
}

impl Read for Body {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 && self.chunked && !self.done {
            let mut line = String::new();
            if self.started {
                self.reader.read_line(&mut line)?;
                line.clear();
            }
            self.started = true;
            self.reader.read_line(&mut line)?;
            let size = line.split(';').next().unwrap_or_default().trim();
            self.remaining = u64::from_str_radix(size, 16)
                .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "bad chunk size"))?;
            if self.remaining == 0 {
                // Trailer section, terminated by an empty line.
                while {
                    line.clear();
                    self.reader.read_line(&mut line)? > 0 && !line.trim_end().is_empty()
                } {}
                self.done = true;
            }
        }
        if self.remaining == 0 {
            return Ok(0);
        }
        let limit = buffer
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let read = self.reader.read(&mut buffer[..limit])?;
        if read == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        self.remaining -= read as u64;
        Ok(read)
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if self.reply.is_some() {
            let _ = self.send(Response::empty(500));
        }
    }
}

/// Local HTTP fixture with one reader thread per connection.
///
/// tiny_http 0.12 (still current upstream) serves each keep-alive connection
/// on a 4-thread pool whose `spawn` only notifies when a worker counts as
/// waiting; a notified worker keeps counting until it wakes, so connections
/// accepted in that window are queued without a wakeup and starve behind
/// Chromium's idle keep-alive sockets. Under parallel test load that hung
/// subresource requests indefinitely. Handlers still run one at a time on a
/// single thread because several fixtures rely on serialized dispatch.
pub(crate) struct Site {
    pub origin: String,
    stop: Arc<AtomicBool>,
    address: std::net::SocketAddr,
    connections: Arc<Mutex<HashMap<u64, Connection>>>,
    acceptor: Option<std::thread::JoinHandle<()>>,
    dispatcher: Option<std::thread::JoinHandle<()>>,
}

impl Site {
    pub fn new(handler: impl Fn(Request) + Send + 'static) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(Mutex::new(HashMap::<u64, Connection>::new()));
        let (requests, received) = mpsc::channel::<Request>();

        let accepting = stop.clone();
        let open = connections.clone();
        let acceptor = std::thread::spawn(move || {
            for (id, stream) in (0_u64..).zip(listener.incoming()) {
                if accepting.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let stream = Connection(Arc::new(stream));
                open.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, stream.clone());
                let requests = requests.clone();
                let open = open.clone();
                std::thread::spawn(move || {
                    let _ = serve_connection(stream, &requests);
                    // The registry reference would otherwise keep the socket open after
                    // the worker exits, so clients reading to EOF would never see it close.
                    open.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                });
            }
        });

        let stopped = stop.clone();
        let dispatcher = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match received.recv_timeout(Duration::from_millis(100)) {
                    Ok(request) => handler(request),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        Ok(Self {
            origin: format!("http://{address}"),
            stop,
            address,
            connections,
            acceptor: Some(acceptor),
            dispatcher: Some(dispatcher),
        })
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Join before the sweep so no accepted connection registers after it.
        if let Some(acceptor) = self.acceptor.take() {
            // Wake the blocking accept so the acceptor observes `stop`; retry because a
            // single connect can fail, and stay bounded so teardown cannot hang.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !acceptor.is_finished() && std::time::Instant::now() < deadline {
                let _ = TcpStream::connect_timeout(&self.address, Duration::from_secs(1));
                std::thread::sleep(Duration::from_millis(10));
            }
            if acceptor.is_finished() {
                let _ = acceptor.join();
            }
        }
        for (_, connection) in self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            let _ = connection.0.shutdown(Shutdown::Both);
        }
        if let Some(dispatcher) = self.dispatcher.take() {
            let _ = dispatcher.join();
        }
    }
}

fn serve_connection(stream: Connection, requests: &mpsc::Sender<Request>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.clone());
    let mut writer = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let (Some(method), Some(url), Some(version)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let version = if version == "HTTP/1.0" {
            HTTPVersion(1, 0)
        } else {
            HTTPVersion(1, 1)
        };
        let Ok(method) = method.parse::<Method>() else {
            return Ok(());
        };
        let url = url.to_owned();

        let mut headers = Vec::new();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? == 0 {
                return Ok(());
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Ok(header) = header.parse::<Header>() {
                headers.push(header);
            }
        }
        let value = |name: &'static str| {
            headers
                .iter()
                .find(|header| header.field.equiv(name))
                .map(|header| header.value.as_str().to_ascii_lowercase())
        };
        let chunked = value("Transfer-Encoding").is_some_and(|coding| coding.contains("chunked"));
        let remaining = if chunked {
            0
        } else {
            value("Content-Length").map_or(Ok(0), |length| {
                length
                    .trim()
                    .parse()
                    .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "bad length"))
            })?
        };
        let close = version == HTTPVersion(1, 0)
            || value("Connection").is_some_and(|connection| connection.contains("close"));

        let (reply, response) = mpsc::channel();
        let request = Request {
            url,
            method,
            headers,
            version,
            body: Some(Body {
                reader,
                remaining,
                chunked,
                started: false,
                done: false,
            }),
            reply: Some(reply),
        };
        if requests.send(request).is_err() {
            return Ok(());
        }
        let Ok((response, body)) = response.recv() else {
            return Ok(());
        };
        writer.write_all(&response)?;
        writer.flush()?;
        let Some(mut body) = body else {
            return Ok(());
        };
        if close {
            // Send EOF before draining so a client that stopped uploading is not
            // blocked; the bounded drain avoids a reset discarding the response.
            writer.0.shutdown(Shutdown::Write)?;
            writer.0.set_read_timeout(Some(Duration::from_secs(1)))?;
            let _ = std::io::copy(&mut body, &mut std::io::sink());
            return Ok(());
        }
        std::io::copy(&mut body, &mut std::io::sink())?;
        reader = body.reader;
    }
}

fn expanded_action_page(request: Request) {
    let _ = request.respond(Response::from_string(r#"<!doctype html><html><head>
<style>
body { margin:8px; font:14px sans-serif; }
button,input { width:95px; height:32px; margin:3px; }
.row { display:flex; gap:15px; margin:12px 0; }
#pointer,#native,#drop,#files { width:100px; height:65px; background:lightblue; }
#scroller { width:160px; height:60px; overflow:auto; }
#scroller > div { width:600px; height:600px; }
#touch { width:200px; height:90px; background:lightgreen; touch-action:none; }
#covered-wrap { position:relative; width:140px; height:40px; }
#covered { width:130px; margin:0; }
#cover { position:absolute; width:60px; height:40px; left:40px; top:0; background:gray; }
</style></head><body>
<div class="row"><button id="click">Click</button><button id="context">Context</button><a id="aux" href='#aux-link'>Aux link</a><button id="odd'id">Quoted</button>
<div id="covered-wrap"><button id="covered">Partial cover</button><div id="cover"></div></div></div>
<div><input id="first"><input id="second"><input id="typed"><input id="range" type="range" min="0" max="100" value="10"><input id="color" type="color" value='#000000'><input id="otp"><span id="copy">Alpha Beta Gamma</span></div>
<div class="row"><div id="pointer">Pointer source</div><div id="native" draggable="true">Native source</div><div id="drop">Drop target</div><div id="files">Files</div></div>
<div class="row"><div id="scroller"><div>Scrollable</div></div><div id="touch">Touch</div></div>
<button id="change">Change</button><span id="status">Loading</span><span id="busy">Busy</span><span id="gone">Remove</span>
<button id="delayed" disabled>Delayed</button><button id="disabled" disabled>Disabled</button><input id="value">
<div><button id="confirm">Confirm</button><button id="prompt">Prompt</button><button id="alert">Alert</button><button id="extra">Two dialogs</button><button id="noop">No dialog</button><button id="unload">Arm unload</button></div>
<button id="choose">Choose</button><input id="upload" type="file" hidden>
<script>
const body = document.body;
body.dataset.initialTouch = String(navigator.maxTouchPoints);
body.dataset.loads = String(Number(sessionStorage.loads || 0) + 1);
sessionStorage.loads = body.dataset.loads;
const get = id => document.getElementById(id);
get('choose').onmousemove = () => get('choose').style.transform = 'translateX(160px)';
get('choose').onclick = () => get('upload').click();
get('upload').onchange = () => body.dataset.upload = get('upload').files[0].name;
get('click').addEventListener('dblclick', e => {
  body.dataset.double = String(e.isTrusted && e.detail === 2 && e.ctrlKey && e.shiftKey);
});
get('click').addEventListener('click', e => { body.dataset.modifiers = String(e.ctrlKey || e.shiftKey || e.altKey || e.metaKey); });
get('click').addEventListener('mousemove', e => {
  if (e.altKey && e.offsetX >= 5 && e.offsetX <= 20) body.dataset.hoverMod = String(e.isTrusted);
});
get('second').addEventListener('blur', () => { body.dataset.blurred = 'true'; });
get('range').addEventListener('change', () => { body.dataset.rangeChanged = get('range').value; });
get('color').addEventListener('change', () => { body.dataset.colorChanged = get('color').value; });
get('otp').addEventListener('paste', e => {
  e.preventDefault();
  body.dataset.customPaste = e.clipboardData.getData('text/plain');
});
document.addEventListener('selectionchange', () => {
  const selected = String(window.getSelection() || '');
  if (selected === 'Beta') body.dataset.selectedDom = 'Beta';
});
get('context').addEventListener('contextmenu', e => { e.preventDefault(); body.dataset.context = String(e.isTrusted && e.button === 2); });
get('aux').addEventListener('auxclick', e => { e.preventDefault(); body.dataset.aux = String(e.isTrusted && e.button === 1); });
get('covered').onclick = e => body.dataset.position = String(e.isTrusted && e.offsetX < 30);
get("odd'id").onclick = e => body.dataset.quoted = String(e.isTrusted);
const typing = [];
get('typed').onkeydown = e => { typing.push({time:e.timeStamp, trusted:e.isTrusted}); body.dataset.typing = JSON.stringify(typing); };
let pointer = false;
get('pointer').onpointerdown = e => { pointer = true; body.dataset.pointerStart = String(e.isTrusted); };
document.addEventListener('pointermove', e => { if (pointer && e.buttons === 1) body.dataset.pointerMoved = String(e.isTrusted); });
document.addEventListener('pointerup', e => { if (pointer) { body.dataset.pointerDrop = String(e.target === get('drop') && e.isTrusted); pointer = false; } });
get('native').ondragstart = e => { e.dataTransfer.setData('text/plain', 'native-payload'); body.dataset.dragStart = String(e.isTrusted); };
get('drop').ondragover = e => e.preventDefault();
get('drop').ondrop = e => { e.preventDefault(); body.dataset.nativeDrop = String(e.isTrusted && e.dataTransfer.getData('text/plain') === 'native-payload'); };
get('files').ondragover = e => e.preventDefault();
get('files').ondrop = async e => {
  e.preventDefault();
  const files = [...e.dataTransfer.files];
  body.dataset.fileDrop = String(e.isTrusted && files.length === 2 && await files[0].text() === 'first-file' && await files[1].text() === 'second-file');
};
get('scroller').onscroll = () => { get('scroller').dataset.moved = String(get('scroller').scrollTop > 0 && get('scroller').scrollLeft > 0); };
get('scroller').addEventListener('wheel', e => { body.dataset.wheelTrusted = String(e.isTrusted); });
let touchStart;
let pinchStartSpan = 0;
get('touch').addEventListener('touchstart', e => {
  touchStart = {time:e.timeStamp, x:e.touches[0].clientX};
  if (e.touches.length === 2) {
    pinchStartSpan = Math.abs(e.touches[1].clientX - e.touches[0].clientX);
  }
  body.dataset.touchStarted = 'true';
});
get('touch').addEventListener('touchmove', e => {
  if (e.touches.length === 2 && pinchStartSpan > 0) {
    const span = Math.abs(e.touches[1].clientX - e.touches[0].clientX);
    if (e.isTrusted && span > pinchStartSpan * 1.5) body.dataset.pinched = 'true';
  } else {
    body.dataset.swipe = String(e.isTrusted && Math.abs(e.touches[0].clientX - touchStart.x) >= 50);
  }
});
get('touch').addEventListener('touchend', e => {
  body.dataset.touchTrusted = String(e.isTrusted);
  body.dataset.touchDuration = String(e.timeStamp - touchStart.time);
});
get('touch').addEventListener('touchcancel', () => body.dataset.touchCancelled = 'true');
get('change').onclick = () => setTimeout(() => {
  get('status').textContent = '  Ready   now ';
  get('busy').style.display = 'none'; get('gone').remove();
  get('delayed').disabled = false; get('value').value = 'ready';
}, 150);
get('confirm').onclick = () => body.dataset.confirm = String(confirm('Continue?'));
get('prompt').onclick = () => body.dataset.prompt = String(prompt('Name?'));
get('alert').onclick = () => { alert('Notice'); body.dataset.alert = 'handled'; };
get('extra').onclick = () => { confirm('First'); confirm('Second'); };
get('unload').onclick = () => window.onbeforeunload = () => '';
</script></body></html>"#)
        .with_header(Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap()));
}

#[test]
fn site_serves_every_concurrent_keep_alive_connection() -> Result<()> {
    // Saturate the CPUs so freshly notified workers wake late, as they do under
    // a parallel test run; that is the window in which connections were lost.
    let busy = Arc::new(AtomicBool::new(true));
    let burners = (0..std::thread::available_parallelism().map_or(4, usize::from))
        .map(|_| {
            let busy = busy.clone();
            std::thread::spawn(move || {
                while busy.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            })
        })
        .collect::<Vec<_>>();
    let result = (0..25).try_for_each(|round| -> Result<()> {
        let site = Site::new(|request| {
            let path = request.url().to_owned();
            let _ = request.respond(Response::from_string(path));
        })?;
        let address = site.origin.trim_start_matches("http://").to_owned();
        // Chromium opens several idle keep-alive sockets at once; open more
        // than tiny_http's four pooled workers before any request is sent.
        let mut connections = (0..12)
            .map(|_| std::net::TcpStream::connect(&address))
            .collect::<std::io::Result<Vec<_>>>()?;
        for (index, connection) in connections.iter_mut().enumerate().rev() {
            connection.set_read_timeout(Some(Duration::from_secs(5)))?;
            write!(
                connection,
                "GET /{index} HTTP/1.1\r\nHost: {address}\r\n\r\n"
            )?;
        }
        for (index, connection) in connections.iter().enumerate() {
            let mut reader = BufReader::new(connection);
            let mut status = String::new();
            reader
                .read_line(&mut status)
                .with_context(|| format!("round {round}: connection {index} was never served"))?;
            ensure!(
                status.starts_with("HTTP/1.1 200"),
                "round {round}: connection {index}: {status:?}"
            );
            let mut length = None;
            loop {
                let mut header = String::new();
                ensure!(
                    reader.read_line(&mut header)? > 0,
                    "round {round}: connection {index}: headers ended early"
                );
                if header == "\r\n" {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = Some(value.trim().parse::<usize>()?);
                }
            }
            let mut body = vec![0; length.context("response has no Content-Length")?];
            reader.read_exact(&mut body)?;
            ensure!(
                body == format!("/{index}").as_bytes(),
                "round {round}: connection {index} got {:?}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(())
    });
    busy.store(false, Ordering::Relaxed);
    for burner in burners {
        let _ = burner.join();
    }
    result
}

#[test]
fn site_answers_dropped_requests_and_honours_connection_close() -> Result<()> {
    let site = Site::new(|mut request| {
        if request.url() == "/echo" {
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let reply = format!("{} {body}", request.method().as_str());
            let _ = request.respond(Response::from_string(reply));
        }
    })?;
    let mut connection = TcpStream::connect(site.origin.trim_start_matches("http://"))?;
    connection.set_read_timeout(Some(Duration::from_secs(5)))?;
    // An unread chunked body is drained after the 500, then a lazily read
    // chunked body and a Content-Length body follow on the same connection.
    write!(
        connection,
        "POST /dropped HTTP/1.1\r\nHost: fixture\r\nTransfer-Encoding: chunked\r\n\r\n\
         3\r\nabc\r\n0\r\n\r\n\
         PUT /echo HTTP/1.1\r\nHost: fixture\r\nTransfer-Encoding: chunked\r\n\r\n\
         2;ext=1\r\nhe\r\n3\r\nllo\r\n0\r\nTrailer: x\r\n\r\n\
         POST /echo HTTP/1.1\r\nHost: fixture\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld"
    )?;
    let mut transcript = String::new();
    connection.read_to_string(&mut transcript)?;
    let dropped = transcript
        .find("HTTP/1.1 500")
        .context("dropped request unanswered")?;
    let chunked = transcript
        .find("PUT hello")
        .context("chunked body not echoed")?;
    let sized = transcript
        .find("POST world")
        .context("sized body not echoed")?;
    ensure!(
        dropped < chunked && chunked < sized && transcript.ends_with("POST world"),
        "{transcript:?}"
    );
    Ok(())
}

#[test]
fn site_body_empty_reads_return_zero_without_consuming() -> Result<()> {
    let site = Site::new(|mut request| {
        let method = request.method().as_str().to_owned();
        let reader = request.as_reader();
        let mut body = Vec::new();
        let reply = loop {
            match reader.read(&mut []) {
                Ok(0) => {}
                other => break format!("empty read returned {other:?}"),
            }
            let mut pair = [0; 2];
            match reader.read(&mut pair) {
                Ok(0) => break format!("{method} {}", String::from_utf8_lossy(&body)),
                Ok(read) => body.extend_from_slice(&pair[..read]),
                Err(error) => break format!("read failed: {error}"),
            }
        };
        let _ = request.respond(Response::from_string(reply));
    })?;
    let mut connection = TcpStream::connect(site.origin.trim_start_matches("http://"))?;
    connection.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        connection,
        "PUT /chunked HTTP/1.1\r\nHost: fixture\r\nTransfer-Encoding: chunked\r\n\r\n\
         2;ext=1\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n\
         POST /sized HTTP/1.1\r\nHost: fixture\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld"
    )?;
    let mut transcript = String::new();
    connection.read_to_string(&mut transcript)?;
    ensure!(
        transcript.contains("PUT hello") && transcript.ends_with("POST world"),
        "{transcript:?}"
    );
    Ok(())
}

#[test]
fn site_closes_after_an_early_response_without_waiting_for_the_body() -> Result<()> {
    let site = Site::new(|request| {
        let _ = request.respond(Response::from_string("early"));
    })?;
    let mut connection = TcpStream::connect(site.origin.trim_start_matches("http://"))?;
    connection.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        connection,
        "POST /upload HTTP/1.1\r\nHost: fixture\r\nContent-Length: 1000000\r\n\
         Connection: close\r\n\r\npartial"
    )?;
    let mut transcript = String::new();
    connection
        .read_to_string(&mut transcript)
        .context("the server waited for the unsent body instead of closing")?;
    ensure!(
        transcript.starts_with("HTTP/1.1 200") && transcript.ends_with("early"),
        "{transcript:?}"
    );
    Ok(())
}

#[test]
fn site_closes_connections_whose_worker_exited() -> Result<()> {
    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let site = Site::new(|request| {
        let _ = request.respond(Response::from_string("served"));
    })?;
    let address = site.origin.trim_start_matches("http://");

    let mut half_closed = TcpStream::connect(address)?;
    half_closed.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(half_closed, "GET /keep HTTP/1.1\r\nHost: fixture\r\n\r\n")?;
    half_closed.shutdown(Shutdown::Write)?;
    let mut transcript = String::new();
    half_closed
        .read_to_string(&mut transcript)
        .context("a half-closed keep-alive connection was never closed")?;
    ensure!(
        transcript.starts_with("HTTP/1.1 200") && transcript.ends_with("served"),
        "{transcript:?}"
    );

    let mut malformed = TcpStream::connect(address)?;
    malformed.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(malformed, "GET /open HTTP/1.1\r\nHost: fixture\r\n\r\n")?;
    let mut opened = Vec::new();
    while !opened.ends_with(b"served") {
        let mut byte = [0; 1];
        malformed
            .read_exact(&mut byte)
            .context("the keep-alive response did not arrive")?;
        opened.push(byte[0]);
    }
    // Tests spawn processes concurrently; one started while the server holds this
    // connection must not inherit a handle that keeps it open after the worker exits.
    let mut sleeper = if cfg!(windows) {
        let mut command = std::process::Command::new("ping");
        command.args(["-n", "30", "127.0.0.1"]);
        command
    } else {
        let mut command = std::process::Command::new("sleep");
        command.arg("30");
        command
    };
    let _sleeper = KillOnDrop(
        sleeper
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?,
    );
    write!(
        malformed,
        "POST /bad HTTP/1.1\r\nHost: fixture\r\nContent-Length: nope\r\n\r\n"
    )?;
    let mut transcript = String::new();
    malformed
        .read_to_string(&mut transcript)
        .context("a connection with a framing error was never closed")?;
    ensure!(transcript.is_empty(), "{transcript:?}");
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium; exercises layout changes during real input"]
async fn expanded_actions_wait_for_post_scroll_readiness() -> Result<()> {
    use super::{actionability::ActionabilityConfig, gestures, runtime::Runtime};
    use crate::types::{ClickAction, HoverAction};
    let (mut browser, handler, directory) = launch_browser(
        "post-scroll",
        LaunchOptions {
            viewport: Some((900, 600)),
            ..Default::default()
        },
    )
    .await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let runtime = Runtime::new(&browser, &page).await?;
        let target = runtime.target(&None, Duration::from_secs(30)).await?;
        page.evaluate(r#"(() => {
            document.body.innerHTML = `<div style="height:200vh"></div>
                <button id="buy">Buy</button><div style="height:300vh"></div>`;
            const buy = document.querySelector('#buy');
            document.onclick = e => {
                document.body.dataset.clicked = `${e.target.id}:${e.isTrusted}:${buy.dataset.ready}`;
            };
            window.addEventListener('scroll', () => {
                // A transparent element still wins elementFromPoint.
                buy.style.opacity = 0;
                setTimeout(() => {
                    buy.style.opacity = 1;
                    buy.style.position = 'relative';
                    buy.style.top = '110vh';
                    let step = 0;
                    const move = setInterval(() => {
                        buy.style.transform = `translateX(${++step * 10}px)`;
                        if (step === 8) {
                            clearInterval(move);
                            buy.dataset.ready = 'yes';
                        }
                    }, 25);
                }, 300);
            }, {once:true});
        })()"#).await?;
        if let Err(error) = gestures::click(&target, &ClickAction { click: "#buy".into(), ..Default::default() }, &ActionabilityConfig::default()).await {
            let state: serde_json::Value = target.evaluate("({y:scrollY, height:innerHeight, max:document.scrollingElement.scrollHeight, rect:document.querySelector('#buy').getBoundingClientRect().toJSON()})").await?.into_value()?;
            return Err(error.context(format!("Post-scroll fixture geometry: {state}")));
        }
        let clicked: String = target.evaluate("document.body.dataset.clicked ?? 'no click'").await?.into_value()?;
        ensure!(clicked == "buy:true:yes", "Expected one trusted click on the settled button, got {clicked}");

        page.evaluate(r#"(() => {
            const buy = document.querySelector('#buy');
            buy.addEventListener('mousemove', () => {
                buy.style.top = '220vh';
                buy.onclick = () => document.body.dataset.followed = 'yes';
            }, {once:true});
        })()"#).await?;
        gestures::click(&target, &ClickAction { click: "#buy".into(), ..Default::default() }, &ActionabilityConfig::default()).await?;
        ensure!(target.evaluate("document.body.dataset.followed === 'yes'").await?.into_value::<bool>()?,
            "Click did not follow a target displaced out of view during pointer entry");

        page.evaluate(r#"(() => {
            window.scrollTo(0, 0);
            document.body.innerHTML = `<div style="height:300vh"></div>
                <button id="jump" style="position:absolute;top:80px;left:250px">Jump</button>`;
            const jump = document.querySelector('#jump');
            jump.addEventListener('mousemove', () => { jump.style.top = '150vh'; }, {once:true});
        })()"#).await?;
        let jumping = HoverAction { hover: "#jump".into(), ..Default::default() };
        gestures::hover(&target, &jumping, &ActionabilityConfig::default()).await?;
        ensure!(page.evaluate("scrollY > 0 && !!document.querySelector('#jump:hover')").await?.into_value::<bool>()?,
            "Hover returned before following the target back into view");

        page.evaluate(r#"(() => {
            document.body.innerHTML = `<div id="panel" style="height:80px;overflow:auto;position:relative">
                <div style="height:400px"><button id="clipped" style="position:relative;left:80px">More</button></div>
                </div>`;
            const button = document.querySelector('#clipped');
            button.addEventListener('mousemove', () => { button.style.top = '220px'; }, {once:true});
        })()"#).await?;
        let clipped = HoverAction { hover: "#clipped".into(), ..Default::default() };
        gestures::hover(&target, &clipped, &ActionabilityConfig::default()).await?;
        ensure!(page.evaluate("document.querySelector('#panel').scrollTop > 0 && !!document.querySelector('#clipped:hover')").await?.into_value::<bool>()?,
            "Hover accepted a target clipped by its scroll container");

        page.evaluate(r#"(() => {
            document.body.innerHTML = `<button disabled><span id="icon">Save</span></button>`;
            document.onmousemove = e => document.body.dataset.moved = e.target.id;
        })()"#).await?;
        let short = ActionabilityConfig { actionability_timeout_ms: 500, ..Default::default() };
        let hover = HoverAction { hover: "#icon".into(), ..Default::default() };
        let error = gestures::hover(&target, &hover, &short).await.expect_err("disabled button child");
        ensure!(error.to_string().contains("disabled"), "Unexpected error: {error}");
        target.evaluate("document.querySelector('button').disabled = false").await?;
        gestures::hover(&target, &hover, &short).await?;
        let hovered: String = target.evaluate("document.body.dataset.moved ?? 'no move'").await?.into_value()?;
        ensure!(hovered == "icon", "Expected hover on icon, got {hovered}");
        // Vary fractions deterministically in the isolated world rather than
        // timing a CSS animation against the action poll interval.
        target.evaluate(r#"(() => {
            const el = document.querySelector('#icon');
            const rect = el.getBoundingClientRect.bind(el);
            let reads = 0;
            el.getBoundingClientRect = () => {
                const box = rect();
                box.x += (++reads % 31) / 64;
                return box;
            };
        })()"#).await?;
        gestures::hover(&target, &hover, &short).await.context("subpixel drift blocked a valid hit")?;
        Ok(())
    }.await;
    browser.close().await?;
    tokio::time::timeout(Duration::from_secs(10), browser.wait()).await??;
    handler.await?;
    drop(browser);
    let cleanup = std::fs::remove_dir_all(directory);
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium; trusted pointer events can change the next hit target"]
async fn expanded_actions_recheck_pointer_targets_before_activation() -> Result<()> {
    use super::{
        runtime::Runtime,
        storage_state::StorageState,
        test_action::{ActionExecutionContext, exec_test_action},
    };
    use crate::{
        config::ResolvedConfig,
        types::{TestScenario, TestSuite},
    };
    use serde_json::json;
    let site = Site::new(interaction_page)?;
    let (mut browser, handler, directory) = launch_browser(
        "pointer-targets",
        LaunchOptions {
            viewport: Some((900, 600)),
            ..Default::default()
        },
    )
    .await?;
    let result: Result<()> = async {
        let page = browser.new_page(site.origin.as_str()).await?;
        let runtime = Runtime::new(&browser, &page).await?;
        let storage = StorageState::install(&browser, &page, None, &site.origin).await?;
        let config = ResolvedConfig::default();
        let suite = TestSuite::default();
        let scenario = TestScenario {
            url: site.origin.clone(),
            ..Default::default()
        };
        let context = || ActionExecutionContext {
            page: &page,
            runtime: &runtime,
            storage: &storage,
            test_suite: &suite,
            scenario: &scenario,
            config: &config,
            url_replacements: &[],
            viewport_label: None,
            log_prefix: "pointer-targets",
        };
        page.evaluate(
            r#"(() => {
            document.body.innerHTML = `<style>
                button,input {position:absolute; left:100px; width:90px; height:40px;}
                #move {top:60px} #hover {top:130px} #box {top:200px}
                #block {top:270px} #twice {top:340px}
                #pulse {top:410px} #pulse:hover {animation:pulse 1.5s linear infinite}
                @keyframes pulse {from {width:90px} to {width:135px}}
                #preview,#overlay {top:480px} #overlay {display:none}
                #resize {top:60px; left:600px}
                </style><button id="move">Move</button><button id="hover">Hover</button>
                <input type="checkbox" id="box"><button id="block">Block</button>
                <button id="twice">Twice</button><button id="pulse">Pulse</button>
                <button id="preview">Preview</button><button id="overlay">Overlay</button>
                <button id="resize">Resize</button>`;
            const byId = id => document.getElementById(id);
            window.presses = [];
            document.onmousedown = e => presses.push([e.target.id, e.isTrusted, e.shiftKey]);
            for (const id of ['move', 'hover', 'box']) {
                byId(id).addEventListener('mousemove', e => {
                    e.target.style.left = '400px';
                }, {once:true});
            }
            byId('block').onmousemove = () => byId('block').disabled = true;
            byId('twice').onclick = () => byId('twice').remove();
            byId('preview').onmouseenter = () => byId('overlay').style.display = 'block';
            byId('resize').onclick = e => e.target.style.width = '95px';
            byId('resize').ondblclick = e => document.body.dataset.double = String(e.isTrusted);
        })()"#,
        )
        .await?;
        let action = serde_json::from_value(
            json!({"click":"#move","position":{"x":12,"y":10},"modifiers":["Shift"]}),
        )?;
        exec_test_action(context(), &action).await?;
        // A second move to the exact point already under the cursor is still a hover.
        let repeat = serde_json::from_value(json!({"hover":"#move","position":{"x":12,"y":10}}))?;
        exec_test_action(context(), &repeat).await?;
        let presses = || async {
            Ok::<_, anyhow::Error>(
                page.evaluate("window.presses")
                    .await?
                    .into_value::<serde_json::Value>()?,
            )
        };
        ensure!(
            presses().await? == json!([["move", true, true]]),
            "Wrong mouse down: {}",
            presses().await?
        );
        for value in [
            json!({"hover":"#hover"}),
            json!({"check":"#box"}),
            json!({"check":"#box"}),
            json!({"uncheck":"#box"}),
        ] {
            let hover = value.get("hover").is_some();
            exec_test_action(context(), &serde_json::from_value(value)?).await?;
            if hover {
                ensure!(
                    page.evaluate("!!document.querySelector('#hover:hover')")
                        .await?
                        .into_value::<bool>()?
                );
            }
        }
        let short = ResolvedConfig {
            actionability_timeout_ms: 700,
            ..Default::default()
        };
        for value in [
            json!({"click":"#block","modifiers":["Shift"]}),
            json!({"click":"#twice","clickCount":2}),
        ] {
            let ctx = ActionExecutionContext {
                config: &short,
                ..context()
            };
            ensure!(
                exec_test_action(ctx, &serde_json::from_value(value)?)
                    .await
                    .is_err()
            );
        }
        ensure!(
            presses().await?
                == json!([
                    ["move", true, true],
                    ["box", true, false],
                    ["box", true, false],
                    ["twice", true, false]
                ]),
            "Unexpected press, replay or held modifier: {}",
            presses().await?
        );
        for value in [json!({"hover":"#preview"}), json!({"click":"#pulse"})] {
            let ctx = ActionExecutionContext {
                config: &short,
                ..context()
            };
            exec_test_action(ctx, &serde_json::from_value(value)?).await?;
        }
        ensure!(
            page.evaluate("presses.at(-1)[0] === 'pulse'")
                .await?
                .into_value::<bool>()?,
            "A hover animation should not prevent a click at the same point"
        );
        let resize = serde_json::from_value(json!({"click":"#resize", "clickCount":2}))?;
        exec_test_action(context(), &resize).await?;
        ensure!(
            page.evaluate("document.body.dataset.double === 'true'")
                .await?
                .into_value::<bool>()?
        );
        page.evaluate(
            r#"(() => {
            const cover = document.createElement('div');
            cover.style.cssText = 'position:fixed;inset:0;z-index:10;display:none';
            cover.onmousemove = () => document.body.dataset.hitCover = 'yes';
            document.body.append(cover);
            window.onkeydown = e => {
                if (e.key === 'Shift') cover.style.display = 'block';
            };
            window.onkeyup = () => cover.style.display = 'none';
        })()"#,
        )
        .await?;
        let hover = serde_json::from_value(json!({"hover":"#hover","modifiers":["Shift"]}))?;
        let ctx = ActionExecutionContext {
            config: &short,
            ..context()
        };
        let error = exec_test_action(ctx, &hover)
            .await
            .expect_err("modifier covered hover target");
        ensure!(
            error.to_string().contains("obscured"),
            "Unexpected hover error: {error}"
        );
        ensure!(
            page.evaluate("!document.body.dataset.hitCover")
                .await?
                .into_value::<bool>()?,
            "The pointer moved onto a modifier-triggered overlay"
        );
        page.evaluate("window.onkeydown = window.onkeyup = null")
            .await?;
        page.evaluate(
            r#"(() => {
            const frame = document.createElement('iframe');
            frame.id = 'preview-frame';
            frame.style.cssText = 'position:fixed;bottom:0;right:0;width:200px;height:100px';
            frame.srcdoc = `<button onmousemove="frameElement.style.opacity='0'">Preview</button>`;
            document.body.append(frame);
        })()"#,
        )
        .await?;
        let preview = serde_json::from_value(json!({"hover":"button","frame":"#preview-frame"}))?;
        exec_test_action(context(), &preview).await?;
        ensure!(
            page.evaluate("document.querySelector('#preview-frame').style.opacity === '0'")
                .await?
                .into_value::<bool>()?,
            "The hover did not trigger the frame preview"
        );
        page.evaluate(
            r#"(() => {
            for (const type of ['pointerover', 'pointermove']) {
                window.addEventListener(type, event => {
                    if (event.target.id === 'move') document.body.dataset.blocked = 'yes';
                    event.stopImmediatePropagation();
                }, true);
            }
        })()"#,
        )
        .await?;
        let live = serde_json::from_value(json!({"hover":"#move"}))?;
        exec_test_action(context(), &live).await?;
        ensure!(
            page.evaluate(
                "document.body.dataset.blocked === 'yes' && !!document.querySelector('#move:hover')"
            )
            .await?
            .into_value::<bool>()?,
            "A verified live hover should not require propagation to the entry observer"
        );
        page.evaluate("document.querySelector('#overlay').style.display = 'none'")
            .await?;
        let covered = serde_json::from_value(json!({"hover":"#preview"}))?;
        let error = exec_test_action(context(), &covered)
            .await
            .expect_err("unverified preview");
        ensure!(
            error.to_string().contains("Pointer did not enter"),
            "Unexpected preview failure: {error}"
        );
        Ok(())
    }
    .await;
    browser.close().await?;
    tokio::time::timeout(Duration::from_secs(10), browser.wait()).await??;
    handler.await?;
    drop(browser);
    let cleanup = std::fs::remove_dir_all(directory);
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium; moves targets between CDP observations"]
async fn expanded_actions_refuse_stale_presses() -> Result<()> {
    use super::{
        runtime::Runtime,
        storage_state::StorageState,
        test_action::{ActionExecutionContext, exec_test_action},
    };
    use crate::{
        config::ResolvedConfig,
        types::{TestScenario, TestSuite},
    };
    use serde_json::json;
    let site = Site::new(interaction_page)?;
    let (mut browser, handler, directory) = launch_browser(
        "stale-press",
        LaunchOptions {
            viewport: Some((900, 600)),
            ..Default::default()
        },
    )
    .await?;
    let result: Result<()> = async {
        let page = browser.new_page(site.origin.as_str()).await?;
        let runtime = Runtime::new(&browser, &page).await?;
        let storage = StorageState::install(&browser, &page, None, &site.origin).await?;
        let config = ResolvedConfig { actionability_timeout_ms: 1000, ..Default::default() };
        let suite = TestSuite::default();
        let scenario = TestScenario { url: site.origin.clone(), ..Default::default() };
        let context = || ActionExecutionContext { page: &page, runtime: &runtime, storage: &storage,
            test_suite: &suite, scenario: &scenario, config: &config, url_replacements: &[],
            viewport_label: None, log_prefix: "stale-press" };
        let target = runtime.target(&None, Duration::from_secs(30)).await?;
        // Force changes precisely at the otherwise timing-sensitive observation
        // boundaries. The pointer, key and activation events are real CDP input.
        target.evaluate(r#"(() => {
            document.body.innerHTML = `<style>button,input {width:80px;height:40px;margin:15px}</style>
                <button id="from">From</button><button id="to">To</button>
                <input type="checkbox" id="box"><input type="checkbox" id="auto">`;
            window.presses = [];
            window.approach = [];
            window.addEventListener('mousedown', e => presses.push(e.target.id));
            window.addEventListener('keydown', e => approach.push(e.key));
            const source = document.querySelector('#from');
            const dest = document.querySelector('#to');
            const box = document.querySelector('#box');
            const auto = document.querySelector('#auto');
            window.addEventListener('mousemove', () => approach.push('move'));
            let overSource = false;
            source.addEventListener('mousemove', () => { overSource = true; });
            const rect = dest.getBoundingClientRect.bind(dest);
            dest.getBoundingClientRect = () => {
                if (overSource) source.style.transform = 'translateY(150px)';
                return rect();
            };
            const read = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'checked').get;
            box.addEventListener('mousemove', () => {
                Object.defineProperty(box, 'checked', {get() {
                    box.style.transform = 'translateY(150px)';
                    return read.call(box);
                }});
            }, {once:true});
            auto.addEventListener('mousemove', () => { auto.checked = true; });
        })()"#).await?;
        let invalid = serde_json::from_value(json!({"drag":"#from","offset":{"x":5000,"y":0},"modifiers":["Shift"]}))?;
        let error = exec_test_action(context(), &invalid).await.expect_err("offscreen drag");
        ensure!(error.to_string().contains("outside"), "Unexpected drag failure: {error}");
        let approach: Vec<String> = target.evaluate("approach.splice(0)").await?.into_value()?;
        let drag = serde_json::from_value(json!({"drag":"#from","to":"#to","mode":"pointer"}))?;
        let drag_result = exec_test_action(context(), &drag).await;
        let check = serde_json::from_value(json!({"check":"#box"}))?;
        let check_result = exec_test_action(context(), &check).await;
        let auto = serde_json::from_value(json!({"check":"#auto"}))?;
        exec_test_action(context(), &auto).await?;
        let presses: Vec<String> = target.evaluate("presses").await?.into_value()?;
        ensure!(approach.is_empty() && presses.is_empty(),
            "Invalid drag produced approach events {approach:?}; stale mouse downs: {presses:?}");
        for result in [drag_result, check_result] {
            let error = result.expect_err("target moved before mouse-down");
            ensure!(error.to_string().contains("moved"), "Unexpected refusal: {error}");
        }
        ensure!(target.evaluate("document.querySelector('#auto').checked").await?.into_value::<bool>()?);
        for action in ["check", "uncheck"] {
            target.evaluate(format!(r#"(() => {{
                const box = document.createElement('input');
                box.type = 'checkbox';
                box.id = 'swap';
                box.style.cssText = 'position:fixed;top:80px;left:80px;margin:0;width:60px;height:40px';
                box.checked = {};
                document.body.replaceChildren(box);
                box.addEventListener('mousemove', () => {{
                    const checked = box.checked;
                    Object.defineProperty(box, 'checked', {{get() {{
                        const button = document.createElement('button');
                        button.id = box.id;
                        button.style.cssText = box.style.cssText;
                        box.replaceWith(button);
                        return checked;
                    }}}});
                }}, {{once:true}});
            }})()"#, action == "uncheck")).await?;
            let change = serde_json::from_value(json!({(action):"#swap"}))?;
            let result = exec_test_action(context(), &change).await;
            ensure!(target.evaluate("!!document.querySelector('button#swap') && presses.length === 0").await?.into_value::<bool>()?,
                "{action} pressed a replacement control at the same point");
            ensure!(result.is_err(), "Expected {action} to refuse the replacement");
        }
        Ok(())
    }.await;
    browser.close().await?;
    tokio::time::timeout(Duration::from_secs(10), browser.wait()).await??;
    handler.await?;
    drop(browser);
    let cleanup = std::fs::remove_dir_all(directory);
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium; swaps iframe ownership during a trusted pointer move"]
async fn expanded_actions_keep_the_resolved_frame_on_pointer_entry() -> Result<()> {
    use super::{actionability::ActionabilityConfig, gestures, runtime::Runtime};
    use crate::types::{ClickAction, Frame};
    let (mut browser, handler, directory) =
        launch_browser("frame-swap", Default::default()).await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let runtime = Runtime::new(&browser, &page).await?;
        page.evaluate(
            r#"(async () => {
            window.presses = [];
            for (const id of ['original', 'sibling']) {
                const frame = document.createElement('iframe');
                frame.id = id;
                if (id === 'original') frame.className = 'current';
                frame.srcdoc = '<button style="width:100px;height:50px">Buy</button>';
                const loaded = new Promise(resolve => frame.onload = resolve);
                document.body.append(frame);
                await loaded;
                const button = frame.contentDocument.querySelector('button');
                button.onmousedown = () => presses.push(id);
                if (id === 'original') button.onmousemove = () => {
                    frame.className = '';
                    document.querySelector('#sibling').className = 'current';
                };
            }
        })()"#,
        )
        .await?;
        let target = runtime
            .target(
                &Some(Frame::Single("iframe.current".into())),
                Duration::from_secs(30),
            )
            .await?;
        let result = gestures::click(
            &target,
            &ClickAction {
                click: "button".into(),
                ..Default::default()
            },
            &ActionabilityConfig {
                actionability_timeout_ms: 1000,
                ..Default::default()
            },
        )
        .await;
        ensure!(
            page.evaluate("document.querySelector('iframe.current').id === 'sibling'")
                .await?
                .into_value::<bool>()?
        );
        let presses: Vec<String> = page.evaluate("presses").await?.into_value()?;
        ensure!(
            presses.is_empty(),
            "Selector swap redirected the press to {presses:?}"
        );
        ensure!(
            result.is_err(),
            "A changed frame owner must not be accepted"
        );
        Ok(())
    }
    .await;
    browser.close().await?;
    tokio::time::timeout(Duration::from_secs(10), browser.wait()).await??;
    handler.await?;
    drop(browser);
    let cleanup = std::fs::remove_dir_all(directory);
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium; isolated child owns fixture paths"]
async fn expanded_actions_dispatch_trusted_events_and_preserve_frames() -> Result<()> {
    use super::{
        runtime::Runtime,
        storage_state::StorageState,
        test_action::{ActionExecutionContext, exec_test_action},
    };
    use crate::{
        config::ResolvedConfig,
        types::{Frame, TestAction, TestScenario, TestSuite},
    };
    use serde_json::{Value, json};
    let root = match std::env::var_os("REGRESSIFY_EXPANDED_ACTION_FIXTURE") {
        Some(root) => PathBuf::from(root),
        None => {
            let workspace = tempfile::tempdir()?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "test::browser_tests::expanded_actions_dispatch_trusted_events_and_preserve_frames", "--ignored", "--nocapture"])
                .env("REGRESSIFY_EXPANDED_ACTION_FIXTURE", workspace.path()).output()?;
            anyhow::ensure!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            ensure!(
                stderr.contains("browser did not deliver a scroll event within the wait budget"),
                "Missing scroll notification timeout warning"
            );
            ensure!(
                stderr.contains("could not observe the browser's scroll event"),
                "Missing scroll observation error warning"
            );
            ensure!(
                !stderr.contains("private-observation-error"),
                "Scroll warning exposed page text"
            );
            return Ok(());
        }
    };
    crate::common::ROOT_DIR
        .set(root.clone())
        .map_err(|_| anyhow!("Fixture root already initialized"))?;
    std::fs::create_dir_all(root.join("visual_tests").join("uploads"))?;
    std::fs::write(
        root.join("visual_tests").join("uploads").join("first.txt"),
        "first-file",
    )?;
    std::fs::write(
        root.join("visual_tests").join("uploads").join("second.txt"),
        "second-file",
    )?;
    let files = ["first.txt", "second.txt"].map(|name| {
        PathBuf::from("uploads")
            .join(name)
            .to_string_lossy()
            .into_owned()
    });
    let outer = Site::new(expanded_action_page)?;
    let inner = Site::new(expanded_action_page)?;
    let (mut browser, handler, directory) = launch_browser(
        "expanded-actions",
        LaunchOptions {
            has_touch: true,
            viewport: Some((1100, 900)),
            ..Default::default()
        },
    )
    .await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let runtime = Runtime::new(&browser, &page).await?;
        let storage = Arc::new(StorageState::install_with_client(runtime.client(), &page, None, &outer.origin).await?);
        // Positive-path bounds are hang guards: frame loads and tab setup can exceed
        // a few seconds under parallel browser tests. Timeout behavior uses `short` below.
        let touch_config = ResolvedConfig { element_timeout_ms: 30_000, ..Default::default() };
        let touch_tabs = super::tabs::Tabs::install(&page, storage.clone(), &touch_config, None, true, Policy::default()).await?;
        page.goto(outer.origin.as_str()).await?;
        let child = inner.origin.replace("127.0.0.1", "localhost");
        super::runtime::evaluate_main_document(&page, format!("(() => {{ const frame = document.createElement('iframe'); frame.id = 'frame'; frame.width = 1000; frame.height = 600; frame.src = {}; document.body.append(frame); }})()", serde_json::to_string(&child)?)).await?;
        let child_target = runtime.target(&Some(Frame::Single("#frame".into())), Duration::from_secs(30)).await?;
        super::actionability::wait_for_selector(&child_target, "body[data-initial-touch]", &None, &super::actionability::ActionabilityConfig { element_timeout_ms: 30_000, actionability_timeout_ms: 30_000, ..Default::default() }, crate::diagnostics::record::Stage::Navigation).await?;
        child_target.evaluate(format!("(() => {{ const frame = document.createElement('iframe'); frame.id = 'nested'; frame.width = 950; frame.height = 580; frame.src = {}; document.body.append(frame); }})()", serde_json::to_string(&outer.origin)?)).await?;
        let suite = TestSuite::default();
        let scenario = TestScenario { url: outer.origin.clone(), ..Default::default() };
        let config = ResolvedConfig { element_timeout_ms: 30_000, actionability_timeout_ms: 10_000, ..Default::default() };
        let context = || ActionExecutionContext { page: &page, runtime: &runtime, storage: &storage, test_suite: &suite, scenario: &scenario, config: &config, url_replacements: &[], viewport_label: None, log_prefix: "expanded" };
        for frame in [None, Some(Frame::Single("#frame".into())), Some(Frame::Multiple(vec!["#frame".into(), "#nested".into()]))] {
            touch_tabs.check().await?;
            for mut value in [
                json!({"click":"#click","clickCount":2,"modifiers":["Control","Shift"]}),
                json!({"click":"#context","button":"right"}),
                json!({"click":"#aux","button":"middle"}),
                json!({"click":"#covered","position":{"x":10,"y":10}}),
                json!({"click":"[id=\"odd'id\"]"}),
                json!({"input":"#typed","value":"abc","typingDelay":35}),
                json!({"focus":"#first"}),
                json!({"key":"Tab"}),
                json!({"key":"x"}),
                json!({"drag":"#pointer","to":"#drop","mode":"pointer","duration":120}),
                json!({"drag":"#native","to":"#drop","duration":180}),
                json!({"dropFiles":"#files","file":files}),
                json!({"wait":"body[data-file-drop=true]"}),
                json!({"input":"#choose","file":files[0],"useFileChooser":true}),
                json!({"wait":"body[data-upload='first.txt']"}),
                json!({"wheel":"#scroller","deltaY":100,"deltaX":50}),
                json!({"wait":"#scroller[data-moved=true]"}),
                json!({"scroll":"#scroller","position":{"x":20,"y":40}}),
                json!({"scroll":"#scroller","offset":{"x":5,"y":10}}),
                json!({"hover":"#click","position":{"x":10,"y":10},"modifiers":["Alt"]}),
                json!({"input":"#range","value":"75"}),
                json!({"input":"#color","value":"#ff00aa"}),
                json!({"paste":"#otp","value":"654321"}),
                json!({"paste":"#first","value":"hello"}),
                json!({"paste":"#first","value":" world","append":true}),
                json!({"selectText":"#first","start":0,"end":5}),
                json!({"selectText":"#copy","text":"Beta"}),
                json!({"focus":"#second"}),
                json!({"blur":"#second"}),
                json!({"focus":"#first"}),
                json!({"blur":"active"}),
                json!({"tap":"#touch"}),
                json!({"longPress":"#touch","duration":600}),
            ] {
                value["frame"] = json!(frame);
                let action: TestAction = serde_json::from_value(value.clone())?;
                exec_test_action(context(), &action).await.with_context(|| format!("expanded action {}", value.as_object().unwrap().keys().filter(|key| *key != "frame").cloned().collect::<Vec<_>>().join(",")))?;
            }
            let target = runtime.target(&frame, Duration::from_secs(30)).await?;
            exec_test_action(context(), &serde_json::from_value(json!({"dialog":"accept","kind":"confirm"}))?).await?;
            exec_test_action(context(), &serde_json::from_value(json!({"click":"#confirm","frame":frame}))?).await?;
            let values: Value = target.evaluate("({...document.body.dataset, first:document.querySelector('#first').value, second:document.querySelector('#second').value, typed:document.querySelector('#typed').value, scrollLeft:document.querySelector('#scroller').scrollLeft, scrollTop:document.querySelector('#scroller').scrollTop})").await?.into_value()?;
            for name in ["double", "context", "aux", "position", "quoted", "pointerStart", "pointerMoved", "pointerDrop", "dragStart", "nativeDrop", "fileDrop", "wheelTrusted", "touchTrusted", "confirm", "hoverMod", "blurred"] {
                anyhow::ensure!(values[name] == "true", "Missing trusted interaction result ({}): {name} = {}", json!(frame), values[name]);
            }
            anyhow::ensure!(values["first"] == "hello world" && values["second"] == "x" && values["typed"] == "abc", "Focused keys, paste, or typing changed the wrong field");
            anyhow::ensure!(values["rangeChanged"] == "75" && values["colorChanged"] == "#ff00aa", "Native range/color input values were not updated");
            anyhow::ensure!(values["customPaste"] == "654321" && values["selectedDom"] == "Beta", "Clipboard paste or DOM text selection did not run");
            anyhow::ensure!(values["scrollLeft"] == 25 && values["scrollTop"] == 50, "Scroll container position/offset was not applied: {:?}", values);
            anyhow::ensure!(values["initialTouch"].as_str().unwrap().parse::<u64>()? > 0, "Touch was not enabled before document scripts");
            anyhow::ensure!(values["touchDuration"].as_str().unwrap().parse::<f64>()? >= 550.0, "Long press released before its duration");
            let typing: Vec<Value> = serde_json::from_str(values["typing"].as_str().unwrap())?;
            let characters = &typing[typing.len() - 3..];
            anyhow::ensure!(characters.iter().all(|key| key["trusted"] == true), "Typing used synthetic key events");
            anyhow::ensure!(characters.windows(2).all(|pair| pair[1]["time"].as_f64().unwrap() - pair[0]["time"].as_f64().unwrap() >= 30.0), "typingDelay did not separate character events");
            for value in [
                json!({"swipe":"#touch","position":{"x":30,"y":30},"offset":{"x":70,"y":0},"duration":160,"frame":frame}),
                json!({"pinch":"#touch","scale":2.0,"duration":160,"frame":frame}),
                json!({"click":"#change","frame":frame}),
                json!({"wait":"#status","text":"Ready now","frame":frame}),
                json!({"wait":"#status","containsText":"Ready","frame":frame}),
                json!({"wait":"#busy","state":"hidden","frame":frame}),
                json!({"wait":"#gone","state":"detached","frame":frame}),
                json!({"wait":"#delayed","state":"enabled","frame":frame}),
                json!({"wait":"#disabled","state":"disabled","frame":frame}),
                json!({"wait":"#value","value":"ready","frame":frame}),
                json!({"wait":"#busy","state":"attached","frame":frame}),
            ] {
                exec_test_action(context(), &serde_json::from_value(value)?).await?;
            }
            let swiped: String = target.evaluate("document.body.dataset.swipe").await?.into_value()?;
            anyhow::ensure!(swiped == "true", "Swipe did not move a trusted touch point");
            let pinched: String = target.evaluate("document.body.dataset.pinched").await?.into_value()?;
            anyhow::ensure!(pinched == "true", "Pinch did not move two trusted touch points");
            let cancelling: TestAction = serde_json::from_value(json!({"longPress":"#touch","duration":5000,"frame":frame}))?;
            target.evaluate("(delete document.body.dataset.touchStarted, delete document.body.dataset.touchCancelled)").await?;
            {
                let hold = exec_test_action(context(), &cancelling);
                tokio::pin!(hold);
                // Abort after the page sees touchstart; an earlier abort has no touch to cancel.
                loop {
                    tokio::select! {
                        result = &mut hold => anyhow::bail!("Cancellation fixture finished before it was interrupted: {result:?}"),
                        started = async {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            target.evaluate("document.body.dataset.touchStarted === 'true'").await
                        } => if started?.into_value::<bool>()? { break },
                    }
                }
            }
            exec_test_action(context(), &serde_json::from_value(json!({"wait":"body[data-touch-cancelled=true]","frame":frame}))?).await?;
            exec_test_action(context(), &serde_json::from_value(json!({"click":"#click","frame":frame}))?).await?;
            let released: String = target.evaluate("document.body.dataset.modifiers").await?.into_value()?;
            anyhow::ensure!(released == "false", "Gesture modifiers remained held");
        }
        let short = ResolvedConfig { element_timeout_ms: 500, actionability_timeout_ms: 300, ..Default::default() };
        for value in [
            json!({"click":"#covered","position":{"x":500,"y":10}}),
            json!({"tap":"#disabled"}),
            json!({"wheel":"#missing","deltaY":10}),
            json!({"swipe":"#touch","offset":{"x":10000,"y":0}}),
            json!({"wait":"#status","text":"never"}),
            json!({"wait":"#busy","state":"visible"}),
            json!({"blur":"#second"}),
            json!({"selectText":"#copy","text":"Nonexistent"}),
            json!({"input":"#range","value":"250"}),
        ] {
            let context = ActionExecutionContext { config: &short, ..context() };
            anyhow::ensure!(exec_test_action(context, &serde_json::from_value(value)?).await.is_err(), "Invalid/unsatisfied interaction succeeded");
        }
        let main = runtime.target(&None, Duration::from_secs(30)).await?;
        main.evaluate(r#"(() => {
            const scroller = document.createElement('div');
            scroller.id = 'slow-scroll';
            scroller.style.cssText = 'height:20px;overflow:auto';
            scroller.innerHTML = '<div style="height:400px"></div>';
            document.body.append(scroller);
            scroller.addEventListener('scroll', e => e.stopImmediatePropagation());
            const realTimer = window.setTimeout.bind(window);
            window.setTimeout = callback => realTimer(callback, 2000);
        })()"#).await?;
        let scroll = serde_json::from_value(json!({"scroll":"#slow-scroll","offset":{"x":0,"y":40}}))?;
        let scroll_config = ResolvedConfig { actionability_timeout_ms: 1000, ..Default::default() };
        exec_test_action(ActionExecutionContext {config:&scroll_config, ..context()}, &scroll).await?;
        ensure!(main.evaluate("document.querySelector('#slow-scroll').scrollTop === 40").await?.into_value::<bool>()?,
            "Delayed scroll notification lost or replayed the scroll");
        main.evaluate(r#"(() => {
            Object.defineProperty(globalThis, '__regressifyScroll', {
                configurable: true, set() {}, get() { throw new Error('private-observation-error'); }
            });
        })()"#).await?;
        exec_test_action(context(), &scroll).await?;
        ensure!(main.evaluate("document.querySelector('#slow-scroll').scrollTop === 80").await?.into_value::<bool>()?,
            "Failed observation lost or replayed the scroll");
        main.evaluate("(() => { document.querySelector('#slow-scroll').scrollBy = () => { throw Error('initial scroll failed'); }; })()").await?;
        let error = exec_test_action(context(), &scroll).await.expect_err("scroll command itself must still fail");
        ensure!(error.to_string().contains("initial scroll failed"), "Unexpected scroll error: {error}");
        Ok(())
    }.await;
    browser.close().await?;
    tokio::time::timeout(Duration::from_secs(10), browser.wait()).await??;
    handler.await?;
    drop(browser);
    let cleanup = std::fs::remove_dir_all(directory);
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium; loopback history and real JavaScript dialogs"]
async fn expanded_actions_dialogs_and_history_are_strict() -> Result<()> {
    use super::{
        runtime::Runtime,
        storage_state::StorageState,
        test_action::{ActionExecutionContext, exec_test_action},
    };
    use crate::{
        config::ResolvedConfig,
        types::{TestAction, TestScenario, TestSuite},
    };
    use serde_json::{Value, json};
    let site = Site::new(expanded_action_page)?;
    let (mut browser, handler, directory) =
        launch_browser("expanded-dialogs", Default::default()).await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let runtime = Runtime::new(&browser, &page).await?;
        let storage = StorageState::install(&browser, &page, None, &site.origin).await?;
        let suite = TestSuite::default();
        let scenario = TestScenario {
            url: site.origin.clone(),
            ..Default::default()
        };
        // Short budgets only for actions expected to fail; dialog-opening clicks hold
        // their CDP input call until the dialog is handled, which can exceed them under load.
        // Actionability keeps its default so a slow click hits the dialog deadline first.
        let strict = ResolvedConfig {
            element_timeout_ms: 2500,
            ..Default::default()
        };
        let config = ResolvedConfig::default();
        let with = |config| ActionExecutionContext {
            page: &page,
            runtime: &runtime,
            storage: &storage,
            test_suite: &suite,
            scenario: &scenario,
            config,
            url_replacements: &[],
            viewport_label: None,
            log_prefix: "dialogs",
        };
        let context = || with(&config);
        let back: TestAction = serde_json::from_value(json!({"navigate":"back"}))?;
        anyhow::ensure!(
            exec_test_action(with(&strict), &back).await.is_err(),
            "Missing history must fail"
        );
        page.goto(format!("{}/one", site.origin)).await?;
        for value in [
            json!({"dialog":"accept","kind":"confirm","message":"Continue?"}),
            json!({"click":"#confirm"}),
            json!({"dialog":"accept","kind":"prompt","promptText":"fixture response"}),
            json!({"click":"#prompt"}),
            json!({"dialog":"dismiss","kind":"alert","message":"Notice"}),
            json!({"click":"#alert"}),
        ] {
            exec_test_action(context(), &serde_json::from_value(value)?).await?;
        }
        let target = runtime.target(&None, Duration::from_secs(3)).await?;
        let values: Value = target
            .evaluate("({...document.body.dataset})")
            .await?
            .into_value()?;
        anyhow::ensure!(
            values["confirm"] == "true"
                && values["prompt"] == "fixture response"
                && values["alert"] == "handled",
            "Dialog outcomes were incorrect"
        );
        const MISMATCH: &str = "Unexpected, extra, or mismatched JavaScript dialog";
        for (expectation, trigger, missing) in [
            (
                json!({"dialog":"accept","kind":"prompt"}),
                json!({"click":"#confirm"}),
                false,
            ),
            (
                json!({"dialog":"accept","kind":"confirm","message":"Wrong message"}),
                json!({"click":"#confirm"}),
                false,
            ),
            (
                json!({"dialog":"accept","kind":"confirm"}),
                json!({"click":"#extra"}),
                false,
            ),
            (
                json!({"dialog":"accept","kind":"confirm"}),
                json!({"click":"#noop"}),
                true,
            ),
        ] {
            exec_test_action(context(), &serde_json::from_value(expectation)?).await?;
            // Only the missing dialog needs a short deadline; mismatches fail as soon as
            // the dialog opens. The outer timeout is a hang guard.
            let (config, expected) = if missing {
                (&strict, "Expected JavaScript dialog did not appear")
            } else {
                (&config, MISMATCH)
            };
            let error = tokio::time::timeout(
                Duration::from_secs(30),
                exec_test_action(with(config), &serde_json::from_value(trigger.clone())?),
            )
            .await
            .with_context(|| format!("{trigger} hung"))?
            .err()
            .with_context(|| format!("Unmet/extra dialog expectation succeeded: {trigger}"))?;
            anyhow::ensure!(
                format!("{error:#}").contains(expected),
                "{trigger} failed before the dialog expectation: {error:#}"
            );
        }
        for value in [
            json!({"goto":format!("{}/two", site.origin)}),
            json!({"navigate":"back"}),
            json!({"wait":0,"url":format!("{}/one", site.origin)}),
            json!({"navigate":"forward"}),
            json!({"wait":0,"url":format!("{}/two", site.origin)}),
            json!({"click":"#unload"}),
            json!({"dialog":"dismiss","kind":"beforeunload"}),
            json!({"goto":format!("{}/cancelled", site.origin)}),
            json!({"wait":0,"url":format!("{}/two", site.origin)}),
            json!({"dialog":"accept","kind":"beforeunload"}),
            json!({"navigate":"reload","ignoreCache":true}),
            json!({"wait":"#click","url":format!("{}/two", site.origin)}),
        ] {
            exec_test_action(context(), &serde_json::from_value(value)?).await?;
        }
        runtime.ensure_no_pending_dialog()?;
        Ok(())
    }
    .await;
    browser.close().await?;
    tokio::time::timeout(Duration::from_secs(10), browser.wait()).await??;
    handler.await?;
    drop(browser);
    let cleanup = std::fs::remove_dir_all(directory);
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium; run regressify install"]
async fn reference_and_test_inject_ready_scripts_without_node() -> Result<()> {
    use crate::{test::capture, types::ScreenshotType};
    use clap::Parser;
    use serde_json::{Value, json};

    if let Some(root) = std::env::var_os("REGRESSIFY_BROWSER_HOOK_FIXTURE") {
        let mode = std::env::var("REGRESSIFY_BROWSER_HOOK_MODE")?;
        let command = if mode == "test" { "test" } else { "ref" };
        let arguments: Vec<std::ffi::OsString> = vec![
            "regressify".into(),
            "--root".into(),
            root,
            "--run-id".into(),
            mode.into(),
            "--async-capture-limit".into(),
            "2".into(),
            "--async-capture-ramp-ms".into(),
            "0".into(),
            command.into(),
            "--fetch-browser".into(),
            "false".into(),
        ];
        return crate::application::execute(crate::cli::Cli::try_parse_from(arguments)?).await;
    }
    let site = Site::new(|request| {
        let _ = request.respond(Response::from_string(r#"<!doctype html>
<html><head><script>window.beforeObserved = window.beforeCalls === 1;</script>
<style>body { margin:0; min-height:100vh; background:rgb(200,30,30); }
#cookie-banner { position:fixed; inset:0; z-index:1000; background:white; }
button { margin:30px; } .volatile { position:fixed; inset:0; background:red; }</style></head>
<body><div class="volatile">Changing data</div><div id="cookie-banner">Cookie banner</div>
<button id="target" onclick="
const context = window.regressify;
const id = context.scenario.id;
const expectedShared = id === 'scenario-ready' ? 0 : 1;
const expectedReady = id === 'js-path' ? 0 : 1;
if (window.beforeObserved && (window.sharedCalls || 0) === expectedShared &&
    (window.readyCalls || 0) === expectedReady && !document.querySelector('#cookie-banner') &&
    getComputedStyle(document.querySelector('.volatile')).visibility === 'hidden' &&
    context.viewport.label === 'desktop' && typeof context.isReference === 'boolean' &&
    !('actions' in context.scenario) && !('basicAuth' in context.scenario) &&
    !('basicAuth' in context.config) && typeof process === 'undefined' && typeof require === 'undefined') {
    document.body.style.background = 'rgb(14,160,80)';
}">Continue</button></body></html>"#)
            .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()));
    })?;
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    std::fs::create_dir(root.join("visual_tests"))?;
    std::fs::create_dir(root.join("common"))?;
    std::fs::write(
        root.join("common/_viewports.yaml"),
        "- label: desktop\n  width: 640\n  height: 240\n",
    )?;
    std::fs::write(
        root.join("common/_override.css"),
        ".volatile { visibility: hidden !important; }",
    )?;
    std::fs::write(
        root.join("common/before.js"),
        "window.beforeCalls = (window.beforeCalls || 0) + 1;",
    )?;
    for (path, counter) in [("shared.js", "sharedCalls"), ("ready.js", "readyCalls")] {
        std::fs::write(
            root.join("common").join(path),
            format!(
                "(async () => {{ await new Promise(resolve => setTimeout(resolve, 25)); window.{counter} = (window.{counter} || 0) + 1; document.querySelector('#cookie-banner')?.remove(); }})()"
            ),
        )?;
    }
    // Keep the default element budget: it also bounds hooks, which stall under parallel load.
    std::fs::write(root.join("regressify.yaml"), "postInteractionWait: 0\n")?;
    let mut scenarios = Vec::new();
    for id in ["js-path", "scenario-ready", "both"] {
        let mut scenario = json!({
            "id": id, "url": site.origin, "readySelector": "#target",
            "onBeforeScript": "common/before.js", "delay": 0, "noScrollTop": true,
            "selectors": ["viewport"], "actions": [{"click": "#target"}]
        });
        if id != "scenario-ready" {
            scenario["jsOnReadyPath"] = json!("common/shared.js");
        }
        if id != "js-path" {
            scenario["onReadyScript"] = json!("common/ready.js");
        }
        scenarios.push(scenario);
    }
    std::fs::write(
        root.join("visual_tests/hooks.tests.json"),
        serde_json::to_vec_pretty(&json!({"id": "hooks", "scenarios": scenarios}))?,
    )?;
    let run = |mode: &str| -> Result<()> {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "test::browser_tests::reference_and_test_inject_ready_scripts_without_node",
                "--nocapture",
            ])
            .env("REGRESSIFY_BROWSER_HOOK_FIXTURE", root)
            .env("REGRESSIFY_BROWSER_HOOK_MODE", mode)
            .env("PATH", "")
            .env_remove("NODE_PATH")
            .env_remove("REPLACEMENT_PROFILE")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{mode}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    run("reference")?;
    run("test")?;
    let suite_dir = root.join(".regressify/hooks");
    let mut baselines = Vec::new();
    for id in ["js-path", "scenario-ready", "both"] {
        let key =
            capture::final_screenshot_order_key(id, Some("desktop"), &ScreenshotType::Viewport);
        let baseline = suite_dir
            .join("bitmaps_reference")
            .join(format!("{key}.png"));
        let bytes =
            std::fs::read(&baseline).with_context(|| format!("reference/{id} was not captured"))?;
        baselines.push((baseline, bytes));
        for mode in ["reference", "test"] {
            let path = suite_dir
                .join("bitmaps_test")
                .join(mode)
                .join(format!("{key}.png"));
            anyhow::ensure!(
                !capture::error_marker_path(&path).exists(),
                "{mode}/{id} failed"
            );
            let image = lodepng::decode32(std::fs::read(path)?)?;
            let pixel = image.buffer.first().unwrap();
            anyhow::ensure!(
                (pixel.r, pixel.g, pixel.b) == (14, 160, 80),
                "{mode}/{id}: banner dismissal or hook order failed"
            );
        }
    }
    std::fs::write(
        root.join("common/ready.js"),
        "throw new Error('ready-hook-fixture-error')",
    )?;
    run("failed-reference")?;
    let report: Value = serde_json::from_slice(&std::fs::read(
        suite_dir.join("bitmaps_test/failed-reference/report.json"),
    )?)?;
    let tests = report["tests"].as_array().unwrap();
    assert_eq!(
        tests.iter().filter(|test| test["status"] == "fail").count(),
        2
    );
    assert_eq!(
        tests.iter().filter(|test| test["status"] == "pass").count(),
        1
    );
    for (path, bytes) in baselines {
        assert_eq!(
            std::fs::read(path)?,
            bytes,
            "a failing hook changed a reference"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium; run regressify install"]
async fn responsive_hamburger_menu_mobile_only_click_and_save() -> Result<()> {
    use crate::{
        diagnostics::{
            journal::{ArchiveState, JournalReader},
            record::{Field, FieldValue, SafeIdentity},
        },
        test::capture,
        types::ScreenshotType,
    };
    use clap::Parser;
    use serde_json::{Value, json};
    use std::{collections::BTreeMap, sync::Mutex};

    if let Some(root) = std::env::var_os("REGRESSIFY_RESPONSIVE_VIEWPORT_FIXTURE") {
        let arguments: Vec<std::ffi::OsString> = vec![
            "regressify".into(),
            "--root".into(),
            root,
            "--run-id".into(),
            "responsive".into(),
            "--async-capture-limit".into(),
            "2".into(),
            "--async-capture-ramp-ms".into(),
            "0".into(),
            "test".into(),
            "--fetch-browser".into(),
            "false".into(),
            "--skip-compare".into(),
        ];
        return crate::application::execute(crate::cli::Cli::try_parse_from(arguments)?).await;
    }
    let observed = Arc::new(Mutex::new(BTreeMap::<String, Value>::new()));
    let received = observed.clone();
    let site = Site::new(move |request| {
        let url = reqwest::Url::parse(&format!("http://fixture{}", request.url())).unwrap();
        if url.path() == "/observed" {
            let values = url.query_pairs().into_owned().collect::<BTreeMap<_, _>>();
            received.lock().unwrap().insert(
                values["viewport"].clone(),
                serde_json::from_str(&values["state"]).unwrap(),
            );
            let _ = request.respond(Response::empty(204));
            return;
        }
        let _ = request.respond(Response::from_string(r#"<!doctype html>
<html><head><style>
body { margin: 0; min-height: 100vh; background: rgb(200, 30, 30); }
button { position: absolute; left: 24px; top: 24px; }
#products-menu { top: 64px; } #target { top: 104px; }
</style></head><body>
<button id="products-menu">Products</button><button id="target" hidden>Widget</button>
<script>
const mobile = innerWidth < 600;
const path = [];
const products = document.getElementById('products-menu');
const target = document.getElementById('target');
products.hidden = mobile;
if (mobile) {
    const menu = document.createElement('button');
    menu.id = 'menu-toggle';
    menu.textContent = 'Menu';
    menu.onclick = () => {
        path.push('menu');
        products.hidden = false;
        document.body.style.background = 'rgb(40, 90, 200)';
    };
    document.body.appendChild(menu);
}
products.onclick = () => { path.push('products'); target.hidden = false; };
target.onclick = async () => {
    path.push('target');
    const state = { path, menuExists: !!document.getElementById('menu-toggle') };
    await fetch('/observed?viewport=' + (mobile ? 'mobile' : 'desktop') + '&state=' + encodeURIComponent(JSON.stringify(state)));
    document.body.style.background = 'rgb(14, 160, 80)';
    document.body.dataset.ready = 'yes';
};
</script></body></html>"#).with_header(Header::from_bytes("Content-Type", "text/html").unwrap()));
    })?;
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    std::fs::create_dir_all(root.join("visual_tests"))?;
    std::fs::create_dir_all(root.join("common"))?;
    std::fs::write(
        root.join("common/_viewports.yaml"),
        "- label: desktop\n  width: 960\n  height: 300\n- label: mobile\n  width: 390\n  height: 300\n",
    )?;
    let suite = json!({ "scenarios": [{
        "id": "products-submenu", "url": site.origin, "viewportNames": ["desktop", "mobile"],
        "delay": 0, "noScrollTop": true, "selectors": ["viewport"],
        "actions": [
            { "click": "#menu-toggle", "viewportNames": "mobile" },
            { "save": "menu-open", "viewportNames": ["mobile"] },
            { "click": "#products-menu" },
            { "click": "#target" },
            { "wait": "body[data-ready=yes]" }
        ]
    }] });
    std::fs::write(
        root.join("visual_tests/responsive.tests.json"),
        serde_json::to_vec_pretty(&suite)?,
    )?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--ignored",
            "--exact",
            "test::browser_tests::responsive_hamburger_menu_mobile_only_click_and_save",
            "--nocapture",
        ])
        .env("REGRESSIFY_RESPONSIVE_VIEWPORT_FIXTURE", root)
        .env_remove("REPLACEMENT_PROFILE")
        .env_remove("REGRESSIFY_DISABLE_DIAGNOSTIC_ARCHIVE")
        .env_remove("REGRESSIFY_DIAGNOSTIC_DISK_BUDGET_BYTES")
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        observed.lock().unwrap().get("desktop"),
        Some(&json!({ "path": ["products", "target"], "menuExists": false }))
    );
    assert_eq!(
        observed.lock().unwrap().get("mobile"),
        Some(&json!({ "path": ["menu", "products", "target"], "menuExists": true }))
    );
    let output_dir = root.join(".regressify");
    let run = output_dir.join("responsive/bitmaps_test/responsive");
    let mut expected = Vec::new();
    for (label, width) in [("desktop", 960), ("mobile", 390)] {
        let checkpoint_key = capture::final_screenshot_order_key(
            "products-submenu",
            Some(label),
            &ScreenshotType::Step("menu-open".into()),
        );
        let checkpoint = run.join(format!("{checkpoint_key}.png"));
        if label == "mobile" {
            expected.push(checkpoint_key);
            let image = lodepng::decode32(std::fs::read(&checkpoint)?)?;
            let pixel = image.buffer.first().unwrap();
            assert_eq!((pixel.r, pixel.g, pixel.b), (40, 90, 200));
            assert!(!capture::error_marker_path(&checkpoint).exists());
        } else {
            assert!(!checkpoint.exists());
            assert!(!capture::error_marker_path(&checkpoint).exists());
        }
        let final_key = capture::final_screenshot_order_key(
            "products-submenu",
            Some(label),
            &ScreenshotType::Viewport,
        );
        let final_image = run.join(format!("{final_key}.png"));
        expected.push(final_key);
        let image = lodepng::decode32(std::fs::read(&final_image)?)?;
        assert_eq!((image.width, image.height), (width, 300));
        let pixel = image.buffer.first().unwrap();
        assert_eq!((pixel.r, pixel.g, pixel.b), (14, 160, 80), "{label}");
        assert!(!capture::error_marker_path(&final_image).exists());
        let log = capture::read_capture_log(&output_dir, &final_image).unwrap();
        assert_eq!(log.state, ArchiveState::Complete);
        let archive = log.archive.unwrap();
        let reader = JournalReader::open(&output_dir, &archive.operation_id)?;
        let menu_target = FieldValue::Identity(SafeIdentity::source("#menu-toggle"));
        let mut menu_dispatched = false;
        let mut execution_seen = false;
        reader.visit(|record| {
            if let Some(execution) = &record.execution {
                execution_seen = true;
                assert_eq!(execution.suite_id.as_str(), "responsive");
                assert_eq!(execution.scenario_id.as_str(), "products-submenu");
                assert_eq!(execution.viewport.name.as_str(), label);
            }
            for value in record.fields.values() {
                if let FieldValue::Identity(source) = value {
                    assert!(!source.as_str().starts_with("sha256:"));
                }
            }
            menu_dispatched |= record.fields.get(&Field::Target) == Some(&menu_target);
        })?;
        assert!(
            execution_seen,
            "capture records must retain readable execution names"
        );
        assert_eq!(
            menu_dispatched,
            label == "mobile",
            "{label}: unexpected menu dispatch"
        );
    }
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(run.join(capture::REPORT_ORDER_FILE))?)?;
    assert_eq!(manifest["captures"], json!(expected));
    assert_eq!(
        crate::compare::report_gen::validate_capture_run_inventory(&run)?.len(),
        3
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium and loopback binary uploads"]
async fn request_overrides_preserve_binary_uploads_and_subsequent_requests() -> Result<()> {
    use super::{runtime::Runtime, storage_state::StorageState, tabs::Tabs};
    use crate::types::{GotoParameters, NavigationWait};
    use serde_json::json;

    // ED A0 80 encodes a lone surrogate in Chromium's POST text preview.
    let bytes = [
        0x00u8, 0xd8, 0x00, 0xdc, 0xff, 0xed, 0xa0, 0x80, 0xed, 0xb0, 0x80, 0x00, 0xed, 0xa0, 0x80,
        0x2a,
    ];
    let received = Arc::new(Mutex::new(Vec::new()));
    let requests = received.clone();
    let site = Site::new(move |mut request| {
        if request.method() == &Method::Post {
            let mut bytes = Vec::new();
            request.as_reader().read_to_end(&mut bytes).unwrap();
            let marked = request
                .headers()
                .iter()
                .any(|h| h.field.equiv("X-Fixture") && h.value.as_str() == "rewritten");
            requests
                .lock()
                .unwrap()
                .push((request.url().to_owned(), bytes, marked));
        }
        let body = if request.url() == "/" {
            format!(
                r#"<link rel=icon href="data:,"><body>ready<script>
                window.upload = fetch('/untouched', {{method:'POST', body:new Uint8Array({bytes:?})}});
            </script>"#
            )
        } else {
            "ok".into()
        };
        let _ = request.respond(
            Response::from_string(body)
                .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
        );
    })?;
    let (mut browser, handler, directory) = launch_browser(
        "binary-post",
        LaunchOptions {
            request_overrides: true,
            ..Default::default()
        },
    )
    .await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let runtime = Runtime::new(&browser, &page).await?;
        let policy = Policy::new(
            &[],
            &[serde_json::from_value(json!({
                "from":format!("{}/before", site.origin),
                "to":format!("{}/after", site.origin),
                "headers":{"X-Fixture":"rewritten"}
            }))?],
        )?;
        let listener = policy.install_with_client(runtime.client(), &page).await?;
        let storage = Arc::new(
            StorageState::install_with_client(runtime.client(), &page, None, &site.origin).await?,
        );
        let tabs = Tabs::install(&page, storage, &Default::default(), None, false, policy).await?;
        let target = runtime.target(&None, Duration::from_secs(10)).await?;
        target
            .navigate(
                &site.origin,
                &GotoParameters {
                    timeout: Some(10_000),
                    wait_until: Some(NavigationWait::NetworkIdle),
                    ..Default::default()
                },
            )
            .await?;
        let upload = format!(
            r#"(async () => {{
                if (!(await window.upload).ok) return false;
                const body = new Uint8Array({bytes:?});
                if (!(await fetch('/before', {{method:'POST', body}})).ok) return false;
                return (await fetch('/next')).ok;
            }})()"#
        );
        let ok: bool = runtime
            .evaluate_main_document_with_timeout(upload, Duration::from_secs(10))
            .await?
            .into_value()?;
        ensure!(ok);
        page.screenshot(chromiumoxide::page::ScreenshotParams::builder().build())
            .await?;
        tabs.confirm_capture(listener.as_ref()).await?;
        ensure!(
            received.lock().unwrap().as_slice()
                == [
                    ("/untouched".to_owned(), bytes.to_vec(), false),
                    ("/after".to_owned(), bytes.to_vec(), true),
                ],
            "binary upload bytes, destination or override header differed"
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
#[ignore = "requires managed Chromium; isolated child owns CLI workspace"]
async fn request_overrides_reach_the_wire_in_ref_and_test() -> Result<()> {
    use clap::Parser;
    use serde_json::{Value, json};
    if let Some(root) = std::env::var_os("REGRESSIFY_OVERRIDE_FIXTURE") {
        let mode = std::env::var("REGRESSIFY_OVERRIDE_MODE")?;
        let args: Vec<std::ffi::OsString> = vec![
            "regressify".into(),
            "--root".into(),
            root,
            "--run-id".into(),
            mode.clone().into(),
            mode.into(),
            "--fetch-browser".into(),
            "false".into(),
        ];
        return crate::application::execute(crate::cli::Cli::try_parse_from(args)?).await;
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = |seen: Arc<Mutex<Vec<_>>>| {
        move |mut request: Request| {
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let header = |name| {
                request
                    .headers()
                    .iter()
                    .find(|header| header.field.equiv(name))
                    .map(|header| header.value.as_str().to_owned())
            };
            let facts = json!({
                "url":request.url(), "method":request.method().as_str(), "body":body,
                "referer":header("Referer"), "marker":header("X-Marker"), "private":header("X-Private"),
                "agent":header("User-Agent"), "language":header("Accept-Language"),
                "authorized":header("Authorization").is_some(), "cookie":header("Cookie").is_some(),
            });
            seen.lock().unwrap().push(facts);
            request
        }
    };
    let log = record(seen.clone());
    let other = Site::new(move |request| {
        let request = log(request);
        if request.url() == "/popup-entry" {
            let _ = request.respond(
                Response::from_string("")
                    .with_status_code(307)
                    .with_header(Header::from_bytes("Location", "/popup-finish").unwrap())
                    .with_header(Header::from_bytes("Access-Control-Allow-Origin", "*").unwrap()),
            );
            return;
        }
        let (kind, body) = match request.url() {
            "/frame" => (
                "text/html",
                r#"<link rel=stylesheet href='/frame-v2.css'><body>frame
                   <script>window.onload = () => {
                     for (let i=0; i<32; ++i) fetch('/busy?frame=' + i);
                     parent.postMessage('remove-frame', '*');
                   };</script>"#,
            ),
            "/frame-v1.css" => ("text/css", "body{color:green}"),
            _ => ("text/plain", "ok"),
        };
        let _ = request.respond(
            Response::from_string(body)
                .with_header(Header::from_bytes("Content-Type", kind).unwrap())
                .with_header(
                    Header::from_bytes("Access-Control-Allow-Headers", "X-Private").unwrap(),
                )
                .with_header(Header::from_bytes("Access-Control-Allow-Origin", "*").unwrap()),
        );
    })?;
    let cross = other.origin.replace("127.0.0.1", "localhost");
    let frame = cross.clone();
    let log = record(seen.clone());
    let site = Site::new(move |request| {
        let request = log(request);
        let html = |body| {
            Response::from_string(body)
                .with_header(Header::from_bytes("Content-Type", "text/html").unwrap())
        };
        let response = match request.url() {
            "/page" => html(format!(
                r#"<!DOCTYPE html><link rel="stylesheet" href="/v2.css">
                <body><iframe src="{frame}/frame"></iframe><a id="open" target="_blank" href="/popup">Open</a>
                <script>
                  document.cookie = 'fixture=one; Path=/';
                  const removed = new Promise(resolve => addEventListener('message', event => {{
                    if (event.data === 'remove-frame') {{
                      document.querySelector('iframe').remove();
                      resolve();
                    }}
                  }}));
                  Promise.all([
                    removed,
                    fetch('/headers', {{headers:{{'X-Marker':'old', 'X-Private':'keep'}}}}),
                    fetch('/submit/17', {{method:'POST',body:'payload',headers:{{'X-Private':'drop','Authorization':'fixture'}}}}),
                    fetch('/redirect'), fetch('/protected')
                  ]).then(() => {{
                    if (location.pathname === '/authored' && document.querySelector('link').href.endsWith('/v2.css')
                        && getComputedStyle(document.body).color === 'rgb(0, 128, 0)') document.body.id = 'ready';
                  }});
                </script>"#
            )),
            "/v1.css" | "/popup-v1.css" => Response::from_string("body{color:green}")
                .with_header(Header::from_bytes("Content-Type", "text/css").unwrap()),
            "/popup-real" => {
                html(r#"<link rel=stylesheet href='/popup-v2.css'><body>
                    <button onclick="setInterval(() => fetch('/busy?popup=' + performance.now()), 5)">start</button>
                    <script>fetch('/popup-start',{headers:{'X-Private':'drop'}}).then(r => {
                      if (r.ok) document.querySelector('button').id = 'popup';
                    });</script>"#.to_owned())
            }
            "/redirect" => Response::from_string("")
                .with_status_code(302)
                .with_header(Header::from_bytes("Location", "/next").unwrap()),
            "/protected"
                if !request
                    .headers()
                    .iter()
                    .any(|h| h.field.equiv("Authorization")) =>
            {
                Response::from_string("").with_status_code(401).with_header(
                    Header::from_bytes("WWW-Authenticate", "Basic realm=\"fixture\"").unwrap(),
                )
            }
            _ => Response::from_string("ok"),
        };
        let _ = request.respond(response);
    })?;
    let root = tempfile::tempdir()?;
    let path = root.path();
    std::fs::create_dir(path.join("visual_tests"))?;
    let origin = &site.origin;
    std::fs::write(
        path.join("regressify.yaml"),
        serde_yaml::to_string(&json!({
            "delay":0,"postInteractionWait":0,"noScrollTop":true,
            "basicAuth":{"origin":origin,"username":"user","password":"pass"},
            "requestOverrides":[
                {"from":format!("{origin}/authored"),"to":format!("{origin}/page")},
                {"from":format!("{origin}/v2.css"),"to":format!("{origin}/wrong")},
                {"from":format!("{origin}/popup"),"to":format!("{origin}/popup-real")},
                {"from":format!("{origin}/popup-start"),"to":format!("{cross}/popup-entry")},
                {"from":format!("{origin}/popup-v2.css"),"to":format!("{origin}/popup-v1.css")},
                {"from":format!("{cross}/frame-v2.css"),"to":format!("{cross}/frame-v1.css")}
            ]
        }))?,
    )?;
    let suite = json!({
        "requestOverrides":[
            {"from":format!("{origin}/headers"),"headers":{"X-Marker":"new","Referer":null,"User-Agent":"Fixture/2","Accept-Language":"es-ES"}},
            {"from":format!("{origin}/redirect"),"headers":{"X-Marker":"hop"}},
            {"from":format!("{origin}/next"),"to":format!("{origin}/last")},
            {"from":format!("{}/submit/([0-9]+)",regex::escape(origin)),"regex":true,
                "to":format!("{cross}/receive/$1"),"headers":{"X-Marker":"job-$1"}}
        ],
        "scenarios":[{"id":"wire","url":format!("{origin}/authored"),"readySelector":"#ready",
            "requestOverrides":[{"from":format!("{origin}/v2.css"), "to":format!("{origin}/v1.css"),
                "headers":{"rEfErEr":"https://reference.example/"}}],
            "actions":[{"click":"#open"},{"switchTab":"new"},{"click":"#popup"},{"closeTab":"current"},{"wait":"#ready"}]}]
    });
    std::fs::write(
        path.join("visual_tests/wire.tests.json"),
        serde_json::to_vec(&suite)?,
    )?;
    for mode in ["ref", "test"] {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "test::browser_tests::request_overrides_reach_the_wire_in_ref_and_test",
                "--nocapture",
            ])
            .env("REGRESSIFY_OVERRIDE_FIXTURE", path)
            .env("REGRESSIFY_OVERRIDE_MODE", mode)
            .env_remove("REPLACEMENT_PROFILE")
            .output()?;
        let requests = std::mem::take(&mut *seen.lock().unwrap());
        let paths = requests
            .iter()
            .map(|r| r["url"].as_str().unwrap())
            .collect::<Vec<_>>();
        ensure!(
            output.status.success(),
            "{mode} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&std::fs::read(
            path.join(".regressify/wire/bitmaps_test")
                .join(mode)
                .join("report.json"),
        )?)?;
        ensure!(
            report["tests"][0]["status"] == "pass",
            "{mode} capture failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let find = |url: &str| {
            requests
                .iter()
                .find(|r| r["url"] == url)
                .unwrap_or_else(|| panic!("missing {url} in {mode}: {paths:?}"))
        };
        for unexpected in [
            "/authored",
            "/v2.css",
            "/wrong",
            "/next",
            "/submit/17",
            "/frame-v2.css",
            "/popup",
            "/popup-start",
            "/popup-v2.css",
        ] {
            assert!(!paths.contains(&unexpected), "{mode}: {paths:?}");
        }
        assert_eq!(find("/v1.css")["referer"], "https://reference.example/");
        let headers = find("/headers");
        assert_eq!(headers["marker"], "new");
        assert_eq!(headers["agent"], "Fixture/2");
        assert_eq!(headers["language"], "es-ES");
        assert_eq!(headers["private"], "keep");
        assert_eq!(headers["cookie"], true);
        assert!(headers["referer"].is_null(), "Referer was not removed");
        let post = find("/receive/17");
        assert!(post["referer"].is_null());
        assert!(
            post["method"] == "POST" && post["body"] == "payload" && post["marker"] == "job-17"
        );
        assert!(
            post["private"].is_null() && post["authorized"] == false && post["cookie"] == false
        );
        assert_eq!(find("/redirect")["marker"], "hop");
        assert!(find("/last")["marker"].is_null());
        assert!(
            requests
                .iter()
                .any(|r| r["url"] == "/protected" && r["authorized"] == true)
        );
        find("/frame-v1.css");
        find("/popup-real");
        find("/popup-v1.css");
        for hop in ["/popup-entry", "/popup-finish"] {
            let get = requests
                .iter()
                .find(|r| r["url"] == hop && r["method"] == "GET")
                .unwrap_or_else(|| panic!("missing popup GET {hop} in {mode}"));
            assert!(
                get["private"].is_null() && get["referer"].is_null(),
                "{hop}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires managed Chromium and isolated loopback origins"]
async fn request_overrides_filter_redirect_chains_and_preserve_preflights() -> Result<()> {
    use serde_json::json;

    let observed = Arc::new(Mutex::new(Vec::new()));
    let inspect = |observed: Arc<Mutex<Vec<_>>>| {
        move |request: &Request| {
            let header = |name| {
                request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv(name))
                    .map(|h| h.value.as_str())
                    .unwrap_or_default()
            };
            observed.lock().unwrap().push((
                request.url().to_owned(),
                request.method().clone(),
                !header("X-Private").is_empty(),
                header("Referer").contains("/page"),
            ));
        }
    };
    let cors = |response: Response<std::io::Cursor<Vec<u8>>>| {
        response
            .with_header(Header::from_bytes("Access-Control-Allow-Origin", "*").unwrap())
            .with_header(
                Header::from_bytes("Access-Control-Allow-Methods", "GET, POST, OPTIONS").unwrap(),
            )
            .with_header(
                Header::from_bytes("Access-Control-Allow-Headers", "content-type, x-private")
                    .unwrap(),
            )
    };
    let log = inspect(observed.clone());
    let final_site = Site::new(move |request| {
        log(&request);
        let _ = request.respond(cors(Response::from_string("ok")));
    })?;
    let last = format!("{}/last", final_site.origin);
    let log = inspect(observed.clone());
    let destination = Site::new(move |request| {
        log(&request);
        let mut response = Response::from_string("ok");
        if request.method() == &Method::Options {
            if request.url() == "/strict"
                && !(request.headers().iter().any(|h| {
                    h.field.equiv("Access-Control-Request-Method") && h.value.as_str() == "POST"
                }) && request.headers().iter().any(|h| {
                    h.field.equiv("Access-Control-Request-Headers")
                        && h.value.as_str().contains("content-type")
                }))
            {
                response = response.with_status_code(400);
            }
        } else if request.url() == "/entry" {
            response = response
                .with_status_code(307)
                .with_header(Header::from_bytes("Location", "/again").unwrap());
        } else if request.url() == "/again" {
            response = response
                .with_status_code(302)
                .with_header(Header::from_bytes("Location", last.as_str()).unwrap());
        }
        let _ = request.respond(cors(response));
    })?;
    let landing = format!("{}/landing", destination.origin);
    let explicit = format!("{}/explicit-landing", destination.origin);
    let rejected = Arc::new(AtomicBool::new(false));
    let received = rejected.clone();
    let log = inspect(observed.clone());
    let site = Site::new(move |request| {
        if request.url() == "/reject" {
            received.store(true, Ordering::Relaxed);
        }
        let body = if request.url() == "/frame" {
            r#"<script>fetch('/start', {headers:{'X-Private':'frame'}})
               .then(r => parent.postMessage(r.ok,'*'), () => parent.postMessage(false,'*'))</script>"#
        } else {
            "<body>test</body>"
        };
        let mut response = Response::from_string(body)
            .with_header(Header::from_bytes("Content-Type", "text/html").unwrap());
        if request.url() == "/hop" {
            response = response
                .with_status_code(302)
                .with_header(Header::from_bytes("Location", landing.as_str()).unwrap());
        } else if request.url() == "/explicit" {
            log(&request);
            response = response
                .with_status_code(302)
                .with_header(Header::from_bytes("Location", explicit.as_str()).unwrap());
        }
        let _ = request.respond(response);
    })?;
    let frame_origin = site.origin.replace("127.0.0.1", "localhost");
    let rules = serde_json::from_value::<Vec<_>>(json!([
        {"from":format!("{}/start",site.origin),"to":format!("{}/entry",destination.origin)},
        {"from":format!("{frame_origin}/start"),"to":format!("{}/entry",destination.origin)},
        {"from":format!("{}/hop",site.origin),"headers":{"X-Version":"1"}},
        {"from":format!("{}/explicit",site.origin),"headers":{"Referer":"https://reference.example/page"}},
        {"from":format!("{frame_origin}/explicit"),"headers":{"Referer":"https://reference.example/page"}},
        {"from":format!("{}/reject",regex::escape(&site.origin)),"regex":true,"to":"https://localhost/reject"},
        {"from":format!("{}/api",final_site.origin),"to":format!("{}/strict",destination.origin)}
    ]))?;
    let (mut browser, handler, directory) = launch_browser("redirects", Default::default()).await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let storage = Arc::new(super::storage_state::StorageState::install(&browser, &page, None, &site.origin).await?);
        let client = storage.client();
        let policy = Policy::new(&[], &rules)?;
        let listener = policy.install_with_client(client.clone(), &page).await?.unwrap();
        let tabs = super::tabs::Tabs::install(&page, storage, &Default::default(), None, false, policy).await?;
        page.goto(format!("{}/page?detail=one",site.origin)).await?;
        let success: Vec<bool> = page.evaluate(format!(r#"Promise.all([
            fetch('/start', {{headers:{{'X-Private':'one'}}}}),
            fetch('/hop'),
            fetch('/explicit'),
            fetch('{}/api', {{method:'POST', headers:{{'Content-Type':'application/json'}},body:'{{}}'}})
        ].map(p => p.then(r => r.ok, () => false)))"#, final_site.origin)).await?.into_value()?;
        listener.check()?;
        let log = std::mem::take(&mut *observed.lock().unwrap());
        // Exercise the same chain in an actual OOPIF, whose CDP domains are independent.
        let frame_success: bool = page.evaluate(format!(r#"new Promise(resolve => {{
            const frame = document.createElement('iframe');
            addEventListener('message', event => {{
                if (event.source === frame.contentWindow) resolve(event.data);
            }});
            frame.src = '{frame_origin}/frame';
            document.body.appendChild(frame);
        }})"#)).await?.into_value()?;
        let targets = client.call(None, "Target.getTargets", json!({})).await?;
        let frame_id = targets["targetInfos"].as_array().unwrap().iter().find(|info|
            info["type"] == "iframe" && info["url"] == format!("{frame_origin}/frame")
        ).and_then(|info| info["targetId"].as_str())
            .context("fixture did not exercise a separate iframe target")?;
        tabs.check().await?;
        let frame_log = std::mem::take(&mut *observed.lock().unwrap());
        for path in ["/entry", "/again", "/last"] {
            ensure!(frame_success && frame_log.iter().any(|(url, method, private, _)|
                url == path && *method == Method::Get && !private), "failed frame hop {path}: {frame_log:?}");
        }
        // A document redirect back to the parent's site swaps the OOPIF out.
        // Check both ends so a missing first-hop override cannot pass this test.
        page.evaluate(format!(r#"new Promise(resolve => {{
            const frame = document.querySelector('iframe');
            frame.onload = () => resolve(true);
            frame.src = '{frame_origin}/explicit';
        }})"#)).await?;
        tabs.check().await?;
        let navigation = std::mem::take(&mut *observed.lock().unwrap());
        ensure!(navigation.iter().any(|(url, _, _, referer)| url == "/explicit" && *referer),
            "frame navigation did not set the requested referrer: {navigation:?}");
        ensure!(navigation.iter().any(|(url, _, _, referer)| url == "/explicit-landing" && !referer),
            "frame redirect retained the overridden referrer: {navigation:?}");
        // The iframe load event can precede retirement of its old CDP target.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let after = client.call(None, "Target.getTargets", json!({})).await?;
                if !after["targetInfos"].as_array().unwrap().iter().any(|info| info["targetId"] == frame_id) {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.context("frame did not return to the parent process")??;
        tabs.confirm_capture(Some(&listener)).await?;
        // A regex can match the wrong protocol at runtime. Fail that request,
        // keep the loop responsive, and surface the failure even if the page hides it.
        let blocked: bool = page.evaluate(r#"fetch('/reject').then(() => false,
            () => fetch('/untouched').then(r => r.ok))"#).await?.into_value()?;
        ensure!(blocked && !rejected.load(Ordering::Relaxed));
        ensure!(listener.check().unwrap_err().to_string().contains("request override"));
        let mut failed = Vec::new();
        for path in ["/entry","/again","/last","/landing","/explicit-landing"] {
            if !log.iter().any(|(url, method, private, full_referrer)|
                url == path && method == &Method::Get && !private && !full_referrer) {
                failed.push(path);
            }
        }
        for verb in [Method::Options, Method::Post] {
            ensure!(log.iter().any(|(url, method, _, _)| url == "/strict" && *method == verb),
                "missing {verb} at the preflight destination: {log:?}");
        }
        ensure!(failed.is_empty() && success == [true,true,true,true], "failed hops {failed:?}, fetches {success:?}, observed {log:?}");
        Ok(())
    }.await;
    browser.close().await?;
    handler.await?;
    let _ = std::fs::remove_dir_all(directory);
    result
}

pub(super) fn auth_site(
    expected: &'static str,
    credentials_seen: Arc<AtomicBool>,
    redirect: Option<String>,
) -> Result<Site> {
    Site::new(move |request| {
        if request.url() == "/redirect"
            && let Some(location) = &redirect
        {
            let response = Response::from_string("")
                .with_status_code(StatusCode(302))
                .with_header(Header::from_bytes("Location", location.as_str()).unwrap());
            let _ = request.respond(response);
            return;
        }
        let authorization = request
            .headers()
            .iter()
            .find(|header| header.field.equiv("Authorization"));
        if authorization.is_some() {
            credentials_seen.store(true, Ordering::Relaxed);
        }
        let response = if authorization.is_some_and(|header| header.value.as_str() == expected) {
            Response::from_string("<body>authenticated</body>")
        } else {
            Response::from_string("<body>unauthorized</body>")
                .with_status_code(StatusCode(401))
                .with_header(
                    Header::from_bytes("WWW-Authenticate", "Basic realm=\"fixture\"").unwrap(),
                )
        };
        let _ =
            request.respond(response.with_header(
                Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap(),
            ));
    })
}

#[tokio::test]
#[ignore = "requires managed Chromium; run regressify install"]
async fn basic_auth_is_origin_scoped_and_cancels_bad_credentials() -> Result<()> {
    let allowed = Arc::new(AtomicBool::new(false));
    let other_allowed = Arc::new(AtomicBool::new(false));
    let forbidden = Arc::new(AtomicBool::new(false));
    let third = auth_site("Basic dXNlcjpwYXNz", forbidden.clone(), None)?;
    let first = auth_site(
        "Basic dXNlcjpwYXNz",
        allowed.clone(),
        Some(third.origin.clone()),
    )?;
    let second = auth_site("Basic b3RoZXI6cGFzcw==", other_allowed.clone(), None)?;
    let (mut browser, handler, directory) =
        launch_browser("fixture", LaunchOptions::default()).await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let entries = [
            BasicAuth {
                origin: first.origin.clone(),
                username: "user".into(),
                password: "pass".into(),
            },
            BasicAuth {
                origin: second.origin.clone(),
                username: "other".into(),
                password: "pass".into(),
            },
        ];
        let authentication = Policy::install(&browser, &page, &entries).await?.unwrap();
        for site in [&first, &second] {
            page.goto(site.origin.as_str()).await?;
            let text: String = page
                .evaluate("document.body.textContent")
                .await?
                .into_value()?;
            anyhow::ensure!(
                text == "authenticated",
                "unexpected authentication response: {text}"
            );
        }
        let _ =
            tokio::time::timeout(Duration::from_secs(10), page.goto(third.origin.as_str())).await?;
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            page.goto(format!("{}/redirect", first.origin)),
        )
        .await?;
        anyhow::ensure!(
            !forbidden.load(Ordering::Relaxed),
            "credentials leaked to an unconfigured origin"
        );
        anyhow::ensure!(
            allowed.load(Ordering::Relaxed),
            "first origin did not authenticate"
        );
        anyhow::ensure!(
            other_allowed.load(Ordering::Relaxed),
            "second origin did not authenticate"
        );
        authentication.check()?;
        let wrong_page = browser.new_page("about:blank").await?;
        let _wrong_authentication = Policy::install(
            &browser,
            &wrong_page,
            &[BasicAuth {
                origin: third.origin.clone(),
                username: "wrong".into(),
                password: "wrong".into(),
            }],
        )
        .await?;
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            wrong_page.goto(third.origin.as_str()),
        )
        .await?;
        Ok(())
    }
    .await;
    browser.close().await?;
    handler.await?;
    let _ = std::fs::remove_dir_all(directory);
    result
}

fn interaction_page(request: Request) {
    let content = match request.url() {
        "/done" => "<body>done<script src='/slow.js'></script></body>",
        "/slow.js" => {
            std::thread::sleep(Duration::from_millis(150));
            "document.body.dataset.loaded = 'yes';"
        }
        _ => {
            r#"<input id="typed" maxlength="3"><select id="choice"><option value="old">Old</option></select>
            <a id="next" href="/done">Next</a><script>
            const typed = document.querySelector('#typed');
            const keys = [];
            typed.addEventListener('keydown', event => { keys.push(event.key); typed.dataset.keys = JSON.stringify(keys); typed.dataset.trusted = String(event.isTrusted); });
            const choice = document.querySelector('#choice');
            choice.addEventListener('focus', () => {
                setTimeout(() => choice.add(new Option('Ready', 'ready')), 150);
            }, {once:true});
            choice.onchange = () => choice.dataset.focused = String(document.activeElement === choice);
            </script><select id="region"><option>Loading</option></select>
            <script>
            document.querySelector('#region').onfocus = function () {
                setTimeout(() => {
                    this.outerHTML = '<select id="region"><option>Pick</option><option>West</option></select>';
                }, 50);
            };
            </script><input id="other" value="unchanged">
            <input id="early" onfocus="queueMicrotask(() => document.querySelector('#other').focus())"
                onpaste="event.preventDefault(); document.body.dataset.misdirected = 'yes'">
            <input id="redirect" oninput="document.querySelector('#other').focus()">
            <input id="clipboard" onpaste="document.querySelector('#other').focus()">
            <input id="shortcut" onkeydown="if (event.key === 'Shift') document.querySelector('#other').focus()">
            <input id="replace" oninput="const copy = this.cloneNode(); copy.removeAttribute('oninput'); this.replaceWith(copy); copy.focus()">"#
        }
    };
    let mime = if request.url() == "/slow.js" {
        "application/javascript"
    } else {
        "text/html"
    };
    let _ = request.respond(
        Response::from_string(content)
            .with_header(Header::from_bytes("Content-Type", mime).unwrap()),
    );
}

#[tokio::test]
#[ignore = "requires managed Chromium; run regressify install"]
async fn navigation_default_allows_slow_document_responses() -> Result<()> {
    let site = Site::new(|request| {
        match request.url() {
            "/slow" => std::thread::sleep(Duration::from_secs(31)),
            "/timeout" => std::thread::sleep(Duration::from_millis(250)),
            _ => {}
        }
        let _ = request.respond(
            Response::from_string("<body>ready</body>")
                .with_header(Header::from_bytes("Content-Type", "text/html").unwrap()),
        );
    })?;
    let (mut browser, handler, directory) =
        launch_browser("navigation-timeout", LaunchOptions::default()).await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let runtime = super::runtime::Runtime::new(&browser, &page).await?;
        let target = runtime.target(&None, Duration::from_secs(5)).await?;
        target
            .navigate(&format!("{}/slow", site.origin), &Default::default())
            .await?;
        let loaded: bool = target
            .evaluate("document.readyState === 'complete'")
            .await?
            .into_value()?;
        anyhow::ensure!(loaded, "navigation returned before the document loaded");

        let error = target
            .navigate(
                &format!("{}/timeout", site.origin),
                &crate::types::GotoParameters {
                    timeout: Some(25),
                    ..Default::default()
                },
            )
            .await
            .expect_err("explicit navigation timeout must remain bounded");
        let message = error.to_string();
        anyhow::ensure!(
            message == "Navigation exceeded 25ms"
                || message == "Timed out waiting for CDP Page.navigate",
            "unexpected navigation timeout error: {message}"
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
async fn navigation_options_wait_for_load_and_network_idle() -> Result<()> {
    let site = Site::new(interaction_page)?;
    let (mut browser, handler, directory) =
        launch_browser("navigation-options", LaunchOptions::default()).await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let runtime = super::runtime::Runtime::new(&browser, &page).await?;
        let target = runtime.target(&None, Duration::from_secs(5)).await?;
        for wait in [
            crate::types::NavigationWait::Load,
            crate::types::NavigationWait::NetworkIdle,
        ] {
            target
                .navigate(
                    &format!("{}/done", site.origin),
                    &crate::types::GotoParameters {
                        wait_until: Some(wait),
                        timeout: Some(5000),
                        referer: Some(format!("{}/source", site.origin)),
                    },
                )
                .await?;
            let loaded: bool = target
                .evaluate("document.body.dataset.loaded === 'yes'")
                .await?
                .into_value()?;
            anyhow::ensure!(
                loaded,
                "navigation returned before external script completed"
            );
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
async fn css_only_selectors_in_hide_and_remove() -> Result<()> {
    use super::{
        runtime::Runtime,
        storage_state::StorageState,
        test_action::{ActionExecutionContext, exec_test_action},
    };
    use crate::{
        config::ResolvedConfig,
        types::{Frame, TestScenario, TestSuite},
    };
    use serde_json::json;

    let site = Site::new(|request| {
        let body = r#"<style>main { display: none }</style>
            <main><h2>Products</h2><h2 data-result><span>Products</span></h2></main>
            <aside id="note;"><template shadowrootmode="open"><b id="shadow">Shadow</b></template></aside>"#;
        let _ = request.respond(
            Response::from_string(body)
                .with_header(Header::from_bytes("Content-Type", "text/html").unwrap())
                .with_header(
                    Header::from_bytes("Content-Security-Policy", "style-src 'none'").unwrap(),
                ),
        );
    })?;
    let (mut browser, handler, directory) =
        launch_browser("css-actions", Default::default()).await?;
    let result = async {
        let page = browser.new_page(site.origin.as_str()).await?;
        let runtime = Runtime::new(&browser, &page).await?;
        let storage = StorageState::install(&browser, &page, None, &site.origin).await?;
        let suite = TestSuite::default();
        let scenario = TestScenario { url: site.origin.clone(), ..Default::default() };
        let config = ResolvedConfig { element_timeout_ms: 2000, ..Default::default() };
        let ctx = || ActionExecutionContext { page: &page, runtime: &runtime, storage: &storage,
            test_suite: &suite, scenario: &scenario, config: &config, url_replacements: &[],
            viewport_label: None, log_prefix: "css-actions" };
        for action in [
            json!({"wait":r#"main h2:text-is("Products")"#}),
            json!({"wait":"h2[data-result]", "text":"Products"}),
            json!({"wait":"#shadow"}),
        ] {
            exec_test_action(ctx(), &serde_json::from_value(action)?).await?;
        }
        let child_url = site.origin.replace("127.0.0.1", "localhost");
        page.evaluate(format!("(async () => {{
            for (const [id, url] of [['cross', {}], ['same', location.href]]) {{
                const child = document.createElement('iframe');
                child.id = id;
                child.src = url;
                const loaded = new Promise(resolve => child.onload = resolve);
                document.body.append(child);
                await loaded;
            }}
        }})()", serde_json::to_string(&child_url)?)).await?;
        let cross = Some(Frame::Single("css=#cross".into()));
        let same = Some(Frame::Single("css=#same".into()));
        for scope in [&cross, &same, &None] {
            let target = runtime.target(scope, Duration::from_secs(5)).await?;
            let unmasked: bool = target.evaluate(r#"getComputedStyle(document.querySelector('main')).display !== 'none'
                && getComputedStyle(document.querySelector('h2')).display !== 'none'
                && getComputedStyle(document.querySelector('[data-result]')).visibility === 'visible'"#).await?.into_value()?;
            ensure!(unmasked, "CSP was not enforced or frame actions reached the parent");
            for action in [
                json!({"hide":"h2/* heading */[data-result]", "frame":scope}),
                json!({"remove":"main > h2:not([data-result])", "frame":scope}),
            ] {
                exec_test_action(ctx(), &serde_json::from_value(action)?).await?;
            }
            // A theme swap owns the page's adopted sheets, not Regressify's masks.
            let mut events = runtime.client().subscribe();
            target.evaluate(r#"(() => {
                const theme = new CSSStyleSheet();
                theme.replaceSync('main { --theme: switched }');
                window.document.adoptedStyleSheets = [theme];
                window.document.head.append(window.document.createElement('style'));
            })()"#).await?;
            let styled: bool = target.evaluate(r#"getComputedStyle(document.querySelector('[data-result]')).visibility === 'hidden'
                && getComputedStyle(document.querySelector('h2')).display === 'none'
                && getComputedStyle(document.querySelector('main')).getPropertyValue('--theme').trim() === 'switched'
                && getComputedStyle(document.querySelector('#shadow')).visibility === 'visible'"#).await?.into_value()?;
            ensure!(styled, "CSS action masks did not survive the theme change under CSP (frame: {})", scope.is_some());
            // Responses follow earlier session events, so the evaluations above flushed them.
            while let Ok(event) = events.try_recv() {
                ensure!(!event.method.starts_with("CSS.") && !event.method.starts_with("DOM."),
                    "hide/remove left {} streaming page stylesheet events", event.method);
            }
        }
        for (action, reason) in [
            (json!({"hide":r#"main h2:text-is("Products")"#}), "SyntaxError"),
            (json!({"remove":"text=Products"}), "SyntaxError"),
            (json!({"hide":"#shadow"}), "Timed out"),
            (json!({"hide":"#note;"}), "SyntaxError"),
        ] {
            let action = serde_json::from_value(action)?;
            let error = exec_test_action(ctx(), &action).await.expect_err("invalid or shadow-only mask succeeded");
            let detail = format!("{error:#}");
            ensure!(detail.contains(reason) && detail.contains("standard CSS only; shadow roots are not searched"),
                "expected {reason:?} with CSS scope: {detail}");
        }
        Ok(())
    }.await;
    browser.close().await?;
    handler.await?;
    let _ = std::fs::remove_dir_all(directory);
    result
}

#[tokio::test]
#[ignore = "requires managed Chromium; run regressify install"]
async fn action_keyboard_selection_and_navigation_work_in_frames() -> Result<()> {
    use super::{
        runtime::Runtime,
        storage_state::StorageState,
        test_action::{ActionExecutionContext, exec_test_action},
    };
    use crate::{
        config::ResolvedConfig,
        types::{Frame, TestAction, TestScenario, TestSuite},
    };
    let inner = Site::new(interaction_page)?;
    let outer = Site::new(interaction_page)?;
    let (mut browser, handler, directory) =
        launch_browser("interactions", LaunchOptions::default()).await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let runtime = Runtime::new(&browser, &page).await?;
        let storage = StorageState::install(&browser, &page, None, &outer.origin).await?;
        page.goto(outer.origin.as_str()).await?;
        page.evaluate(format!("(() => {{ const child = document.createElement('iframe'); child.src = {}; document.body.append(child); }})()", serde_json::to_string(&inner.origin.replace("127.0.0.1", "localhost"))?)).await?;
        let suite = TestSuite::default();
        let scenario = TestScenario { url: outer.origin.clone(), ..Default::default() };
        let config = ResolvedConfig::default();
        let context = || ActionExecutionContext { page: &page, runtime: &runtime, storage: &storage, test_suite: &suite, scenario: &scenario, config: &config, url_replacements: &[], viewport_label: None, log_prefix: "fixture" };
        let foreground = browser.new_page("about:blank").await?;
        foreground.bring_to_front().await?;
        let background_input = serde_json::from_value(serde_json::json!({"input":"#other","value":"x"}))?;
        exec_test_action(context(), &background_input).await?;
        ensure!(page.evaluate("document.querySelector('#other').value === 'x'").await?.into_value::<bool>()?);
        let child_input = serde_json::from_value(serde_json::json!({"input":"#other","value":"z","frame":"iframe"}))?;
        exec_test_action(context(), &child_input).await?;
        let child = runtime.target(&Some(Frame::Single("iframe".into())), Duration::from_secs(30)).await?;
        ensure!(child.evaluate("document.querySelector('#other').value === 'z'").await?.into_value::<bool>()?);
        child.evaluate("document.querySelector('#other').value = 'unchanged'").await?;
        page.bring_to_front().await?;
        page.evaluate("document.querySelector('#other').value = 'unchanged'").await?;
        let invalid = serde_json::from_value(serde_json::json!({"select":"#other","value":"bad"}))?;
        let error = exec_test_action(context(), &invalid).await.expect_err("non-select target");
        ensure!(error.to_string().contains("requires a <select>"));
        ensure!(page.evaluate("document.activeElement.id !== 'other'").await?.into_value::<bool>()?,
            "Wrong select target received focus");
        page.evaluate(r#"(() => {
            const select = document.createElement('select');
            select.id = 'blocked';
            select.add(new Option('Option', 'ok'));
            select.onfocus = () => select.setAttribute('aria-disabled', 'true');
            document.body.append(select);
        })()"#).await?;
        let blocked = serde_json::from_value(serde_json::json!({"select":"#blocked", "value":"ok"}))?;
        let short = ResolvedConfig { element_timeout_ms: 700, ..Default::default() };
        let error = exec_test_action(ActionExecutionContext {config:&short, ..context()}, &blocked)
            .await.expect_err("select disabled by focus handler");
        ensure!(error.to_string().contains("disabled"), "Lost select readiness reason: {error}");
        let main = runtime.target(&None, Duration::from_secs(30)).await?;
        page.evaluate(r#"(() => {
            const select = document.createElement('select');
            select.id = 'delayed-region';
            select.onfocus = () => {
                select.remove();
                setTimeout(() => {
                    const replacement = document.createElement('select');
                    replacement.id = select.id;
                    replacement.add(new Option('Choose', ''));
                    replacement.add(new Option('West', 'west'));
                    window.notifications = [];
                    for (const event of ['input', 'change']) replacement.addEventListener(event, () => notifications.push(event));
                    document.body.append(replacement);
                }, 1200);
            };
            document.body.append(select);
        })()"#).await?;
        let delayed = serde_json::from_value(serde_json::json!({"select":"#delayed-region","value":"west"}))?;
        let budget = ResolvedConfig { actionability_timeout_ms: 600, element_timeout_ms: 5000, ..Default::default() };
        exec_test_action(ActionExecutionContext { config: &budget, ..context() }, &delayed).await?;
        ensure!(page.evaluate("document.querySelector('#delayed-region').value === 'west' && notifications.join() === 'input,change'").await?.into_value::<bool>()?,
            "Selection should survive a delayed replacement without replaying events");
        // Make the option available just after the first unsuccessful option
        // lookup, while less than a normal poll interval remains.
        main.evaluate(r#"(() => {
            const select = document.querySelector('#delayed-region');
            const options = select.options;
            Object.defineProperty(select, 'options', {get() {
                if (options.length === 2) queueMicrotask(() => select.add(new Option('Late', 'late')));
                return options;
            }});
        })()"#).await?;
        let late = serde_json::from_value(serde_json::json!({"select":"#delayed-region","value":"late"}))?;
        let last_poll = ResolvedConfig { element_timeout_ms: 130, ..Default::default() };
        exec_test_action(ActionExecutionContext { config: &last_poll, ..context() }, &late).await?;
        ensure!(main.evaluate("document.querySelector('#delayed-region').value === 'late'").await?.into_value::<bool>()?);
        let absent = serde_json::from_value(serde_json::json!({"select":"#delayed-region","value":"absent"}))?;
        let error = exec_test_action(ActionExecutionContext { config: &short, ..context() }, &absent).await.expect_err("absent option");
        ensure!(error.to_string().contains("requested option not found"), "Missing final select cause: {error}");
        for frame in [None, Some(Frame::Single("iframe".into()))] {
            for action in [
                serde_json::json!({"select":"#choice", "value":"ready", "frame":frame}),
                serde_json::json!({"select":"#region", "label":"West", "frame":frame}),
                serde_json::json!({"input":"#typed", "value":"Ab+c", "append":true, "frame":frame}),
            ] {
                let action: TestAction = serde_json::from_value(action)?;
                exec_test_action(context(), &action).await?;
            }
            let target = runtime.target(&frame, Duration::from_secs(30)).await?;
            ensure!(target.evaluate("document.querySelector('#choice').dataset.focused === 'true'").await?.into_value::<bool>()?,
                "Selection did not focus the native control before changing it");
            ensure!(target.evaluate("document.querySelector('#region').value === 'West'").await?.into_value::<bool>()?,
                "Selection did not follow a replaced native select");
            let expected_url = if frame.is_some() {
                format!("{}/", inner.origin.replace("127.0.0.1", "localhost"))
            } else {
                format!("{}/", outer.origin)
            };
            anyhow::ensure!(target.url().await?.as_deref() == Some(expected_url.as_str()), "URL read did not use the selected frame");
            let action: TestAction = serde_json::from_value(serde_json::json!({"wait":"#typed", "url":expected_url, "frame":frame}))?;
            exec_test_action(context(), &action).await?;
            let values: serde_json::Value = target.evaluate("(() => { const input = document.querySelector('#typed'); return {value:input.value, keys:JSON.parse(input.dataset.keys), trusted:input.dataset.trusted, choice:document.querySelector('#choice').value}; })()").await?.into_value()?;
            anyhow::ensure!(values["value"] == "Ab+", "maxlength was bypassed: {values}");
            anyhow::ensure!(values["keys"] == serde_json::json!(["A", "b", "+", "c"]), "typing did not dispatch per-character key events: {values}");
            anyhow::ensure!(values["trusted"] == "true" && values["choice"] == "ready", "trusted typing or delayed options failed");
            for key in ["Shift", "ControlOrMeta+A", "Backspace", "+"] {
                let action: TestAction = serde_json::from_value(serde_json::json!({"press":"#typed", "key":key, "frame":frame}))?;
                exec_test_action(context(), &action).await?;
            }
            let value: String = target.evaluate("document.querySelector('#typed').value").await?.into_value()?;
            anyhow::ensure!(value == "+", "keyboard shortcut or literal plus failed: {value}");
            for value in [
                serde_json::json!({"paste":"#early","value":"sample","frame":frame}),
                serde_json::json!({"paste":"#clipboard","value":"sample","frame":frame}),
                serde_json::json!({"input":"#redirect","value":"ab","typingDelay":10,"append":true,"frame":frame}),
                serde_json::json!({"input":"#replace","value":"ab","append":true,"frame":frame}),
                serde_json::json!({"press":"#shortcut","key":"Shift+x","frame":frame}),
            ] {
                let action = serde_json::from_value(value)?;
                let result = exec_test_action(context(), &action).await;
                ensure!(target.evaluate("!document.body.dataset.misdirected").await?.into_value::<bool>()?,
                    "A focus handler redirected the paste event");
                ensure!(target.evaluate("document.querySelector('#other').value === 'unchanged'").await?.into_value::<bool>()?,
                    "A focus change redirected editing to a different input");
                let error = result.expect_err("focus loss must stop targeted editing");
                ensure!(error.to_string().contains("focus"), "Unexpected failure: {error}");
            }
            ensure!(target.evaluate("document.querySelector('#replace').value === 'a'").await?.into_value::<bool>()?,
                "Typing continued on a replacement node with the same selector");
            target.evaluate(r#"(() => {
                document.body.style.height = '400vh';
                window.scrollTo(0, 150);
                window.document.addEventListener('scroll', e => {
                    if (!e.isTrusted) document.body.dataset.syntheticScroll = 'yes';
                    else document.body.dataset.observedY = String(scrollY);
                });
            })()"#).await?;
            for (root, expected) in [("body", 225), ("html", 300)] {
                let action = serde_json::from_value(serde_json::json!({"scroll":root, "offset":{"x":0,"y":75}, "frame":frame}))?;
                exec_test_action(context(), &action).await?;
                ensure!(target.evaluate(format!("document.body.dataset.observedY === '{expected}'")).await?.into_value::<bool>()?,
                    "Scroll returned before page listeners observed position {expected}");
            }
            let y: f64 = target.evaluate("scrollY").await?.into_value()?;
            ensure!(y == 300.0, "Root scroll offsets must accumulate from the original position, got {y}");
            ensure!(target.evaluate("!document.body.dataset.syntheticScroll").await?.into_value::<bool>()?,
                "Scroll emitted a duplicate synthetic event");
        }
        let action: TestAction = serde_json::from_value(serde_json::json!({"click":"#next"}))?;
        exec_test_action(context(), &action).await?;
        let loaded: String = page.evaluate("document.body.dataset.loaded").await?.into_value()?;
        anyhow::ensure!(loaded == "yes", "click completed before the navigation loaded");
        Ok(())
    }.await;
    browser.close().await?;
    handler.await?;
    let _ = std::fs::remove_dir_all(directory);
    result
}

#[tokio::test]
#[ignore = "requires managed Chromium; run regressify install"]
async fn url_waits_follow_delayed_redirects_and_same_document_navigation() -> Result<()> {
    use super::{
        runtime::Runtime,
        storage_state::StorageState,
        test_action::{ActionExecutionContext, exec_test_action},
    };
    use crate::{
        config::ResolvedConfig,
        types::{TestAction, TestScenario, TestSuite},
    };

    let destination = Site::new(|request| {
        let content = if request.url() == "/callback" {
            "<body><script>setTimeout(() => location.replace('/done?flow=login#signed-in'), 150);</script></body>"
        } else {
            "<body><div id='signed-in'>Signed in</div></body>"
        };
        let _ =
            request.respond(Response::from_string(content).with_header(
                Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap(),
            ));
    })?;
    let destination_origin = destination.origin.replace("127.0.0.1", "localhost");
    let callback_url = format!("{destination_origin}/callback");
    let source = Site::new(move |request| {
        let response = if request.url() == "/authorize" {
            Response::from_string("")
                .with_status_code(StatusCode(302))
                .with_header(Header::from_bytes("Location", callback_url.as_str()).unwrap())
        } else {
            Response::from_string(
                "<body><button id='login' onclick=\"setTimeout(() => location.assign('/authorize'), 250)\">Log in</button></body>",
            )
        };
        let _ =
            request.respond(response.with_header(
                Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap(),
            ));
    })?;
    let (mut browser, handler, directory) =
        launch_browser("url-waits", LaunchOptions::default()).await?;
    let result: Result<()> = async {
        let page = browser.new_page("about:blank").await?;
        let runtime = Runtime::new(&browser, &page).await?;
        let storage = StorageState::install(&browser, &page, None, &source.origin).await?;
        page.goto(source.origin.as_str()).await?;
        let suite = TestSuite::default();
        let scenario = TestScenario {
            url: source.origin.clone(),
            ..Default::default()
        };
        let config = ResolvedConfig::default();
        let context = || ActionExecutionContext {
            page: &page,
            runtime: &runtime,
            storage: &storage,
            test_suite: &suite,
            scenario: &scenario,
            config: &config,
            url_replacements: &[],
            viewport_label: None,
            log_prefix: "fixture",
        };
        for action in [
            serde_json::json!({"click": "#login"}),
            serde_json::json!({
                "wait": "#signed-in",
                "url": format!("{destination_origin}/done?flow=login#signed-in")
            }),
        ] {
            let action: TestAction = serde_json::from_value(action)?;
            exec_test_action(context(), &action).await?;
        }
        let target = runtime.target(&None, Duration::from_secs(30)).await?;
        target
            .evaluate("history.pushState({}, '', '?flow=spa#ready')")
            .await?;
        let action: TestAction = serde_json::from_value(serde_json::json!({
            "wait": "#signed-in",
            "url": format!("{destination_origin}/done?flow=spa#ready")
        }))?;
        exec_test_action(context(), &action).await?;

        let timeout_config = ResolvedConfig {
            element_timeout_ms: 300,
            ..Default::default()
        };
        let action: TestAction = serde_json::from_value(serde_json::json!({
            "wait": 0,
            "url": format!("{destination_origin}/never")
        }))?;
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            exec_test_action(
                ActionExecutionContext {
                    config: &timeout_config,
                    ..context()
                },
                &action,
            ),
        )
        .await?
        .err()
        .ok_or_else(|| anyhow!("URL wait unexpectedly matched a different destination"))?;
        anyhow::ensure!(
            error.to_string().contains("Timeout waiting for URL"),
            "unexpected URL wait error: {error}"
        );
        Ok(())
    }
    .await;
    browser.close().await?;
    handler.await?;
    let _ = std::fs::remove_dir_all(directory);
    result
}

const SIMPLIFICATION_BLOCK: usize = 8;

/// Deterministic opaque noise: no block of it is uniform, so every pixelated
/// block is distinguishable from the source.
fn noise_pixels(seed: u32, width: usize, height: usize) -> Vec<rgb::RGBA8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9) ^ 0x5EED;
    (0..width * height)
        .map(|_| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let [low, red, green, blue] = state.to_le_bytes();
            rgb::RGBA8::new(red, green, blue ^ low, 255)
        })
        .collect()
}

fn stripe_svg() -> String {
    let mut svg =
        String::from(r#"<svg xmlns="http://www.w3.org/2000/svg" width="96" height="96">"#);
    for column in 0..96 {
        svg.push_str(&format!(
            r#"<rect x="{column}" y="0" width="1" height="96" fill="rgb({},{},{})"/>"#,
            column * 37 % 256,
            column * 91 % 256,
            column * 53 % 256
        ));
    }
    for row in (0..96).step_by(3) {
        svg.push_str(&format!(
            r#"<rect x="0" y="{row}" width="96" height="1" fill="rgb({},0,{})"/>"#,
            row * 7 % 256,
            255 - row * 5 % 256
        ));
    }
    svg.push_str("</svg>");
    svg
}

const SIMPLIFICATION_SCENES: &str = r#"<!doctype html>
<html><head><style>
body { margin: 0; background: rgb(255, 255, 255); font: 20px/24px sans-serif; color: rgb(0, 0, 0); }
.scene { position: absolute; }
.scene > img { display: block; }
.badge { position: absolute; left: 8px; top: 8px; width: 30px; height: 20px; }
.pseudo-badge::before { content: ''; position: absolute; left: 8px; top: 8px; width: 30px; height: 20px; background: rgb(255, 0, 255); }
</style></head><body>
<img id="plain" class="scene" src="/noise/1/96/96.png" width="96" height="96" style="left:10px;top:10px">
<img id="svgimg" class="scene" src="/pattern.svg" width="96" height="96" style="left:120px;top:10px">
<video id="video" class="scene" poster="/noise/2/96/96.png" width="96" height="96" style="left:230px;top:10px"></video>
<img id="partial" class="scene" src="/noise/3/67/67.png" width="67" height="67" style="left:340px;top:10px">
<img id="small" class="scene" src="/noise/4/40/40.png" width="40" height="40" style="left:430px;top:10px">
<img id="excluded" class="scene keep" src="/noise/5/96/96.png" width="96" height="96" style="left:480px;top:10px">
<div class="scene keep-zone" style="left:590px;top:10px"><img id="zone" src="/noise/6/96/96.png" width="96" height="96"></div>
<img id="hidden" src="/noise/7/96/96.png" width="96" height="96" style="display:none">
<img id="filtered" class="scene" src="/noise/8/96/96.png" width="96" height="96" style="left:10px;top:130px;filter:grayscale(1)">
<img id="scaled" class="scene" src="/noise/9/96/96.png" width="96" height="96" style="left:120px;top:130px;transform:scale(0.75);transform-origin:0 0">
<div class="scene" style="left:230px;top:130px;display:grid"><img id="grid-img" src="/noise/10/96/96.png" width="96" height="96" style="grid-area:1/1"><span style="grid-area:1/1;align-self:center;justify-self:center;color:rgb(255,0,0);background:rgb(255,255,0)">GRID</span></div>
<div class="scene" style="left:340px;top:130px;width:220px"><img id="negative-img" src="/noise/11/96/96.png" width="96" height="96" style="display:inline"><span style="display:inline-block;margin-left:-60px;background:rgb(255,200,0)">NEW</span></div>
<svg class="scene" width="96" height="96" style="left:590px;top:130px"><image id="svgimage" href="/noise/12/96/96.png" width="96" height="96"/></svg>
<svg class="scene" width="96" height="96" viewBox="0 0 48 48" style="left:700px;top:130px"><image id="svgscaled" href="/noise/13/48/48.png" width="48" height="48"/></svg>
<div class="scene" style="left:10px;top:250px"><span id="earlier-badge" class="badge" style="background:rgb(0,0,255)"></span><img id="earlier-img" src="/noise/14/96/96.png" width="96" height="96"></div>
<div class="scene" style="left:120px;top:250px"><img id="later-img" src="/noise/15/96/96.png" width="96" height="96"><span id="later-badge" class="badge" style="background:rgb(0,160,0)"></span></div>
<div class="scene" style="left:230px;top:250px"><span id="earlier-z-badge" class="badge" style="z-index:1;background:rgb(0,0,255)"></span><img id="earlier-z-img" src="/noise/16/96/96.png" width="96" height="96"></div>
<div class="scene pseudo-badge" style="left:340px;top:250px"><img id="pseudo-img" src="/noise/17/96/96.png" width="96" height="96"></div>
<div class="scene" style="left:450px;top:250px;width:96px"><div id="hero-clip" style="height:64px;overflow:hidden"><img id="hero-img" src="/noise/18/96/128.png" width="96" height="128" style="display:block"></div><p style="margin:0">Caption</p></div>
<div class="scene" style="left:560px;top:250px;width:96px"><img id="caption-over-img" src="/noise/19/96/96.png" width="96" height="96"><div style="margin-top:-30px;color:rgb(255,255,255)">Over</div></div>
<div class="scene" style="left:670px;top:250px;width:96px"><img id="bg-under-img" src="/noise/20/96/96.png" width="96" height="96"><div style="margin-top:-30px;height:20px;background:rgb(0,0,0)"></div></div>
</body></html>"#;

/// Cases beyond the basic scenes: misaligned SVG images and quarter turns,
/// decorated images, and overlays that only a transform, relative offset, or
/// shadow moves over an image. Each whole-pixel 120 px cell holds one case.
const SIMPLIFICATION_SHARP_CASES: &str = r#"<!doctype html>
<html><head><style>
body { margin: 0; background: rgb(255, 255, 255); font: 16px/20px sans-serif; color: rgb(0, 0, 0); }
.cell { position: absolute; box-sizing: border-box; width: 120px; height: 120px; padding: 12px; }
.cell img, .cell video, .cell svg { display: block; }
.shift::before { content: ''; position: absolute; left: 96px; top: 20px; width: 20px; height: 20px; background: rgb(255, 0, 255); transform: translateX(-60px); }
.nudge { height: 12px; }
.nudge::before { content: ''; display: block; position: relative; top: 30px; width: 40px; height: 12px; background: rgb(0, 200, 200); }
.caption { color: rgb(255, 255, 255); text-shadow: 0 -30px 0 rgb(255, 0, 0); }
.drop { position: absolute; left: 20px; top: 100px; width: 30px; height: 10px; background: rgb(255, 255, 255); filter: drop-shadow(0 -40px 0 rgb(0, 0, 255)); }
</style></head><body>
<div class="cell" id="c-svg-offset" style="left:10px;top:10px"><svg width="96" height="96"><image id="svg-offset" x="20" href="/noise/40/76/96.png" width="76" height="96"/></svg></div>
<div class="cell" id="c-svg-fraction" style="left:140px;top:10px"><svg width="96" height="96"><g transform="translate(0.5, 0.5)"><image id="svg-fraction" href="/noise/41/88/88.png" width="88" height="88"/></g></svg></div>
<div class="cell" id="c-svg-whole" style="left:270px;top:10px"><svg width="96" height="96"><g transform="translate(8, 4)"><image id="svg-whole" href="/noise/42/80/80.png" width="80" height="80"/></g></svg></div>
<div class="cell" id="c-odd-turn" style="left:400px;top:10px"><img id="odd-turn" src="/noise/43/97/96.png" width="97" height="96" style="transform:rotate(90deg)"></div>
<div class="cell" id="c-even-turn" style="left:530px;top:10px"><img id="even-turn" src="/noise/44/96/96.png" width="96" height="96" style="transform:rotate(90deg)"></div>
<div class="cell" id="c-odd-flip" style="left:660px;top:10px"><img id="odd-flip" src="/noise/45/97/96.png" width="97" height="96" style="transform:scale(-1, 1)"></div>
<div class="cell" id="c-shadowed" style="left:10px;top:140px"><img id="shadowed" src="/noise/46/80/80.png" width="80" height="80" style="box-shadow:6px 6px 0 rgb(0, 0, 0)"></div>
<div class="cell" id="c-bordered" style="left:140px;top:140px"><img id="bordered" src="/noise/47/80/80.png" width="80" height="80" style="border:4px solid rgb(0, 128, 255)"></div>
<div class="cell" id="c-padded" style="left:270px;top:140px"><img id="padded" src="/noise/48/80/80.png" width="80" height="80" style="padding:4px;background:rgb(255, 220, 0)"></div>
<div class="cell" id="c-rounded" style="left:400px;top:140px"><img id="rounded" src="/noise/49/80/80.png" width="80" height="80" style="border-radius:12px"></div>
<div class="cell" id="c-outlined" style="left:530px;top:140px"><img id="outlined" src="/noise/50/80/80.png" width="80" height="80" style="outline:3px solid rgb(255, 0, 0)"></div>
<div class="cell" id="c-clipped" style="left:660px;top:140px"><img id="clipped" src="/noise/51/80/80.png" width="80" height="80" style="clip-path:inset(4px)"></div>
<div class="cell" id="c-masked" style="left:10px;top:270px"><img id="masked" src="/noise/52/80/80.png" width="80" height="80" style="mask-image:linear-gradient(rgb(0, 0, 0), transparent)"></div>
<div class="cell" id="c-rounded-video" style="left:140px;top:270px"><video id="rounded-video" poster="/noise/53/96/96.png" width="96" height="96" style="border-radius:12px"></video></div>
<div class="cell shift" id="c-shift-img" style="left:270px;top:270px"><img id="shift-img" src="/noise/54/80/80.png" width="80" height="80"></div>
<div class="cell" id="c-nudge-img" style="left:400px;top:270px"><div class="nudge"></div><img id="nudge-img" src="/noise/55/80/80.png" width="80" height="80"></div>
<div class="cell" id="c-caption-img" style="left:530px;top:270px"><img id="caption-img" src="/noise/56/80/80.png" width="80" height="80"><div class="caption">Shadow</div></div>
<div class="cell" id="c-drop-img" style="left:660px;top:270px"><span class="drop"></span><img id="drop-img" src="/noise/57/80/80.png" width="80" height="80"></div>
</body></html>"#;

const SIMPLIFICATION_GALLERY: &str = r#"<!doctype html>
<html><head><style>
body { margin: 0; background: rgb(255, 255, 255); font: 16px/20px sans-serif; }
img { display: block; }
#header { position: sticky; top: 0; height: 40px; background: rgb(200, 0, 120); }
#intro { height: 280px; }
#gallery { width: 400px; }
#spacer { height: 600px; }
#status { position: absolute; left: 600px; top: 50px; width: 30px; height: 30px; background: rgb(128, 128, 128); }
#toggle { position: absolute; left: 540px; top: 100px; appearance: none; border: 0; padding: 0; background: rgb(0, 0, 0); color: rgb(255, 255, 255); font: 16px/20px sans-serif; }
#open, #open:visited { position: absolute; left: 540px; top: 150px; color: rgb(0, 0, 0); text-decoration: none; }
:focus { outline: none; }
</style></head><body>
<div id="header"></div>
<div id="intro"><img id="hero" src="/noise/31/128/128.png" width="128" height="128"><div class="keep-zone"><img id="kept" src="/noise/32/96/96.png" width="96" height="96"></div></div>
<div id="gallery"><img id="g1" src="/noise/33/400/300.png" width="400" height="300"><img id="g2" src="/noise/34/400/300.png" width="400" height="300"><img id="g3" src="/noise/35/400/300.png" width="400" height="300"></div>
<div id="spacer"></div>
<div id="status"></div>
<button id="toggle">Toggle</button>
<a id="open" href="/popup" target="_blank">Open popup</a>
<script>
document.getElementById('toggle').addEventListener('click', () => {
  const flags = document.querySelectorAll('[data-regressify-simplify]').length;
  const filtered = [...document.images].some(image => getComputedStyle(image).filter !== 'none');
  document.getElementById('status').style.background = flags === 0 && !filtered ? 'rgb(0, 160, 0)' : 'rgb(220, 0, 0)';
});
</script>
</body></html>"#;

const SIMPLIFICATION_POPUP: &str = r#"<!doctype html>
<html><head><style>body { margin: 0; background: rgb(255, 255, 255); } img { display: block; }</style></head>
<body><img id="popup-image" src="/noise/36/160/120.png" width="160" height="120"></body></html>"#;

fn simplification_page(request: Request) {
    let path = request
        .url()
        .split('?')
        .next()
        .unwrap_or_default()
        .to_owned();
    let respond = |request: Request, body: Vec<u8>, content_type: &str, csp: Option<&str>| {
        let mut response = Response::from_data(body)
            .with_header(Header::from_bytes("Content-Type", content_type).unwrap());
        if let Some(csp) = csp {
            response =
                response.with_header(Header::from_bytes("Content-Security-Policy", csp).unwrap());
        }
        let _ = request.respond(response);
    };
    if let Some(spec) = path
        .strip_prefix("/noise/")
        .and_then(|spec| spec.strip_suffix(".png"))
    {
        let parts: Vec<usize> = spec
            .split('/')
            .filter_map(|part| part.parse().ok())
            .collect();
        if let [seed, width, height] = parts[..] {
            let png = lodepng::encode32(&noise_pixels(seed as u32, width, height), width, height)
                .unwrap();
            return respond(request, png, "image/png", None);
        }
    }
    match path.as_str() {
        "/pattern.svg" => respond(request, stripe_svg().into_bytes(), "image/svg+xml", None),
        "/scenes" => respond(request, SIMPLIFICATION_SCENES.into(), "text/html", None),
        "/gallery" => respond(request, SIMPLIFICATION_GALLERY.into(), "text/html", None),
        "/sharp-cases" => respond(request, SIMPLIFICATION_SHARP_CASES.into(), "text/html", None),
        "/popup" => respond(request, SIMPLIFICATION_POPUP.into(), "text/html", None),
        // Inline <style> elements and style attributes are blocked; only
        // same-origin resources and CSSOM changes remain.
        "/csp" => respond(
            request,
            br#"<!doctype html><html><head></head><body><p id="csp-hidden">Visible</p><img id="csp" src="/noise/21/96/96.png" width="96" height="96"></body></html>"#.to_vec(),
            "text/html",
            Some("default-src 'self'; style-src 'self'"),
        ),
        "/base" => {
            use base64::Engine as _;
            let png = lodepng::encode32(&noise_pixels(22, 96, 96), 96, 96).unwrap();
            let html = format!(
                r#"<!doctype html><html><head><base href="https://example.invalid/elsewhere/"></head><body style="margin:0"><img id="based" src="data:image/png;base64,{}" width="96" height="96" style="display:block"></body></html>"#,
                base64::engine::general_purpose::STANDARD.encode(png)
            );
            respond(request, html.into_bytes(), "text/html", None)
        }
        _ => {
            let _ = request.respond(Response::empty(404));
        }
    }
}

type Capture = lodepng::Bitmap<rgb::RGBA8>;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Area {
    fn contains(&self, x: usize, y: usize) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    fn intersects(&self, other: &Area) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }
}

fn capture_pixel(image: &Capture, x: usize, y: usize) -> rgb::RGBA8 {
    image.buffer[y * image.width + x]
}

/// Pixels inside `area` that differ between two captures.
fn changed_pixels(first: &Capture, second: &Capture, area: Area) -> usize {
    (area.y..area.y + area.height)
        .flat_map(|y| (area.x..area.x + area.width).map(move |x| (x, y)))
        .filter(|&(x, y)| capture_pixel(first, x, y) != capture_pixel(second, x, y))
        .count()
}

/// Pixels breaking uniform blocks aligned to the area origin. Blocks touching
/// `skip` (an overlay drawn on top) are ignored.
fn nonuniform_block_pixels(image: &Capture, area: Area, block: usize, skip: Option<Area>) -> usize {
    let mut broken = 0;
    for top in (0..area.height).step_by(block) {
        for left in (0..area.width).step_by(block) {
            let cell = Area {
                x: area.x + left,
                y: area.y + top,
                width: block.min(area.width - left),
                height: block.min(area.height - top),
            };
            if skip.is_some_and(|skip| skip.intersects(&cell)) {
                continue;
            }
            let first = capture_pixel(image, cell.x, cell.y);
            broken += (cell.y..cell.y + cell.height)
                .flat_map(|y| (cell.x..cell.x + cell.width).map(move |x| (x, y)))
                .filter(|&(x, y)| capture_pixel(image, x, y) != first)
                .count();
        }
    }
    broken
}

/// Blocks whose colour is not the block average of the source image (edge
/// pixels duplicated for partial blocks), allowing one level of rounding.
/// `rows` limits the check to visible source rows.
fn block_mean_errors(
    image: &Capture,
    origin: (usize, usize),
    source: &[rgb::RGBA8],
    (width, height): (usize, usize),
    block: usize,
    rows: std::ops::Range<usize>,
) -> usize {
    let mut errors = 0;
    for top in (0..height).step_by(block) {
        for left in (0..width).step_by(block) {
            let mut sum = [0u32; 3];
            for y in top..top + block {
                for x in left..left + block {
                    let pixel = source[y.min(height - 1) * width + x.min(width - 1)];
                    sum[0] += u32::from(pixel.r);
                    sum[1] += u32::from(pixel.g);
                    sum[2] += u32::from(pixel.b);
                }
            }
            let count = (block * block) as f64;
            let mean = sum.map(|channel| f64::from(channel) / count);
            for y in top..(top + block).min(height) {
                if !rows.contains(&y) {
                    continue;
                }
                for x in left..(left + block).min(width) {
                    let pixel = capture_pixel(image, origin.0 + x, origin.1 + y);
                    let actual = [pixel.r, pixel.g, pixel.b].map(f64::from);
                    if actual
                        .iter()
                        .zip(mean)
                        .any(|(actual, expected)| (actual - expected).abs() > 1.0)
                    {
                        errors += 1;
                    }
                }
            }
        }
    }
    errors
}

/// Full-page capture matching the product's capture parameters.
async fn full_page_capture(page: &chromiumoxide::Page) -> Result<Capture> {
    use chromiumoxide::{
        cdp::browser_protocol::page::{CaptureScreenshotFormat, Viewport},
        page::ScreenshotParams,
    };
    let metrics = page.layout_metrics().await?;
    let png = page
        .screenshot(
            ScreenshotParams::builder()
                .format(CaptureScreenshotFormat::Png)
                .clip(Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: metrics.css_content_size.width,
                    height: metrics.css_content_size.height,
                    scale: 1.0,
                })
                .capture_beyond_viewport(true)
                .from_surface(true)
                .omit_background(false)
                .build(),
        )
        .await?;
    Ok(lodepng::decode32(png)?)
}

async fn content_size(page: &chromiumoxide::Page) -> Result<(f64, f64)> {
    let size = page.layout_metrics().await?.css_content_size;
    Ok((size.width, size.height))
}

/// Wait for images, then for video posters, which document.images omits.
async fn settle_simplification_page(
    browser: &chromiumoxide::Browser,
    page: &chromiumoxide::Page,
) -> Result<super::runtime::Runtime> {
    let runtime = super::runtime::Runtime::new(browser, page).await?;
    let settled =
        super::page_stability::wait_for_page_settle(&runtime, Duration::from_secs(5)).await?;
    anyhow::ensure!(settled.settled, "fixture page did not settle");
    super::runtime::evaluate_main_document(
        page,
        "Promise.all([...document.querySelectorAll('video[poster]')].map(video => new Promise(resolve => { \
           const image = new Image(); image.onload = image.onerror = resolve; image.src = video.poster; }))) \
         .then(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))))",
    )
    .await?;
    Ok(runtime)
}

async fn element_areas(
    page: &chromiumoxide::Page,
    ids: &[&str],
) -> Result<std::collections::BTreeMap<String, Area>> {
    let rects: std::collections::BTreeMap<String, [f64; 4]> =
        super::runtime::evaluate_main_document(
            page,
            format!(
                "Object.fromEntries({}.map(id => {{ const rect = document.getElementById(id).getBoundingClientRect(); \
                 return [id, [rect.left + scrollX, rect.top + scrollY, rect.width, rect.height]]; }}))",
                serde_json::to_string(ids)?
            ),
        )
        .await?
        .into_value()?;
    rects
        .into_iter()
        .map(|(id, [x, y, width, height])| {
            anyhow::ensure!(
                [x, y, width, height]
                    .iter()
                    .all(|value| value.fract() == 0.0 && *value >= 0.0),
                "{id} is not on whole pixels: {x},{y} {width}x{height}"
            );
            Ok((
                id,
                Area {
                    x: x as usize,
                    y: y as usize,
                    width: width as usize,
                    height: height as usize,
                },
            ))
        })
        .collect()
}

/// Count only simplification sheets, independently of caret suppression.
const SIMPLIFICATION_DOM_STATE: &str = "({ \
    hosts: document.querySelectorAll('svg[id^=\"regressify-simplify-host-\"]').length, \
    sheets: document.adoptedStyleSheets.filter(sheet => [...sheet.cssRules].some(\
        rule => rule.cssText.includes('regressify-simplify-filter-'))).length, \
    flags: document.querySelectorAll('[data-regressify-simplify]').length, \
    filters: [...document.querySelectorAll('img, video, svg image')].map(element => getComputedStyle(element).filter).filter(filter => filter !== 'none') })";

#[tokio::test]
#[ignore = "requires managed Chromium; run regressify install"]
async fn image_simplification_pixelates_only_unobscured_images_in_chromium() -> Result<()> {
    use super::{
        hooks::DocumentHooks,
        image_simplification::{ImageSimplifier, MarkCounts},
        page_stability::prepare_screenshot,
        runtime::evaluate_main_document,
    };
    use crate::{
        config::ResolvedConfig,
        types::{ImageSimplification, TestScenario},
    };
    use serde_json::{Value, json};

    const PIXELATED: [&str; 9] = [
        "plain",
        "svgimg",
        "video",
        "partial",
        "later-img",
        "earlier-z-img",
        "hero-img",
        "bg-under-img",
        "svgimage",
    ];
    // Promotion would paint these over grid text, an inline badge, an earlier
    // positioned badge, a generated badge, or later caption text.
    const GUARDED: [&str; 5] = [
        "grid-img",
        "negative-img",
        "earlier-img",
        "pseudo-img",
        "caption-over-img",
    ];
    const UNFLAGGED: [&str; 6] = [
        "small",
        "excluded",
        "zone",
        "filtered",
        "scaled",
        "svgscaled",
    ];
    let block = SIMPLIFICATION_BLOCK;
    let site = Site::new(simplification_page)?;
    let workspace = tempfile::tempdir()?;
    let pixelate = ResolvedConfig {
        image_simplification: ImageSimplification::Pixelate,
        image_simplification_block_size: block as u32,
        image_simplification_min_size: 64,
        image_simplification_exclude_selectors: vec![
            ".keep".into(),
            ".keep-zone".into(),
            "img[".into(),
        ],
        delay: Some(0.0),
        settle_timeout_ms: 2_000,
        ..Default::default()
    };
    let none = ResolvedConfig {
        image_simplification: ImageSimplification::None,
        ..pixelate.clone()
    };
    let simplifier = ImageSimplifier::from_config(&pixelate)?
        .ok_or_else(|| anyhow!("pixelate must build a simplifier"))?;
    let (mut browser, handler, directory) = launch_browser(
        "image-simplification",
        LaunchOptions {
            viewport: Some((800, 600)),
            ..Default::default()
        },
    )
    .await?;
    let result: Result<()> = async {
        let scenes = format!("{}/scenes", site.origin);
        let dom_state = |page: &chromiumoxide::Page| {
            let page = page.clone();
            async move {
                Ok::<Value, anyhow::Error>(
                    evaluate_main_document(&page, SIMPLIFICATION_DOM_STATE)
                        .await?
                        .into_value()?,
                )
            }
        };

        // Mode none performs no page work: same DOM and pixels as an untouched capture.
        let page = browser.new_page(scenes.as_str()).await?;
        let runtime = settle_simplification_page(&browser, &page).await?;
        let untouched = full_page_capture(&page).await?;
        let untouched_size = content_size(&page).await?;
        DocumentHooks::load(workspace.path(), &TestScenario::default(), &none)?
            .apply(&page)
            .await?;
        prepare_screenshot(&page, &runtime, &none, "image-simplification-none").await?;
        let state = dom_state(&page).await?;
        anyhow::ensure!(
            state == json!({"hosts": 0, "sheets": 0, "flags": 0, "filters": ["grayscale(1)"]}),
            "mode none changed the document: {state}"
        );
        let baseline = full_page_capture(&page).await?;
        anyhow::ensure!(
            (baseline.width, baseline.height) == (untouched.width, untouched.height)
                && baseline.buffer == untouched.buffer,
            "mode none changed captured pixels"
        );
        page.close().await?;

        let page = browser.new_page(scenes.as_str()).await?;
        let runtime = settle_simplification_page(&browser, &page).await?;
        let hooks = DocumentHooks::load(workspace.path(), &TestScenario::default(), &pixelate)?;
        hooks.apply(&page).await?;
        let state = dom_state(&page).await?;
        anyhow::ensure!(
            state["hosts"] == 1 && state["sheets"] == 1 && state["flags"] == 0,
            "document setup did not install exactly one filter host and sheet: {state}"
        );
        anyhow::ensure!(
            content_size(&page).await? == untouched_size,
            "the filter host changed page dimensions"
        );
        prepare_screenshot(&page, &runtime, &pixelate, "image-simplification").await?;
        let flags: std::collections::BTreeMap<String, Option<String>> = evaluate_main_document(
            &page,
            "Object.fromEntries([...document.querySelectorAll('img, video, svg image')]\
             .map(element => [element.id, element.getAttribute('data-regressify-simplify')]))",
        )
        .await?
        .into_value()?;
        let mut expected = std::collections::BTreeMap::new();
        for id in PIXELATED {
            expected.insert(id.to_owned(), Some("pixelate".to_owned()));
        }
        for id in GUARDED {
            expected.insert(id.to_owned(), Some("sharp".to_owned()));
        }
        for id in UNFLAGGED.into_iter().chain(["hidden"]) {
            expected.insert(id.to_owned(), None);
        }
        anyhow::ensure!(flags == expected, "unexpected image flags: {flags:?}");
        let first = full_page_capture(&page).await?;
        anyhow::ensure!(
            (first.width, first.height) == (baseline.width, baseline.height)
                && content_size(&page).await? == untouched_size,
            "pixelation changed page dimensions"
        );

        let ids: Vec<&str> = PIXELATED
            .iter()
            .chain(GUARDED.iter())
            .chain(UNFLAGGED.iter())
            .chain(["later-badge", "earlier-z-badge", "hero-clip"].iter())
            .copied()
            .collect();
        let areas = element_areas(&page, &ids).await?;
        let visible = |id: &str| {
            if id == "hero-img" {
                // Only the part inside the overflow clip is painted.
                Area {
                    height: areas["hero-clip"].height,
                    ..areas[id]
                }
            } else {
                areas[id]
            }
        };
        let overlays = [areas["later-badge"], areas["earlier-z-badge"]];
        for id in PIXELATED {
            let area = visible(id);
            let skip = overlays.iter().copied().find(|overlay| overlay.intersects(&area));
            let broken = nonuniform_block_pixels(&first, area, block, skip);
            anyhow::ensure!(broken == 0, "{id}: {broken} pixels break {block}px blocks");
            anyhow::ensure!(
                changed_pixels(&first, &baseline, area) > 0,
                "{id} was not pixelated"
            );
        }
        // Partial edge blocks are filled, never left transparent over the page.
        let partial = visible("partial");
        anyhow::ensure!(
            (partial.y..partial.y + partial.height)
                .flat_map(|y| (partial.x..partial.x + partial.width).map(move |x| (x, y)))
                .all(|(x, y)| capture_pixel(&first, x, y) != rgb::RGBA8::new(255, 255, 255, 255)),
            "partial edge blocks show the page background"
        );
        for id in GUARDED.iter().chain(UNFLAGGED.iter()) {
            let changed = changed_pixels(&first, &baseline, visible(id));
            anyhow::ensure!(changed == 0, "{id} should stay sharp; {changed} pixels changed");
        }
        for overlay in overlays {
            anyhow::ensure!(
                changed_pixels(&first, &baseline, overlay) == 0,
                "an overlay above a pixelated image changed"
            );
        }
        // Nothing outside pixelated images changes, including the hidden host.
        let pixelated_areas: Vec<Area> = PIXELATED.iter().map(|id| visible(id)).collect();
        let outside = (0..first.height)
            .flat_map(|y| (0..first.width).map(move |x| (x, y)))
            .filter(|&(x, y)| !pixelated_areas.iter().any(|area| area.contains(x, y)))
            .filter(|&(x, y)| capture_pixel(&first, x, y) != capture_pixel(&baseline, x, y))
            .count();
        anyhow::ensure!(outside == 0, "{outside} pixels changed outside pixelated images");

        // Restoring removes every flag and returns the exact original pixels.
        simplifier.restore(&page).await?;
        let state = dom_state(&page).await?;
        anyhow::ensure!(
            state["flags"] == 0 && state["filters"] == json!(["grayscale(1)"]),
            "flags or filters remained after restore: {state}"
        );
        anyhow::ensure!(
            full_page_capture(&page).await?.buffer == baseline.buffer,
            "restored page differs from the original"
        );

        // A single-page app removed the host and replaced adopted sheets.
        evaluate_main_document(
            &page,
            "document.querySelector('svg[id^=\"regressify-simplify-host-\"]').remove(); document.adoptedStyleSheets = [];",
        )
        .await?;
        anyhow::ensure!(dom_state(&page).await?["hosts"] == 0);
        prepare_screenshot(&page, &runtime, &pixelate, "image-simplification-spa").await?;
        let state = dom_state(&page).await?;
        anyhow::ensure!(
            state["hosts"] == 1 && state["sheets"] == 1,
            "the filter was not re-installed: {state}"
        );
        let second = full_page_capture(&page).await?;
        anyhow::ensure!(
            second.buffer == first.buffer,
            "repeated pixelation of the same page changed pixels"
        );
        simplifier.restore(&page).await?;
        let counts = simplifier.prepare(&page).await?;
        anyhow::ensure!(
            counts
                == MarkCounts {
                    simplified: 9,
                    small: 1,
                    excluded: 2,
                    filtered: 1,
                    transformed: 2,
                    overlapped: 5,
                    invalid_selectors: 1,
                },
            "unexpected counts: {counts:?}"
        );
        simplifier.restore(&page).await?;
        page.close().await?;

        // A fresh document produces identical pixels.
        let page = browser.new_page(scenes.as_str()).await?;
        let runtime = settle_simplification_page(&browser, &page).await?;
        hooks.apply(&page).await?;
        prepare_screenshot(&page, &runtime, &pixelate, "image-simplification-fresh").await?;
        anyhow::ensure!(
            full_page_capture(&page).await?.buffer == first.buffer,
            "a second run produced different pixels"
        );
        page.close().await?;

        // Strict style-src CSP: injected <style> elements are ignored, the
        // constructed sheet and CSSOM-styled host still work.
        let csp = ResolvedConfig {
            hide_selectors: vec!["#csp-hidden".into()],
            ..pixelate.clone()
        };
        for (path, id) in [("csp", "csp"), ("base", "based")] {
            let page = browser.new_page(format!("{}/{path}", site.origin)).await?;
            let runtime = settle_simplification_page(&browser, &page).await?;
            let original = full_page_capture(&page).await?;
            DocumentHooks::load(workspace.path(), &TestScenario::default(), &csp)?
                .apply(&page)
                .await?;
            prepare_screenshot(&page, &runtime, &csp, "image-simplification-csp").await?;
            let state: Value = evaluate_main_document(
                &page,
                format!(
                    "({{ hidden: getComputedStyle(document.getElementById('csp-hidden') || document.body).visibility, \
                       flag: document.getElementById({0}).getAttribute('data-regressify-simplify'), \
                       filter: getComputedStyle(document.getElementById({0})).filter }})",
                    serde_json::to_string(id)?
                ),
            )
            .await?
            .into_value()?;
            if path == "csp" {
                anyhow::ensure!(
                    state["hidden"] == "visible",
                    "the CSP fixture did not block injected styles: {state}"
                );
            }
            anyhow::ensure!(
                state["flag"] == "pixelate"
                    && state["filter"]
                        .as_str()
                        .is_some_and(|filter| filter.contains("regressify-simplify-filter-")),
                "{path}: image was not filtered: {state}"
            );
            let image = full_page_capture(&page).await?;
            let area = element_areas(&page, &[id]).await?[id];
            anyhow::ensure!(nonuniform_block_pixels(&image, area, block, None) == 0);
            anyhow::ensure!(changed_pixels(&image, &original, area) > 0, "{path}: not pixelated");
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
async fn image_simplification_keeps_misaligned_and_decorated_images_sharp_in_chromium() -> Result<()>
{
    use super::{
        hooks::DocumentHooks,
        image_simplification::{ImageSimplifier, MarkCounts},
        page_stability::prepare_screenshot,
        runtime::evaluate_main_document,
    };
    use crate::{
        config::ResolvedConfig,
        types::{ImageSimplification, TestScenario},
    };

    // A whole-pixel SVG translation, an even-sized quarter turn, and a flip of
    // an odd-sized image keep exact blocks.
    const PIXELATED: [&str; 3] = ["svg-whole", "even-turn", "odd-flip"];
    // Promotion would paint these over a translated generated badge, a
    // relatively offset generated badge, caption text-shadow, or an earlier
    // badge's drop-shadow.
    const GUARDED: [&str; 4] = ["shift-img", "nudge-img", "caption-img", "drop-img"];
    // Filtering would erase or seam the first three (non-origin SVG image,
    // fractional SVG translation, odd-sized quarter turn) and blend or clip
    // the decorations of the rest.
    const UNFLAGGED: [&str; 11] = [
        "svg-offset",
        "svg-fraction",
        "odd-turn",
        "shadowed",
        "bordered",
        "padded",
        "rounded",
        "outlined",
        "clipped",
        "masked",
        "rounded-video",
    ];
    let block = SIMPLIFICATION_BLOCK;
    let site = Site::new(simplification_page)?;
    let workspace = tempfile::tempdir()?;
    let pixelate = ResolvedConfig {
        image_simplification: ImageSimplification::Pixelate,
        image_simplification_block_size: block as u32,
        image_simplification_min_size: 64,
        delay: Some(0.0),
        settle_timeout_ms: 2_000,
        ..Default::default()
    };
    let simplifier = ImageSimplifier::from_config(&pixelate)?
        .ok_or_else(|| anyhow!("pixelate must build a simplifier"))?;
    let (mut browser, handler, directory) = launch_browser(
        "image-simplification-sharp",
        LaunchOptions {
            viewport: Some((800, 600)),
            ..Default::default()
        },
    )
    .await?;
    let result: Result<()> = async {
        let page = browser
            .new_page(format!("{}/sharp-cases", site.origin))
            .await?;
        let runtime = settle_simplification_page(&browser, &page).await?;
        let baseline = full_page_capture(&page).await?;
        DocumentHooks::load(workspace.path(), &TestScenario::default(), &pixelate)?
            .apply(&page)
            .await?;
        prepare_screenshot(&page, &runtime, &pixelate, "image-simplification-sharp").await?;
        let flags: std::collections::BTreeMap<String, Option<String>> = evaluate_main_document(
            &page,
            "Object.fromEntries([...document.querySelectorAll('img, video, svg image')]\
             .map(element => [element.id, element.getAttribute('data-regressify-simplify')]))",
        )
        .await?
        .into_value()?;
        let mut expected = std::collections::BTreeMap::new();
        for id in PIXELATED {
            expected.insert(id.to_owned(), Some("pixelate".to_owned()));
        }
        for id in GUARDED {
            expected.insert(id.to_owned(), Some("sharp".to_owned()));
        }
        for id in UNFLAGGED {
            expected.insert(id.to_owned(), None);
        }
        anyhow::ensure!(flags == expected, "unexpected image flags: {flags:?}");
        let first = full_page_capture(&page).await?;

        let cells: Vec<String> = PIXELATED
            .iter()
            .chain(GUARDED.iter())
            .chain(UNFLAGGED.iter())
            .map(|id| format!("c-{id}"))
            .collect();
        let ids: Vec<&str> = cells
            .iter()
            .map(String::as_str)
            .chain(PIXELATED.iter().copied())
            .collect();
        let areas = element_areas(&page, &ids).await?;
        for id in PIXELATED {
            let area = areas[id];
            // Chromium filters the flipped image in screen orientation, so even
            // the 97 px flip keeps blocks aligned to its on-screen left edge.
            let broken = nonuniform_block_pixels(&first, area, block, None);
            anyhow::ensure!(broken == 0, "{id}: {broken} pixels break {block}px blocks");
            anyhow::ensure!(
                changed_pixels(&first, &baseline, area) > 0,
                "{id} was not pixelated"
            );
        }
        // Sharp images, their decorations, and every overlay keep their exact
        // pixels: nothing is erased, blended, or painted over.
        for id in GUARDED.iter().chain(UNFLAGGED.iter()) {
            let changed = changed_pixels(&first, &baseline, areas[&format!("c-{id}")]);
            anyhow::ensure!(
                changed == 0,
                "{id} should stay sharp; {changed} pixels changed"
            );
        }
        let pixelated_areas: Vec<Area> = PIXELATED.iter().map(|id| areas[*id]).collect();
        let outside = (0..first.height)
            .flat_map(|y| (0..first.width).map(move |x| (x, y)))
            .filter(|&(x, y)| !pixelated_areas.iter().any(|area| area.contains(x, y)))
            .filter(|&(x, y)| capture_pixel(&first, x, y) != capture_pixel(&baseline, x, y))
            .count();
        anyhow::ensure!(
            outside == 0,
            "{outside} pixels changed outside pixelated images"
        );

        simplifier.restore(&page).await?;
        let counts = simplifier.prepare(&page).await?;
        anyhow::ensure!(
            counts
                == MarkCounts {
                    simplified: 3,
                    small: 0,
                    excluded: 0,
                    filtered: 8,
                    transformed: 3,
                    overlapped: 4,
                    invalid_selectors: 0,
                },
            "unexpected counts: {counts:?}"
        );
        simplifier.restore(&page).await?;
        page.close().await?;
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
async fn image_simplification_ref_and_test_cover_saves_finals_and_popups() -> Result<()> {
    use crate::{
        diagnostics::{
            journal::{ArchiveState, JournalReader},
            record::{DiagnosticEvent, Field, FieldValue, SafeValue, Stage},
        },
        test::capture,
        types::ScreenshotType,
    };
    use clap::Parser;
    use serde_json::{Value, json};

    if let Some(root) = std::env::var_os("REGRESSIFY_IMAGE_SIMPLIFICATION_FIXTURE") {
        let mode = std::env::var("REGRESSIFY_IMAGE_SIMPLIFICATION_MODE")?;
        let command = if mode == "reference" { "ref" } else { "test" };
        let arguments: Vec<std::ffi::OsString> = vec![
            "regressify".into(),
            "--root".into(),
            root,
            "--run-id".into(),
            mode.into(),
            "--async-capture-limit".into(),
            "3".into(),
            "--async-capture-ramp-ms".into(),
            "0".into(),
            command.into(),
            "--fetch-browser".into(),
            "false".into(),
        ];
        return crate::application::execute(crate::cli::Cli::try_parse_from(arguments)?).await;
    }
    let block = SIMPLIFICATION_BLOCK;
    let site = Site::new(simplification_page)?;
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    std::fs::create_dir_all(root.join("visual_tests"))?;
    std::fs::create_dir_all(root.join("common"))?;
    std::fs::write(
        root.join("common/_viewports.yaml"),
        "- label: desktop\n  width: 640\n  height: 480\n",
    )?;
    // The second exclusion matches nothing; its text must never reach a journal.
    let workspace_config = |block_size: u32| {
        format!(
            "postInteractionWait: 0\ndelay: 0\nimageSimplification: pixelate\n\
             imageSimplificationBlockSize: {block_size}\nimageSimplificationExcludeSelectors:\n  \
             - '.keep-zone'\n  - 'img[data-secret=\"exclusion-marker\"]'\n"
        )
    };
    std::fs::write(root.join("regressify.yaml"), workspace_config(8))?;
    let gallery = format!("{}/gallery", site.origin);
    let suite = json!({ "id": "pixelation", "scenarios": [
        { "id": "gallery", "url": gallery, "selectors": ["viewport", "#gallery"],
          "actions": [{ "save": "first" }, { "click": "#toggle" }, { "save": "second" }] },
        { "id": "popup", "url": gallery, "selectors": ["viewport"],
          "actions": [{ "click": "#open" }, { "switchTab": "new" }, { "wait": "#popup-image" },
                      { "save": "popup" }, { "closeTab": "current" }, { "save": "back" }] },
        { "id": "sharp", "url": gallery, "imageSimplification": "none", "selectors": ["viewport"] }
    ] });
    std::fs::write(
        root.join("visual_tests/pixelation.tests.json"),
        serde_json::to_vec_pretty(&suite)?,
    )?;
    // Returns the child's console output; a nonzero exit fails the fixture.
    let run = |mode: &str| -> Result<String> {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "test::browser_tests::image_simplification_ref_and_test_cover_saves_finals_and_popups",
                "--nocapture",
            ])
            .env("REGRESSIFY_IMAGE_SIMPLIFICATION_FIXTURE", root)
            .env("REGRESSIFY_IMAGE_SIMPLIFICATION_MODE", mode)
            .env_remove("REPLACEMENT_PROFILE")
            .env_remove("REGRESSIFY_DISABLE_DIAGNOSTIC_ARCHIVE")
            .env_remove("REGRESSIFY_DIAGNOSTIC_DISK_BUDGET_BYTES")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{mode}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    };
    run("reference")?;
    run("test")?;

    let output_dir = root.join(".regressify");
    let suite_dir = output_dir.join("pixelation");
    let report: Value = serde_json::from_slice(&std::fs::read(
        suite_dir.join("bitmaps_test/test/report.json"),
    )?)?;
    let tests = report["tests"].as_array().unwrap();
    assert_eq!(tests.len(), 8, "{report}");
    assert!(
        tests.iter().all(|test| test["status"] == "pass"),
        "two pixelated runs must compare equal: {report}"
    );
    let step = |name: &str| ScreenshotType::Step(name.into());
    let load = |id: &str, kind: &ScreenshotType| -> Result<(Capture, std::path::PathBuf)> {
        let key = capture::final_screenshot_order_key(id, Some("desktop"), kind);
        let reference = suite_dir
            .join("bitmaps_reference")
            .join(format!("{key}.png"));
        let test = suite_dir
            .join("bitmaps_test/test")
            .join(format!("{key}.png"));
        for path in [&reference, &test] {
            anyhow::ensure!(
                !capture::error_marker_path(path).exists(),
                "{key} failed to capture"
            );
        }
        let reference_image = lodepng::decode32(std::fs::read(&reference)?)?;
        let test_image = lodepng::decode32(std::fs::read(&test)?)?;
        anyhow::ensure!(
            (reference_image.width, reference_image.height)
                == (test_image.width, test_image.height),
            "{key}: reference and test sizes differ"
        );
        let differing: Vec<(usize, usize)> = (0..test_image.height)
            .flat_map(|y| (0..test_image.width).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                capture_pixel(&reference_image, x, y) != capture_pixel(&test_image, x, y)
            })
            .collect();
        anyhow::ensure!(
            differing.is_empty(),
            "{key}: {} reference and test pixels differ, x {:?}..{:?}, y {:?}..{:?}",
            differing.len(),
            differing.iter().map(|point| point.0).min(),
            differing.iter().map(|point| point.0).max(),
            differing.iter().map(|point| point.1).min(),
            differing.iter().map(|point| point.1).max()
        );
        Ok((test_image, test))
    };
    let hero = noise_pixels(31, 128, 128);
    let kept = noise_pixels(32, 96, 96);
    let photos = [33, 34, 35].map(|seed| noise_pixels(seed, 400, 300));
    let status = |image: &Capture| {
        let pixel = capture_pixel(image, 615, 65);
        (pixel.r, pixel.g, pixel.b)
    };
    // Full-page checkpoints at the top: every unobscured image is block-averaged,
    // the excluded image keeps its exact source pixels.
    for (name, expected_status) in [("first", (128, 128, 128)), ("second", (0, 160, 0))] {
        let (image, _) = load("gallery", &step(name))?;
        anyhow::ensure!(
            block_mean_errors(&image, (0, 40), &hero, (128, 128), block, 0..128) == 0,
            "{name}: hero is not block-averaged"
        );
        let kept_area = Area {
            x: 0,
            y: 168,
            width: 96,
            height: 96,
        };
        anyhow::ensure!(
            (0..96)
                .flat_map(|y| (0..96).map(move |x| (x, y)))
                .all(
                    |(x, y)| capture_pixel(&image, kept_area.x + x, kept_area.y + y)
                        == kept[y * 96 + x]
                ),
            "{name}: excluded image changed"
        );
        for (index, photo) in photos.iter().enumerate() {
            anyhow::ensure!(
                block_mean_errors(
                    &image,
                    (0, 320 + index * 300),
                    photo,
                    (400, 300),
                    block,
                    0..300
                ) == 0,
                "{name}: gallery image {index} is not block-averaged"
            );
        }
        // The click handler saw no flags and no filters after the first checkpoint.
        anyhow::ensure!(
            status(&image) == expected_status,
            "{name}: status {:?}",
            status(&image)
        );
    }
    let (viewport, _) = load("gallery", &ScreenshotType::Viewport)?;
    anyhow::ensure!(
        (viewport.width, viewport.height) == (640, 480)
            && block_mean_errors(&viewport, (0, 40), &hero, (128, 128), block, 0..128) == 0
            && block_mean_errors(&viewport, (0, 320), &photos[0], (400, 300), block, 0..160) == 0
            && status(&viewport) == (0, 160, 0),
        "viewport final is not pixelated"
    );
    // Centering #gallery scrolls the sticky header (z-index auto, earlier in the
    // document) over the first photo; the refreshed guard keeps that photo sharp
    // so the header stays on top, while the other photos stay pixelated.
    let (selected, _) = load("gallery", &ScreenshotType::Selector("#gallery".into()))?;
    anyhow::ensure!(
        (selected.width, selected.height) == (400, 900),
        "unexpected selector size {}x{}",
        selected.width,
        selected.height
    );
    let header_rows = 210..250;
    for y in 0..300 {
        for x in (0..400).step_by(7) {
            let pixel = capture_pixel(&selected, x, y);
            if header_rows.contains(&y) {
                anyhow::ensure!(
                    (pixel.r, pixel.g, pixel.b) == (200, 0, 120),
                    "sticky header hidden at {x},{y}: {pixel:?}"
                );
            } else {
                anyhow::ensure!(
                    pixel == photos[0][y * 400 + x],
                    "overlapped photo was pixelated at {x},{y}"
                );
            }
        }
    }
    for (index, photo) in photos.iter().enumerate().skip(1) {
        anyhow::ensure!(
            block_mean_errors(
                &selected,
                (0, index * 300),
                photo,
                (400, 300),
                block,
                0..300
            ) == 0,
            "selector capture photo {index} is not block-averaged"
        );
    }
    // Popups after switchTab, the original after closeTab, and its final.
    let (popup, _) = load("popup", &step("popup"))?;
    anyhow::ensure!(
        block_mean_errors(
            &popup,
            (0, 0),
            &noise_pixels(36, 160, 120),
            (160, 120),
            block,
            0..120
        ) == 0,
        "popup checkpoint is not pixelated"
    );
    for kind in [step("back"), ScreenshotType::Viewport] {
        let (image, _) = load("popup", &kind)?;
        anyhow::ensure!(
            block_mean_errors(&image, (0, 40), &hero, (128, 128), block, 0..128) == 0
                && status(&image) == (128, 128, 128),
            "{kind:?} after closeTab is not pixelated"
        );
    }
    // A scenario override of none captures exact source pixels.
    let (sharp, _) = load("sharp", &ScreenshotType::Viewport)?;
    for (origin, source, width, rows) in
        [((0, 40), &hero, 128, 128), ((0, 320), &photos[0], 400, 160)]
    {
        anyhow::ensure!(
            (0..rows)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .all(|(x, y)| capture_pixel(&sharp, origin.0 + x, origin.1 + y)
                    == source[y * width + x]),
            "mode none changed image pixels"
        );
    }

    // Diagnostics: counts only, never the configured selector text.
    let count_fields = [
        Field::SimplifiedImages,
        Field::SmallImages,
        Field::ExcludedImages,
        Field::FilteredImages,
        Field::TransformedImages,
        Field::OverlappedImages,
        Field::InvalidSelectors,
    ];
    let number =
        |record: &crate::diagnostics::record::DiagnosticRecordV1, field: Field| match record
            .fields
            .get(&field)
        {
            Some(FieldValue::Number(value)) => Some(*value),
            _ => None,
        };
    let mut journals_checked = 0;
    for (id, kind, expected_marks, expected_refreshes) in [
        (
            "gallery",
            ScreenshotType::Viewport,
            vec![vec![4, 0, 1, 0, 0, 0, 0]; 3],
            vec![(3, 1), (4, 0)],
        ),
        (
            "popup",
            ScreenshotType::Viewport,
            vec![
                vec![1, 0, 0, 0, 0, 0, 0],
                vec![4, 0, 1, 0, 0, 0, 0],
                vec![4, 0, 1, 0, 0, 0, 0],
            ],
            vec![],
        ),
        ("sharp", ScreenshotType::Viewport, vec![], vec![]),
    ] {
        let (_, path) = load(id, &kind)?;
        let log = capture::read_capture_log(&output_dir, &path)
            .ok_or_else(|| anyhow!("{id}: missing capture log"))?;
        anyhow::ensure!(log.state == ArchiveState::Complete, "{id}: incomplete log");
        let archive = log.archive.ok_or_else(|| anyhow!("{id}: no archive"))?;
        let reader = JournalReader::open(&output_dir, &archive.operation_id)?;
        let mut marks = Vec::new();
        let mut refreshes = Vec::new();
        let mut leaked = false;
        reader.visit(|record| {
            if record
                .execution
                .as_ref()
                .is_some_and(|execution| execution.scenario_id.as_str() != id)
            {
                return;
            }
            for value in record.fields.values() {
                if let FieldValue::Identity(identity) = value {
                    leaked |= identity.as_str().contains("exclusion-marker");
                }
            }
            if record.event_name != DiagnosticEvent::Decision
                || record.fields.get(&Field::Condition)
                    != Some(&FieldValue::Kind(SafeValue::Images))
                || !record.fields.contains_key(&Field::SimplifiedImages)
            {
                return;
            }
            // Only the condition and counts are recorded.
            leaked |= record
                .fields
                .keys()
                .any(|field| *field != Field::Condition && !count_fields.contains(field));
            if record.stage == Stage::ScreenshotSettling {
                marks.push(
                    count_fields
                        .iter()
                        .map(|field| number(&record, *field).unwrap_or(u64::MAX))
                        .collect::<Vec<_>>(),
                );
            } else {
                refreshes.push((
                    number(&record, Field::SimplifiedImages).unwrap_or(u64::MAX),
                    number(&record, Field::OverlappedImages).unwrap_or(u64::MAX),
                ));
            }
        })?;
        anyhow::ensure!(
            !leaked,
            "{id}: image simplification diagnostics leaked data"
        );
        anyhow::ensure!(marks == expected_marks, "{id}: marks {marks:?}");
        anyhow::ensure!(
            refreshes == expected_refreshes,
            "{id}: refreshes {refreshes:?}"
        );
        journals_checked += 1;
    }
    anyhow::ensure!(journals_checked == 3);

    // Every capture link records the effective setting, and `ref` promoted it
    // with each reference image. Equal settings raise no report warning.
    let pixelated = json!({
        "mode": "pixelate",
        "blockSize": block,
        "minSize": 64,
        "excludeSelectorsDigest": crate::test::image_simplification::exclude_selectors_digest(&[
            ".keep-zone".into(),
            "img[data-secret=\"exclusion-marker\"]".into(),
        ]),
    });
    let sharp_setting = json!({ "mode": "none" });
    let expected_setting = |name: &str| {
        if name.starts_with("sharp_") {
            &sharp_setting
        } else {
            &pixelated
        }
    };
    for test in tests {
        let name = test["pair"]["fileName"].as_str().unwrap();
        for path in [
            suite_dir.join("bitmaps_reference").join(name),
            suite_dir.join("bitmaps_test/test").join(name),
        ] {
            let setting = capture::read_capture_metadata(&output_dir, &path)
                .and_then(|metadata| metadata.image_simplification)
                .ok_or_else(|| anyhow!("{}: no recorded setting", path.display()))?;
            anyhow::ensure!(
                serde_json::to_value(&setting)? == *expected_setting(name),
                "{}: recorded {setting:?}",
                path.display()
            );
            let link = std::fs::read_to_string(path.with_extension("log.json"))?;
            anyhow::ensure!(
                !link.contains("exclusion-marker") && !link.contains("keep-zone"),
                "{}: selector text in link",
                path.display()
            );
        }
        anyhow::ensure!(
            test["pair"].get("imageSimplificationWarning").is_none(),
            "{name}: equal settings must not warn"
        );
    }

    // Changing a setting without capturing new references warns in the report
    // and on the console, without failing the comparison or the command.
    std::fs::write(
        root.join("regressify.yaml"),
        workspace_config(block as u32 / 2),
    )?;
    let console = run("changed")?;
    let changed: Value = serde_json::from_slice(&std::fs::read(
        suite_dir.join("bitmaps_test/changed/report.json"),
    )?)?;
    let changed_tests = changed["tests"].as_array().unwrap();
    anyhow::ensure!(changed_tests.len() == 8, "{changed}");
    for test in changed_tests {
        let name = test["pair"]["fileName"].as_str().unwrap();
        let warning = test["pair"].get("imageSimplificationWarning");
        if name.starts_with("sharp_") {
            anyhow::ensure!(warning.is_none(), "{name}: none on both sides warned");
            continue;
        }
        let warning = warning.ok_or_else(|| anyhow!("{name}: missing settings warning"))?;
        anyhow::ensure!(
            warning["reference"] == pixelated
                && warning["test"]["blockSize"] == block / 2
                && warning["test"]["excludeSelectorsDigest"] == pixelated["excludeSelectorsDigest"],
            "{name}: {warning}"
        );
        anyhow::ensure!(
            console.contains(&format!(
                "{name} → Reference and test captures used different image simplification settings"
            )),
            "{name}: no console warning in {console}"
        );
    }
    anyhow::ensure!(
        console.contains("7 comparison(s) used different image simplification settings"),
        "{console}"
    );
    anyhow::ensure!(
        !console.contains("exclusion-marker") && !changed.to_string().contains("exclusion-marker"),
        "selector text leaked into the console or report"
    );
    Ok(())
}
