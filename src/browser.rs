//! A headless Chromium driven over the DevTools protocol. The commands go
//! through inherited pipes: unlike a debugging port, no other local user can
//! reach them, and the browser exits if this process dies.
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::BufRead as _;
use std::io::BufReader;
use std::io::PipeReader;
use std::io::PipeWriter;
use std::io::Write as _;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use base64::Engine as _;
use serde_json::Value;
use serde_json::json;
use url::Url;

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(30);
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);
/// How far a page's clock runs before its capture, in virtual milliseconds.
const VIRTUAL_TIME_BUDGET: u32 = 5000;

const EXITED: &str = "the browser exited unexpectedly";

/// An HTML file to capture, and the viewport to capture it at.
pub struct Page<'a> {
    pub html: &'a Path,
    pub width: usize,
    pub height: usize,
}

pub struct Browser {
    child: Child,
    commands: Mutex<PipeWriter>,
    next_id: AtomicU64,
    routes: Arc<Mutex<Routes>>,
    // Dropped after `Drop::drop` has waited for the browser to release it.
    _profile: tempfile::TempDir,
}

/// Where the reader thread delivers each message.
#[derive(Default)]
struct Routes {
    closed: bool,
    replies: HashMap<u64, mpsc::Sender<Message>>,
    events: HashMap<String, mpsc::Sender<Message>>,
}

enum Message {
    Protocol(Value),
    BrowserExited,
}

impl Browser {
    pub fn launch(exe: &Path) -> Result<Self> {
        ensure!(exe.is_file(), "no such browser: {}", exe.display());
        let profile = tempfile::tempdir()?;
        let (browser_in, commands) = std::io::pipe()?;
        let (messages, browser_out) = std::io::pipe()?;
        let mut cmd = Command::new(exe);
        cmd.args([
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--disable-background-networking",
            "--force-device-scale-factor=1",
            "--hide-scrollbars",
            "--remote-debugging-pipe",
        ])
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .arg("about:blank")
        .stderr(Stdio::null());
        let child = spawn(cmd, browser_in, browser_out)
            .with_context(|| format!("failed to run {}", exe.display()))?;
        let routes = Arc::new(Mutex::new(Routes::default()));
        let reader_routes = Arc::clone(&routes);
        std::thread::spawn(move || deliver_messages(messages, &reader_routes));
        Ok(Self {
            child,
            commands: Mutex::new(commands),
            next_id: AtomicU64::new(1),
            routes,
            _profile: profile,
        })
    }

    /// Open a tab whose storage no other tab sees.
    pub fn open_tab(&self) -> Result<Tab<'_>> {
        let mut session = Session::new(self);
        let context = session.call("Target.createBrowserContext", json!({}))?;
        let target = session.call(
            "Target.createTarget",
            json!({
                "url": "about:blank",
                "browserContextId": string(&context, "browserContextId")?,
            }),
        )?;
        let attached = session.call(
            "Target.attachToTarget",
            json!({ "targetId": string(&target, "targetId")?, "flatten": true }),
        )?;
        session.attach(string(&attached, "sessionId")?);
        session.call("Inspector.enable", json!({}))?;
        session.call("Page.enable", json!({}))?;
        Ok(Tab(session))
    }

    fn send(&self, message: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(message)?;
        bytes.push(0);
        self.commands
            .lock()
            .unwrap()
            .write_all(&bytes)
            .context(EXITED)
    }
}

impl Drop for Browser {
    /// Wait for a clean exit, so that the profile can be deleted.
    fn drop(&mut self) {
        let _ = self.send(&json!({ "id": 0, "method": "Browser.close" }));
        let started = Instant::now();
        while started.elapsed() < EXIT_TIMEOUT {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Ok(Some(_)) => return,
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A tab that captures one page after another: opening one costs more than
/// most captures.
pub struct Tab<'a>(Session<'a>);

impl Tab<'_> {
    pub fn capture(&mut self, page: &Page) -> Result<Vec<u8>> {
        let url = Url::from_file_path(page.html)
            .map_err(|_| anyhow::anyhow!("invalid file path: {}", page.html.display()))?;
        self.0.restart_timeout();
        self.0.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": page.width,
                "height": page.height,
                "deviceScaleFactor": 1,
                "mobile": false,
            }),
        )?;
        // Hold the clock until the new page replaces the old one, which would
        // otherwise use up the budget.
        self.0.call(
            "Emulation.setVirtualTimePolicy",
            json!({ "policy": "pause" }),
        )?;
        self.0.seen_events.clear();
        let navigated = self
            .0
            .call("Page.navigate", json!({ "url": url.as_str() }))?;
        if let Some(error) = navigated["errorText"].as_str() {
            bail!("{error}");
        }
        self.0.call(
            "Emulation.setVirtualTimePolicy",
            json!({
                "policy": "pauseIfNetworkFetchesPending",
                "budget": VIRTUAL_TIME_BUDGET,
                "maxVirtualTimeTaskStarvationCount": 9999,
            }),
        )?;
        self.0.wait_for_event("Page.loadEventFired")?;
        self.0
            .wait_for_event("Emulation.virtualTimeBudgetExpired")?;
        let shot = self
            .0
            .call("Page.captureScreenshot", json!({ "format": "png" }))?;
        Ok(base64::engine::general_purpose::STANDARD.decode(string(&shot, "data")?)?)
    }

    /// Forget what the pages captured so far have stored.
    pub fn clear_storage(&mut self) -> Result<()> {
        self.0.restart_timeout();
        self.0.call(
            "Runtime.evaluate",
            json!({ "expression": "sessionStorage.clear(); window.name = ''" }),
        )?;
        self.0.call(
            "Storage.clearDataForOrigin",
            json!({ "origin": "file://", "storageTypes": "all" }),
        )?;
        Ok(())
    }
}

/// One exchange of calls and events, with a page once attached to it and
/// with the browser itself until then.
struct Session<'a> {
    browser: &'a Browser,
    id: Option<String>,
    sender: mpsc::Sender<Message>,
    messages: mpsc::Receiver<Message>,
    seen_events: HashSet<String>,
    deadline: Instant,
}

impl<'a> Session<'a> {
    fn new(browser: &'a Browser) -> Self {
        let (sender, messages) = mpsc::channel();
        Self {
            browser,
            id: None,
            sender,
            messages,
            seen_events: HashSet::new(),
            deadline: Instant::now() + CAPTURE_TIMEOUT,
        }
    }

    fn restart_timeout(&mut self) {
        self.deadline = Instant::now() + CAPTURE_TIMEOUT;
    }

    fn attach(&mut self, id: &str) {
        self.browser
            .routes
            .lock()
            .unwrap()
            .events
            .insert(id.to_string(), self.sender.clone());
        self.id = Some(id.to_string());
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send(method, params)?;
        loop {
            let mut message = self.next_message()?;
            if message["id"] == id {
                if let Some(error) = message.get("error") {
                    bail!("{method}: {error}");
                }
                return Ok(message["result"].take());
            }
            self.handle_event(&message)?;
        }
    }

    fn wait_for_event(&mut self, method: &str) -> Result<()> {
        while !self.seen_events.contains(method) {
            let message = self.next_message()?;
            self.handle_event(&message)?;
        }
        Ok(())
    }

    fn send(&self, method: &str, params: Value) -> Result<u64> {
        let id = self.browser.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut routes = self.browser.routes.lock().unwrap();
            ensure!(!routes.closed, EXITED);
            routes.replies.insert(id, self.sender.clone());
        }
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = &self.id {
            message["sessionId"] = json!(session);
        }
        self.browser.send(&message)?;
        Ok(id)
    }

    fn next_message(&self) -> Result<Value> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        match self.messages.recv_timeout(left) {
            Ok(Message::Protocol(message)) => Ok(message),
            Ok(Message::BrowserExited) => bail!(EXITED),
            Err(_) => bail!("timed out after {}s", CAPTURE_TIMEOUT.as_secs()),
        }
    }

    fn handle_event(&mut self, message: &Value) -> Result<()> {
        match message["method"].as_str() {
            Some("Inspector.targetCrashed") => bail!("the page crashed"),
            // An open dialog would block the page until the timeout.
            Some("Page.javascriptDialogOpening") => {
                self.send("Page.handleJavaScriptDialog", json!({ "accept": false }))?;
            }
            Some(method) => {
                self.seen_events.insert(method.to_string());
            }
            None => {}
        }
        Ok(())
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            self.browser.routes.lock().unwrap().events.remove(id);
        }
    }
}

/// Pass on messages until the browser closes its end of the pipe.
fn deliver_messages(pipe: PipeReader, routes: &Mutex<Routes>) {
    let mut pipe = BufReader::new(pipe);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        if !matches!(pipe.read_until(0, &mut bytes), Ok(1..)) || bytes.pop() != Some(0) {
            break;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&bytes) else {
            break;
        };
        let mut routes = routes.lock().unwrap();
        let recipient = match message["id"].as_u64() {
            Some(id) => routes.replies.remove(&id),
            None => message["sessionId"]
                .as_str()
                .and_then(|id| routes.events.get(id).cloned()),
        };
        if let Some(recipient) = recipient {
            let _ = recipient.send(Message::Protocol(message));
        }
    }
    let mut routes = routes.lock().unwrap();
    routes.closed = true;
    let replies = std::mem::take(&mut routes.replies);
    let events = std::mem::take(&mut routes.events);
    for recipient in replies.into_values().chain(events.into_values()) {
        let _ = recipient.send(Message::BrowserExited);
    }
}

fn string<'v>(reply: &'v Value, key: &str) -> Result<&'v str> {
    reply[key]
        .as_str()
        .with_context(|| format!("the browser's reply has no `{key}`"))
}

/// Chromium takes the pipes as inheritable handles named on its command line.
#[cfg(windows)]
fn spawn(mut cmd: Command, commands: PipeReader, messages: PipeWriter) -> Result<Child> {
    use std::os::windows::io::AsRawHandle as _;
    use std::os::windows::process::CommandExt as _;
    use windows_sys::Win32::Foundation::HANDLE_FLAG_INHERIT;
    use windows_sys::Win32::Foundation::SetHandleInformation;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let handles = [commands.as_raw_handle(), messages.as_raw_handle()];
    for handle in handles {
        // SAFETY: `commands` and `messages` keep both handles open.
        let ok = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        ensure!(ok != 0, std::io::Error::last_os_error());
    }
    let [read, write] = handles.map(|handle| handle as usize);
    Ok(cmd
        .arg(format!("--remote-debugging-io-pipes={read},{write}"))
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?)
}

/// Chromium takes the pipes as descriptors 3 and 4, which the shell can set
/// up from stdin and stdout before it becomes the browser.
#[cfg(unix)]
fn spawn(cmd: Command, commands: PipeReader, messages: PipeWriter) -> Result<Child> {
    Ok(Command::new("/bin/sh")
        .args(["-c", r#"exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null"#])
        .arg(cmd.get_program())
        .args(cmd.get_args())
        .stdin(commands)
        .stdout(messages)
        .stderr(Stdio::null())
        .spawn()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_exit_reaches_waiting_sessions_and_later_calls() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let (sender, messages) = mpsc::channel();
        let routes = Mutex::new(Routes::default());
        {
            let mut routes = routes.lock().unwrap();
            routes.replies.insert(1, sender.clone());
            routes.replies.insert(2, sender.clone());
            routes.events.insert("page".into(), sender);
        }
        writer
            .write_all(
                b"{\"id\":1,\"sessionId\":\"page\"}\0{\"method\":\"m\",\"sessionId\":\"page\"}\0{\"method\":\"other\"}\0{\"id\":",
            )
            .unwrap();
        drop(writer);
        deliver_messages(reader, &routes);

        let Ok(Message::Protocol(reply)) = messages.recv() else {
            panic!()
        };
        assert_eq!(reply["id"], 1);
        let Ok(Message::Protocol(event)) = messages.recv() else {
            panic!()
        };
        assert_eq!(event["method"], "m");
        // One for the unanswered call, one for the attached page.
        for _ in 0..2 {
            assert!(matches!(messages.recv(), Ok(Message::BrowserExited)));
        }
        assert!(messages.recv().is_err());
        assert!(routes.lock().unwrap().closed);
    }
}
