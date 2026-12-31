use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::Notify;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const SCREEN_ROWS: usize = 32;
const SCREEN_COLS: usize = 150;

struct VteScreen {
    rows: usize,
    cols: usize,
    cells: Vec<Vec<char>>,
    cursor_r: usize,
    cursor_c: usize,
    saved_cursor: (usize, usize),
    main_cells: Option<(Vec<Vec<char>>, usize, usize)>,
}

impl VteScreen {
    fn new(rows: usize, cols: usize) -> Self {
        Self {
            rows,
            cols,
            cells: vec![vec![' '; cols]; rows],
            cursor_r: 0,
            cursor_c: 0,
            saved_cursor: (0, 0),
            main_cells: None,
        }
    }

    fn clear_all(&mut self) {
        for row in &mut self.cells {
            row.fill(' ');
        }
    }

    fn text(&self) -> String {
        self.cells
            .iter()
            .map(|row| row.iter().collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn footer_text(&self) -> String {
        let start = self.rows.saturating_sub(4);
        self.cells[start..]
            .iter()
            .map(|row| row.iter().collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn clamp_cursor(&mut self) {
        self.cursor_r = self.cursor_r.min(self.rows.saturating_sub(1));
        self.cursor_c = self.cursor_c.min(self.cols.saturating_sub(1));
    }

    fn scroll_up(&mut self, n: usize) {
        let count = n.min(self.rows);
        self.cells.drain(0..count);
        for _ in 0..count {
            self.cells.push(vec![' '; self.cols]);
        }
    }

    fn param_or(params: &vte::Params, idx: usize, default: usize) -> usize {
        params
            .iter()
            .nth(idx)
            .and_then(|slice| slice.first().copied())
            .map(usize::from)
            .filter(|&v| v > 0)
            .unwrap_or(default)
    }

    fn param_raw_or(params: &vte::Params, idx: usize, default: usize) -> usize {
        params
            .iter()
            .nth(idx)
            .and_then(|slice| slice.first().copied())
            .map(usize::from)
            .unwrap_or(default)
    }
}

impl vte::Perform for VteScreen {
    fn print(&mut self, c: char) {
        if self.cursor_c >= self.cols {
            self.cursor_c = 0;
            if self.cursor_r + 1 < self.rows {
                self.cursor_r += 1;
            } else {
                self.scroll_up(1);
            }
        }
        if let Some(cell) = self
            .cells
            .get_mut(self.cursor_r)
            .and_then(|row| row.get_mut(self.cursor_c))
        {
            *cell = c;
        }
        self.cursor_c = (self.cursor_c + 1).min(self.cols);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' => self.cursor_c = 0,
            b'\n' => {
                if self.cursor_r + 1 < self.rows {
                    self.cursor_r += 1;
                } else {
                    self.scroll_up(1);
                }
            }
            0x08 => self.cursor_c = self.cursor_c.saturating_sub(1),
            b'\t' => {
                let next = ((self.cursor_c / 8) + 1) * 8;
                self.cursor_c = next.min(self.cols.saturating_sub(1));
            }
            _ => {}
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        _ignore: bool,
        action: char,
    ) {
        if intermediates == b"?" {
            let mode = Self::param_raw_or(params, 0, 0);
            match (mode, action) {
                (1049 | 1047 | 47, 'h') => {
                    if self.main_cells.is_none() {
                        self.main_cells = Some((self.cells.clone(), self.cursor_r, self.cursor_c));
                    }
                    self.clear_all();
                    self.cursor_r = 0;
                    self.cursor_c = 0;
                }
                (1049 | 1047 | 47, 'l') => {
                    if let Some((cells, r, c)) = self.main_cells.take() {
                        self.cells = cells;
                        self.cursor_r = r;
                        self.cursor_c = c;
                        self.clamp_cursor();
                    }
                }
                _ => {}
            }
            return;
        }

        match action {
            'H' | 'f' => {
                let row = Self::param_or(params, 0, 1).saturating_sub(1);
                let col = Self::param_or(params, 1, 1).saturating_sub(1);
                self.cursor_r = row.min(self.rows.saturating_sub(1));
                self.cursor_c = col.min(self.cols.saturating_sub(1));
            }
            'A' => {
                let n = Self::param_or(params, 0, 1);
                self.cursor_r = self.cursor_r.saturating_sub(n);
            }
            'B' => {
                let n = Self::param_or(params, 0, 1);
                self.cursor_r = (self.cursor_r + n).min(self.rows.saturating_sub(1));
            }
            'C' => {
                let n = Self::param_or(params, 0, 1);
                self.cursor_c = (self.cursor_c + n).min(self.cols.saturating_sub(1));
            }
            'D' => {
                let n = Self::param_or(params, 0, 1);
                self.cursor_c = self.cursor_c.saturating_sub(n);
            }
            'G' => {
                let col = Self::param_or(params, 0, 1).saturating_sub(1);
                self.cursor_c = col.min(self.cols.saturating_sub(1));
            }
            'd' => {
                let row = Self::param_or(params, 0, 1).saturating_sub(1);
                self.cursor_r = row.min(self.rows.saturating_sub(1));
            }
            'J' => {
                let mode = Self::param_raw_or(params, 0, 0);
                match mode {
                    0 => {
                        let r = self.cursor_r.min(self.rows.saturating_sub(1));
                        let c = self.cursor_c.min(self.cols);
                        self.cells[r][c..].fill(' ');
                        for row in &mut self.cells[r + 1..] {
                            row.fill(' ');
                        }
                    }
                    1 => {
                        let r = self.cursor_r.min(self.rows.saturating_sub(1));
                        for row in &mut self.cells[..r] {
                            row.fill(' ');
                        }
                        let end = (self.cursor_c + 1).min(self.cols);
                        self.cells[r][..end].fill(' ');
                    }
                    2 | 3 => self.clear_all(),
                    _ => {}
                }
            }
            'K' => {
                let mode = Self::param_raw_or(params, 0, 0);
                let r = self.cursor_r.min(self.rows.saturating_sub(1));
                let c = self.cursor_c.min(self.cols);
                match mode {
                    0 => self.cells[r][c..].fill(' '),
                    1 => {
                        let end = (c + 1).min(self.cols);
                        self.cells[r][..end].fill(' ');
                    }
                    2 => self.cells[r].fill(' '),
                    _ => {}
                }
            }
            'P' => {
                let n = Self::param_or(params, 0, 1);
                let r = self.cursor_r.min(self.rows.saturating_sub(1));
                let c = self.cursor_c.min(self.cols);
                if c < self.cols {
                    let delete_len = n.min(self.cols - c);
                    self.cells[r].drain(c..c + delete_len);
                    self.cells[r].resize(self.cols, ' ');
                }
            }
            '@' => {
                let n = Self::param_or(params, 0, 1);
                let r = self.cursor_r.min(self.rows.saturating_sub(1));
                let c = self.cursor_c.min(self.cols);
                for _ in 0..n.min(self.cols.saturating_sub(c)) {
                    self.cells[r].insert(c, ' ');
                    self.cells[r].pop();
                }
            }
            'X' => {
                let n = Self::param_or(params, 0, 1);
                let r = self.cursor_r.min(self.rows.saturating_sub(1));
                let c = self.cursor_c.min(self.cols);
                let end = (c + n).min(self.cols);
                self.cells[r][c..end].fill(' ');
            }
            'S' => self.scroll_up(Self::param_or(params, 0, 1)),
            's' => self.saved_cursor = (self.cursor_r, self.cursor_c),
            'u' => {
                self.cursor_r = self.saved_cursor.0;
                self.cursor_c = self.saved_cursor.1;
                self.clamp_cursor();
            }
            _ => {}
        }
    }
}

struct CapturedScreenState {
    raw_tail: Vec<u8>,
    screen: VteScreen,
    frames: Vec<String>,
    footers: Vec<String>,
}

struct PtySession {
    master_write: std::fs::File,
    child: Child,
    state: Arc<Mutex<CapturedScreenState>>,
    reader_done: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl PtySession {
    fn spawn(home_dir: &Path, cwd: &Path) -> Self {
        Self::spawn_with_args(home_dir, cwd, &[])
    }

    fn spawn_with_args(home_dir: &Path, cwd: &Path, args: &[&str]) -> Self {
        Self::spawn_with_stderr(home_dir, cwd, args, None)
    }

    fn spawn_with_stderr(
        home_dir: &Path,
        cwd: &Path,
        args: &[&str],
        stderr: Option<Stdio>,
    ) -> Self {
        Self::spawn_configured(home_dir, cwd, args, stderr, |_| {})
    }

    fn spawn_configured(
        home_dir: &Path,
        cwd: &Path,
        args: &[&str],
        stderr: Option<Stdio>,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: SCREEN_ROWS as libc::c_ushort,
            ws_col: SCREEN_COLS as libc::c_ushort,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: Valid stack pointers for master_fd, slave_fd, and winsize; null termios uses defaults.
        // libc::openpty takes *const winsize on Linux and *mut winsize on macOS.
        #[allow(clippy::unnecessary_mut_passed)]
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
        // SAFETY: master_fd and slave_fd were returned by a successful openpty call.
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        // SAFETY: slave_fd is distinct from master_fd and returned by openpty.
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
        // SAFETY: master is an open file descriptor owned by this process.
        unsafe {
            assert_ne!(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                -1,
                "fcntl FD_CLOEXEC failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let slave_raw = slave.as_raw_fd();
        let stderr_to_pty = stderr.is_none();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tandrio"));
        cmd.args(args)
            .current_dir(cwd)
            .env("HOME", home_dir)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env_remove("NO_COLOR")
            .env_remove("TANDRIO_HOME")
            .env_remove("RUST_LOG")
            .env_remove("TANDRIO_MODEL")
            .env_remove("OPENAI_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr.unwrap_or_else(Stdio::null));

        configure(&mut cmd);
        // SAFETY: pre_exec runs between fork and exec; only async-signal-safe POSIX/BSD calls are made with valid slave_raw.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(slave_raw, 0) < 0
                    || libc::dup2(slave_raw, 1) < 0
                    || (stderr_to_pty && libc::dup2(slave_raw, 2) < 0)
                {
                    return Err(std::io::Error::last_os_error());
                }
                if slave_raw > 2 {
                    let _ = libc::close(slave_raw);
                }
                Ok(())
            });
        }

        let child = cmd.spawn().expect("spawn tandrio binary in pty");
        drop(slave);

        let master_read_fd = {
            // SAFETY: master is a valid open file descriptor.
            let dup_fd = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            assert_ne!(dup_fd, -1, "dup master failed");
            // SAFETY: dup_fd was just created via F_DUPFD_CLOEXEC.
            unsafe { std::fs::File::from_raw_fd(dup_fd) }
        };
        let master_write = std::fs::File::from(master);

        let state = Arc::new(Mutex::new(CapturedScreenState {
            raw_tail: Vec::new(),
            screen: VteScreen::new(SCREEN_ROWS, SCREEN_COLS),
            frames: Vec::new(),
            footers: Vec::new(),
        }));
        let reader_done = Arc::new(AtomicBool::new(false));
        let reader_state = Arc::clone(&state);
        let done_flag = Arc::clone(&reader_done);

        let reader = std::thread::spawn(move || {
            let mut file = master_read_fd;
            let mut parser = vte::Parser::new();
            let mut buf = [0u8; 4096];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut guard = reader_state.lock().expect("screen lock");
                        guard.raw_tail.extend_from_slice(&buf[..n]);
                        let excess = guard.raw_tail.len().saturating_sub(8192);
                        guard.raw_tail.drain(..excess);
                        for &byte in &buf[..n] {
                            parser.advance(&mut guard.screen, &[byte]);
                        }
                        let frame = guard.screen.text();
                        let footer = guard.screen.footer_text();
                        if guard.frames.last() != Some(&frame) {
                            guard.frames.push(frame);
                        }
                        if guard.footers.last() != Some(&footer) {
                            guard.footers.push(footer);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            done_flag.store(true, Ordering::SeqCst);
        });

        Self {
            master_write,
            child,
            state,
            reader_done,
            reader: Some(reader),
        }
    }

    fn send_bytes(&mut self, bytes: &[u8]) {
        self.master_write
            .write_all(bytes)
            .expect("write pty master");
        self.master_write.flush().expect("flush pty master");
    }

    fn send_line(&mut self, line: &str) {
        self.send_bytes(line.as_bytes());
        self.send_bytes(b"\r");
    }

    fn screen_text(&self) -> String {
        self.state.lock().expect("screen lock").screen.text()
    }

    fn footer_text(&self) -> String {
        self.state.lock().expect("screen lock").screen.footer_text()
    }

    fn frame_count(&self) -> usize {
        self.state.lock().expect("screen lock").frames.len()
    }

    fn frames_since(&self, index: usize) -> Vec<String> {
        let guard = self.state.lock().expect("screen lock");
        guard.frames[index.min(guard.frames.len())..].to_vec()
    }

    async fn wait_for_screen<F: FnMut(&str, &str) -> bool>(
        &self,
        timeout_dur: Duration,
        label: &str,
        mut pred: F,
    ) {
        let deadline = Instant::now() + timeout_dur;
        loop {
            let (text, footer) = {
                let guard = self.state.lock().expect("screen lock");
                (guard.screen.text(), guard.screen.footer_text())
            };
            if pred(&text, &footer) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for PTY screen condition ({label}).\n--- FOOTER ---\n{footer}\n--- SCREEN ---\n{text}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    async fn exit_output(mut self) -> String {
        self.send_line("/exit");
        let state = self.state.clone();
        assert!(self.wait_exit(Duration::from_secs(10)).await.success());
        let guard = state.lock().unwrap();
        String::from_utf8_lossy(&guard.raw_tail).into_owned()
    }

    async fn wait_exit(mut self, timeout_dur: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout_dur;
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait child") {
                if let Some(handle) = self.reader.take() {
                    let _ = handle.join();
                }
                return status;
            }
            if Instant::now() >= deadline {
                let text = self.screen_text();
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("tandrio PTY child did not exit within {timeout_dur:?}.\n--- SCREEN ---\n{text}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if !self.reader_done.load(Ordering::SeqCst) {
            if let Some(handle) = self.reader.take() {
                drop(handle);
            }
        } else if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
struct RecordedChatRequest {
    model: String,
    messages_text: String,
    is_compaction: bool,
}

#[derive(Default)]
struct ChatResponderState {
    requests: Mutex<Vec<RecordedChatRequest>>,
    prompt_replies: Mutex<Vec<(String, String)>>,
    compaction_delay: Mutex<Option<Duration>>,
    fail_compaction: AtomicBool,
    compaction_notify: Notify,
    compaction_count: AtomicUsize,
}

struct ChatResponder {
    state: Arc<ChatResponderState>,
}

fn chat_sse_with_usage(text: &str, prompt_tokens: u64, completion_tokens: u64) -> String {
    let chunk = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": { "content": text },
            "finish_reason": serde_json::Value::Null,
        }]
    });
    let done = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop",
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
        }
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}

fn valid_summary(tag: &str) -> String {
    let body = format!("{tag} {}", sampler::scripted::summary_body(560));
    format!(
        "<analysis>Chronological summary.</analysis>\n\
         <summary>\n\
         1. Primary Request and Intent: {body}\n\
         2. Files and Code: None\n\
         3. Errors and Fixes: None\n\
         4. All User Messages: first turn, second turn\n\
         5. Current Work and Next Step: Continue on active model\n\
         </summary>"
    )
}

impl Respond for ChatResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let json: serde_json::Value =
            serde_json::from_slice(&request.body).expect("valid chat request json");
        let model = json
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let messages_text = json
            .get("messages")
            .map(ToString::to_string)
            .unwrap_or_default();
        let body_str = String::from_utf8_lossy(&request.body);
        let is_compaction = json["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .is_some_and(|last| {
                last["role"] == "user" && last["content"].to_string().contains("<summary_request>")
            });
        let is_title_gen = body_str.contains("Generate a concise title");

        self.state
            .requests
            .lock()
            .expect("requests")
            .push(RecordedChatRequest {
                model,
                messages_text: messages_text.clone(),
                is_compaction,
            });

        if is_compaction {
            self.state.compaction_count.fetch_add(1, Ordering::SeqCst);
            self.state.compaction_notify.notify_one();
            if self.state.fail_compaction.load(Ordering::SeqCst) {
                return ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": {
                        "message": "This model's maximum context length is 8192 tokens. Please reduce the messages.",
                        "type": "invalid_request_error",
                        "code": "context_length_exceeded"
                    }
                }));
            }
            let body_text = valid_summary("COMPACT-SUMMARY-MARKER");
            let mut resp = ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(chat_sse_with_usage(&body_text, 1200, 180));
            if let Some(delay) = *self.state.compaction_delay.lock().expect("delay") {
                resp = resp.set_delay(delay);
            }
            return resp;
        }

        if is_title_gen {
            return ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(chat_sse_with_usage("Session Title", 40, 10));
        }

        let reply = {
            let mappings = self.state.prompt_replies.lock().expect("prompt_replies");
            mappings
                .iter()
                .filter_map(|(needle, reply)| {
                    messages_text
                        .rfind(needle.as_str())
                        .map(|pos| (pos, reply.clone()))
                })
                .max_by_key(|(pos, _)| *pos)
                .map(|(_, reply)| reply)
                .unwrap_or_else(|| "Default assistant reply".to_string())
        };
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(chat_sse_with_usage(&reply, 2400, 400))
    }
}

fn write_pty_config(
    home_dir: &Path,
    cwd: &Path,
    server_uri: &str,
    small_window: u64,
    small_max_out: u32,
) {
    // Start at the model footer with a recorded choice for this temporary
    // workspace. Model switching does not require granting workspace trust.
    let work_root = cwd.canonicalize().expect("canonical PTY workspace");
    let config_dir = home_dir.join(".tandrio");
    fs::create_dir_all(&config_dir).expect("create .tandrio dir");
    let config_toml = format!(
        r#"
provider = "openai"
model = "big-model"

[workspace]
restricted_roots = [{work_root:?}]

[[providers]]
id = "openai"
api = "chat_completions"
base_url = "{server_uri}/v1"
api_key = "test-key"

[[providers.models]]
id = "big-model"
context_window = 100000
max_completion_tokens = 1024

[[providers.models]]
id = "small-model"
context_window = {small_window}
max_completion_tokens = {small_max_out}

[[providers.models]]
id = "unknown-model"
model_discovery = false
"#
    );
    fs::write(config_dir.join("config.toml"), config_toml).expect("write config.toml");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_model_picker_preserves_literal_ids_when_setting_small() {
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    let dir = home.path().join(".tandrio");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("config.toml");
    fs::write(&path, format!(r#"
api = "chat_completions"
base_url = "http://127.0.0.1:1/v1"
auth = "none"
model_discovery = false
model = "big-model"
context_window = 100000
max_completion_tokens = 1024
models = [{{id="big-model"}}, {{id="none"}}, {{id="default/foo"}}, {{id="test model"}}, {{id="foo"}}]
[small_model]
provider = "default"
model = "foo"
[workspace]
restricted_roots = [{:?}]
"#, cwd.path())).unwrap();
    let mut pty = PtySession::spawn(home.path(), cwd.path());
    let timeout = Duration::from_secs(10);
    pty.wait_for_screen(timeout, "ready", |_, f| f.contains("big-model"))
        .await;
    pty.send_line("/model");
    pty.wait_for_screen(timeout, "picker", |s, _| s.contains("Space set small"))
        .await;
    for id in ["none", "default/foo", "test model"] {
        pty.send_bytes(b"\x1b[B");
        pty.wait_for_screen(timeout, "selected id", |s, _| {
            s.lines().any(|row| row.contains('›') && row.contains(id))
                && s.contains("Space set small")
        })
        .await;
        pty.send_bytes(b" ");
        pty.wait_for_screen(timeout, "picker refresh", |s, _| {
            s.contains("Space clear small")
                || s.contains("small model cleared")
                || s.contains("invalid usage")
        })
        .await;
        let config = fs::read_to_string(&path)
            .unwrap()
            .parse::<toml::Table>()
            .unwrap();
        assert_eq!(
            config
                .get("small_model")
                .and_then(|t| t.get("model"))
                .and_then(|v| v.as_str()),
            Some(id)
        );
    }
    pty.send_bytes(b" ");
    pty.wait_for_screen(timeout, "clear small", |s, _| {
        s.contains("Space set small") && !s.contains("[small]")
    })
    .await;
    assert!(!fs::read_to_string(path).unwrap().contains("[small_model]"));
    pty.send_bytes(b"\r");
    pty.wait_for_screen(timeout, "literal main model", |s, footer| {
        !s.contains("Space set small") && footer.contains("test model")
    })
    .await;
    pty.exit_output().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_model_picker_rejects_missing_provider_instead_of_retargeting() {
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    let dir = home.path().join(".tandrio");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("config.toml");
    let kept = format!(
        r#"
provider = "a"
model = "big-model"
[workspace]
restricted_roots = [{:?}]
[small_model]
provider = "a"
model = "backup"
[[providers]]
id = "a"
api = "chat_completions"
base_url = "http://127.0.0.1:1/v1"
auth = "none"
model_discovery = false
models = [{{id="big-model"}}, {{id="b/foo"}}, {{id="backup"}}]
"#,
        cwd.path()
    );
    let removed = r#"
[[providers]]
id = "b"
api = "chat_completions"
base_url = "http://127.0.0.1:1/v1"
auth = "none"
model_discovery = false
models = [{id="foo"}]
"#;
    fs::write(&path, format!("{kept}{removed}")).unwrap();
    let mut pty = PtySession::spawn(home.path(), cwd.path());
    let timeout = Duration::from_secs(10);
    pty.wait_for_screen(timeout, "ready", |_, f| f.contains("big-model"))
        .await;
    pty.send_line("/model");
    pty.wait_for_screen(timeout, "picker", |s, _| s.contains("Space set small"))
        .await;
    pty.send_bytes(b"\x1b[B\x1b[B\x1b[B");
    pty.wait_for_screen(timeout, "b/foo on provider b", |s, _| {
        s.lines()
            .any(|r| r.contains('›') && r.contains("foo") && r.contains("[b]"))
    })
    .await;
    fs::write(&path, &kept).unwrap();
    pty.send_bytes(b" ");
    pty.wait_for_screen(timeout, "refresh", |s, _| {
        s.contains("unknown model") || s.contains("small model:")
    })
    .await;
    assert_eq!(fs::read_to_string(&path).unwrap(), kept);
    assert!(pty.screen_text().contains("unknown model"));
    pty.send_bytes(b"\x1b");
    pty.wait_for_screen(timeout, "closed", |s, _| !s.contains("Type to search"))
        .await;
    pty.exit_output().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_sigterm_at_raw_mode_entry_restores_the_terminal() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    write_pty_config(home.path(), cwd.path(), "http://127.0.0.1:1", 8192, 1024);
    let pty = PtySession::spawn(home.path(), cwd.path());
    let state = pty.state.clone();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut attrs = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: the PTY is open and tcgetattr initializes attrs on success.
        let flags = unsafe {
            assert_eq!(
                libc::tcgetattr(pty.master_write.as_raw_fd(), attrs.as_mut_ptr()),
                0
            );
            attrs.assume_init().c_lflag
        };
        if flags & libc::ICANON == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "terminal never entered raw mode");
        std::thread::sleep(Duration::from_micros(100));
    }
    // SAFETY: the process is our own unreaped child.
    assert_eq!(
        unsafe { libc::kill(pty.child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let status = pty.wait_exit(Duration::from_secs(8)).await;
    assert_eq!(status.code(), Some(128 + libc::SIGTERM));
    let captured = state.lock().unwrap();
    assert!(
        String::from_utf8_lossy(&captured.raw_tail).contains("\x1b[?1049l"),
        "terminal did not leave the alternate screen"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_eof_stops_blocking_worktree_git_before_runtime_drop() {
    use std::os::unix::fs::PermissionsExt;
    let home = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-qm",
            "init",
        ],
    ] {
        assert!(Command::new("git")
            .current_dir(repo.path())
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    write_pty_config(home.path(), repo.path(), "http://127.0.0.1:1", 8192, 1024);
    let config = home.path().join(".tandrio/config.toml");
    fs::write(
        &config,
        fs::read_to_string(&config)
            .unwrap()
            .replace("restricted_roots", "trusted_roots"),
    )
    .unwrap();
    let wrapper = home.path().join("git");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
case "$*" in
  *"status --porcelain --ignored"*)
    echo $$ > "$HOME/cleanup-pid"
    sleep 8
    exit 1 ;;
esac
PATH="$ORIGINAL_PATH" exec git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let mut pty =
        PtySession::spawn_configured(home.path(), repo.path(), &["--worktree"], None, |cmd| {
            let original = std::env::var_os("PATH").unwrap();
            let path = std::env::join_paths(
                std::iter::once(home.path().to_owned()).chain(std::env::split_paths(&original)),
            )
            .unwrap();
            cmd.env("ORIGINAL_PATH", original).env("PATH", path);
        });
    pty.wait_for_screen(Duration::from_secs(12), "worktree ready", |_, footer| {
        footer.contains("big-model")
    })
    .await;
    pty.send_bytes(b"\x04");
    let start = Instant::now();
    let status = pty.wait_exit(Duration::from_secs(4)).await;
    assert!(status.success());
    assert!(start.elapsed() < Duration::from_secs(4));
    let pid: i32 = fs::read_to_string(home.path().join("cleanup-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: signal 0 only checks whether the fixture process is still present.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_and_print_deliver_the_terminal_answer_once() {
    let server = MockServer::start().await;
    let replies = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |_: &Request| {
            let (delta, answer) = match replies.fetch_add(1, Ordering::SeqCst) {
                0 => ("", "TERMINAL-ONLY"),
                1 => ("START-", "START-AND-END"),
                2 => ("EARLIER-PROGRESS", "NEW-ANSWER"),
                _ => ("", "PRINT-EXACTLY-ONCE"),
            };
            let mut body = String::new();
            if !delta.is_empty() {
                let chunk = serde_json::json!({
                    "type": "response.output_text.delta", "delta": delta, "output_index": 0,
                });
                body.push_str(&format!("data: {chunk}\n\n"));
            }
            let done = serde_json::json!({
                "type":"response.completed",
                "response":{"status":"completed","output":[{
                    "type":"message","role":"assistant","phase":"final_answer",
                    "content":[{"type":"output_text","text":answer}]
                }]}
            });
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!("{body}data: {done}\n\n"))
        })
        .expect(4)
        .mount(&server)
        .await;
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    write_pty_config(home.path(), cwd.path(), &server.uri(), 8192, 1024);
    let config = home.path().join(".tandrio/config.toml");
    let responses = fs::read_to_string(&config)
        .unwrap()
        .replace("chat_completions", "responses");
    fs::write(config, responses).unwrap();
    let mut pty = PtySession::spawn(home.path(), cwd.path());
    pty.wait_for_screen(Duration::from_secs(10), "model footer", |_, footer| {
        footer.contains("big-model")
    })
    .await;
    for (prompt, answer) in [
        ("no deltas", "TERMINAL-ONLY"),
        ("prefix only", "START-AND-END"),
        ("progress first", "NEW-ANSWER"),
    ] {
        pty.send_line(prompt);
        pty.wait_for_screen(Duration::from_secs(10), answer, |text, _| {
            text.split_once(answer)
                .is_some_and(|(_, rest)| rest.contains("Worked "))
        })
        .await;
        let screen = pty.screen_text();
        assert_eq!(screen.matches(answer).count(), 1, "{screen}");
        assert!(!screen.contains("START-START-"), "{screen}");
        assert!(!screen.contains("EARLIER-PROGRESSNEW-ANSWER"), "{screen}");
    }
    pty.exit_output().await;
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_tandrio"))
            .args(["--print", "only once"])
            .current_dir(cwd.path())
            .env("HOME", home.path())
            .env_remove("TANDRIO_HOME")
            .env_remove("TANDRIO_MODEL")
            .env_remove("OPENAI_API_KEY")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "PRINT-EXACTLY-ONCE"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_failed_request_offers_edit_without_resending() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": {"message": "private provider detail"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    write_pty_config(home.path(), cwd.path(), &server.uri(), 8192, 1024);
    let mut pty = PtySession::spawn(home.path(), cwd.path());
    let timeout = Duration::from_secs(10);
    pty.wait_for_screen(timeout, "ready", |_, footer| footer.contains("? help"))
        .await;
    pty.send_line("inspect local setup");
    pty.wait_for_screen(timeout, "request recovery", |text, footer| {
        text.contains("HTTP 400")
            && footer.contains("↑ edit")
            && footer.contains("/model")
            && footer.contains("/status")
    })
    .await;
    assert!(!pty.screen_text().contains("private provider detail"));
    pty.send_bytes(b"\x1b[A");
    pty.wait_for_screen(timeout, "editable prompt", |text, footer| {
        text.matches("inspect local setup").count() == 2 && footer.contains("Enter send")
    })
    .await;
    pty.send_bytes(b"\x15"); // Clear the recalled draft without submitting it.
    pty.exit_output().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_approval_numbers_follow_workspace_trust_and_return_to_the_composer() {
    // The terminal reader drains pending input under the previous prompt ID
    // after a card appears or disappears. Probe focus with harmless keys and
    // wait for visible feedback before sending a decision or exit command.
    async fn probe_focus(pty: &mut PtySession, keys: &[u8], marker: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pty.screen_text().contains(marker) {
            assert!(
                Instant::now() < deadline,
                "missing {marker}: {}",
                pty.screen_text()
            );
            pty.send_bytes(keys);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    let server = MockServer::start().await;
    let call = serde_json::json!({
        "id": "chatcmpl-probe",
        "choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": 0, "id": "call-probe", "type": "function",
            "function": {"name": "bash", "arguments": r#"{"command":"printf approval-probe"}"#}
        }]}, "finish_reason": null}]
    });
    let done = serde_json::json!({
        "id": "chatcmpl-probe",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
    });
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!("data: {call}\n\ndata: {done}\n\ndata: [DONE]\n\n")),
        )
        .expect(2)
        .mount(&server)
        .await;

    let timeout = Duration::from_secs(10);
    for (trusted, deny) in [(false, "2"), (true, "3")] {
        let home = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        write_pty_config(home.path(), cwd.path(), &server.uri(), 8192, 1024);
        if trusted {
            let config = home.path().join(".tandrio/config.toml");
            let contents = fs::read_to_string(&config).unwrap();
            fs::write(
                config,
                contents.replace("restricted_roots", "trusted_roots"),
            )
            .unwrap();
        }
        let mut pty = PtySession::spawn_configured(home.path(), cwd.path(), &[], None, |cmd| {
            // A developer's provider and permission overrides must not affect this probe.
            for (key, _) in std::env::vars_os() {
                if key.to_string_lossy().starts_with("TANDRIO_") {
                    cmd.env_remove(key);
                }
            }
        });
        pty.wait_for_screen(timeout, "ready", |_, footer| footer.contains("? help"))
            .await;
        pty.send_line("check the terminal");
        let guide = if trusted {
            "4. Deny and guide"
        } else {
            "3. Deny and guide"
        };
        pty.wait_for_screen(timeout, "approval and shortcuts", |text, footer| {
            text.contains("printf approval-probe")
                && text
                    .lines()
                    .any(|line| line.contains(guide) && line.contains("[c]"))
                && footer.contains("↑↓ select · Enter confirm · Esc deny")
        })
        .await;
        let screen = pty.screen_text();
        let rows: Vec<_> = screen
            .lines()
            .filter_map(|line| {
                let row = line.trim().trim_matches('│').trim();
                let action = row
                    .strip_prefix("(●) ")
                    .or_else(|| row.strip_prefix("(○) "))?;
                let (label, key) = action.rsplit_once(' ')?;
                Some((label.trim_end(), key))
            })
            .collect();
        let mut expected = vec![("1. Allow once", "[y]")];
        if trusted {
            expected.push(("2. Allow for this session", "[a]"));
            expected.push(("3. Deny", "[n]"));
        } else {
            expected.push(("2. Deny", "[n]"));
        }
        expected.push((guide, "[c]"));
        assert_eq!(rows, expected, "{screen}");
        probe_focus(&mut pty, b"\x1b[B", &format!("(●) {guide}")).await;
        pty.send_bytes(deny.as_bytes());
        pty.wait_for_screen(timeout, "denied and ready", |text, footer| {
            text.contains("User rejected")
                && !text.contains("Allow once")
                && footer.contains("? help")
        })
        .await;
        probe_focus(&mut pty, b"x", "Enter send").await;
        pty.send_bytes(b"\x15"); // Ctrl+U clears the probe draft.
        pty.exit_output().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_interactive_model_switch_compacts_cancels_and_completes() {
    let server = MockServer::start().await;
    let responder_state = Arc::new(ChatResponderState::default());
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ChatResponder {
            state: Arc::clone(&responder_state),
        })
        .mount(&server)
        .await;

    let big_turn_one = format!("{} REPLY-ONE-MARKER", "RAW-FIRST-TURN-PAYLOAD ".repeat(800));
    let big_turn_two = "RAW-SECOND-TURN-PAYLOAD REPLY-TWO-MARKER".to_string();
    *responder_state.prompt_replies.lock().unwrap() = vec![
        ("turn one question".into(), big_turn_one),
        ("turn two question".into(), big_turn_two),
        (
            "queued mid switch".into(),
            "REPLY-QUEUED-AFTER-SWITCH".into(),
        ),
        ("follow up after switch".into(), "REPLY-FOLLOW-UP".into()),
    ];

    let home = TempDir::new().expect("home tempdir");
    let cwd = TempDir::new().expect("cwd tempdir");
    write_pty_config(home.path(), cwd.path(), &server.uri(), 8192, 1024);

    let mut pty = PtySession::spawn(home.path(), cwd.path());
    pty.wait_for_screen(Duration::from_secs(10), "initial footer", |_, footer| {
        footer.contains("big-model")
    })
    .await;

    pty.send_line("turn one question");
    pty.wait_for_screen(Duration::from_secs(10), "turn 1 reply", |text, _| {
        text.split("REPLY-ONE-MARKER")
            .nth(1)
            .is_some_and(|tail| tail.contains("Worked "))
    })
    .await;

    pty.send_line("turn two question");
    pty.wait_for_screen(Duration::from_secs(10), "turn 2 reply", |text, _| {
        text.split("REPLY-TWO-MARKER")
            .nth(1)
            .is_some_and(|tail| tail.contains("Worked "))
    })
    .await;

    // Direct route confirmation does not compact or post any chat request.
    let requests_before_switch = responder_state.requests.lock().unwrap().len();
    pty.send_line("/model small-model");
    pty.wait_for_screen(
        Duration::from_secs(10),
        "confirmed small-model route",
        |text, footer| footer.contains("small-model") && text.contains("model: small-model"),
    )
    .await;
    assert_eq!(
        responder_state.requests.lock().unwrap().len(),
        requests_before_switch,
        "model route switch must not submit a summary POST"
    );

    // The next turn on the smaller target may compact the existing history, and
    // all sampling and retry traffic must use the confirmed target model.
    *responder_state.compaction_delay.lock().unwrap() = Some(Duration::from_millis(450));
    pty.send_line("queued mid switch");
    pty.wait_for_screen(
        Duration::from_secs(15),
        "small-model footer + queued reply",
        |text, footer| footer.contains("small-model") && text.contains("REPLY-QUEUED-AFTER-SWITCH"),
    )
    .await;

    // Submit a post-switch follow-up prompt and verify wire traffic + compacted history.
    pty.send_line("follow up after switch");
    pty.wait_for_screen(
        Duration::from_secs(10),
        "follow up reply",
        |text, footer| footer.contains("small-model") && text.contains("REPLY-FOLLOW-UP"),
    )
    .await;

    let requests = responder_state.requests.lock().unwrap().clone();
    let follow_up_req = requests
        .iter()
        .rfind(|r| !r.is_compaction && r.messages_text.contains("follow up after switch"))
        .expect("recorded follow-up request");
    assert_eq!(follow_up_req.model, "small-model");
    assert!(
        follow_up_req
            .messages_text
            .contains("COMPACT-SUMMARY-MARKER"),
        "post-switch request must include compacted summary"
    );
    assert!(
        !follow_up_req
            .messages_text
            .contains("RAW-FIRST-TURN-PAYLOAD"),
        "compacted request must drop raw pre-compaction turns"
    );

    pty.send_line("/exit");
    let status = pty.wait_exit(Duration::from_secs(8)).await;
    assert!(status.success(), "expected clean exit status, got {status}");
    let mut rows = Vec::new();
    for file in fs::read_dir(home.path().join(".tandrio/logs")).unwrap() {
        let text = fs::read_to_string(file.unwrap().path()).unwrap();
        for private in [
            "RAW-FIRST-TURN-PAYLOAD",
            "COMPACT-SUMMARY-MARKER",
            "turn one question",
            "test-key",
        ] {
            assert!(!text.contains(private));
        }
        rows.extend(
            text.lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()),
        );
    }
    assert!(!rows.iter().any(|r| r["event"] == "prefix_drift"));
    let event = |name: &str| {
        rows.iter()
            .find(|r| r["event"] == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    assert_eq!(event("model_switched")["model_changed"], true);
    let compact = event("compaction_request");
    assert!(compact["compaction_id"].is_string());
    assert_eq!(
        compact["compaction_id"],
        event("compaction_completed")["compaction_id"]
    );
    assert!(rows.iter().any(|r| r["event"] == "request_completed"
        && r["request_kind"] == "compaction"
        && r["request_id"] == compact["request_id"]
        && r["session_id"] == compact["session_id"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_unknown_window_and_error_notices() {
    // Unknown windows are accepted directly without the old preflight UI or summary POST.
    {
        let server = MockServer::start().await;
        let responder_state = Arc::new(ChatResponderState::default());
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ChatResponder {
                state: Arc::clone(&responder_state),
            })
            .mount(&server)
            .await;

        let home = TempDir::new().expect("home");
        let cwd = TempDir::new().expect("cwd");
        write_pty_config(home.path(), cwd.path(), &server.uri(), 8192, 1024);

        let mut pty = PtySession::spawn(home.path(), cwd.path());
        pty.wait_for_screen(Duration::from_secs(10), "initial footer", |_, footer| {
            footer.contains("big-model")
        })
        .await;

        let before_unknown = pty.frame_count();
        pty.send_line("/model unknown-model");
        pty.wait_for_screen(
            Duration::from_secs(10),
            "confirmed route",
            |text, footer| {
                footer.contains("unknown-model") && text.contains("model: unknown-model")
            },
        )
        .await;
        for frame in pty.frames_since(before_unknown) {
            for old in [
                "Preparing context for",
                "Target context window unknown",
                "Compacting",
            ] {
                assert!(!frame.contains(old), "{frame}");
            }
        }
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method != "POST"));

        pty.send_line("/exit");
        let status = pty.wait_exit(Duration::from_secs(8)).await;
        assert!(status.success(), "Part A clean exit: {status}");
    }

    // Part B: A direct route switch is confirmed without a compaction preflight.
    {
        let server = MockServer::start().await;
        let responder_state = Arc::new(ChatResponderState::default());
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ChatResponder {
                state: Arc::clone(&responder_state),
            })
            .mount(&server)
            .await;

        *responder_state.prompt_replies.lock().unwrap() = vec![
            (
                "first large turn".into(),
                format!("{} TURN1", "PAYLOAD1 ".repeat(800)),
            ),
            ("second large turn".into(), "PAYLOAD2 TURN2".into()),
        ];

        let home = TempDir::new().expect("home");
        let cwd = TempDir::new().expect("cwd");
        write_pty_config(home.path(), cwd.path(), &server.uri(), 8192, 1024);

        let mut pty = PtySession::spawn(home.path(), cwd.path());
        pty.wait_for_screen(Duration::from_secs(10), "initial footer", |_, footer| {
            footer.contains("big-model")
        })
        .await;

        pty.send_line("first large turn");
        pty.wait_for_screen(Duration::from_secs(10), "turn 1 done", |text, _| {
            text.split("TURN1")
                .nth(1)
                .is_some_and(|tail| tail.contains("Worked "))
        })
        .await;
        pty.send_line("second large turn");
        pty.wait_for_screen(Duration::from_secs(10), "turn 2 done", |text, _| {
            text.split("TURN2")
                .nth(1)
                .is_some_and(|tail| tail.contains("Worked "))
        })
        .await;
        let requests_before_switch = responder_state.requests.lock().unwrap().len();

        pty.send_line("/model small-model");
        pty.wait_for_screen(
            Duration::from_secs(12),
            "confirmed direct route",
            |text, footer| footer.contains("small-model") && text.contains("model: small-model"),
        )
        .await;
        assert!(
            pty.footer_text().contains("small-model"),
            "footer must update after direct route confirmation:\n{}",
            pty.footer_text()
        );
        assert_eq!(
            responder_state.requests.lock().unwrap().len(),
            requests_before_switch,
            "direct route switch must not submit a compaction request"
        );

        pty.send_line("/exit");
        let status = pty.wait_exit(Duration::from_secs(8)).await;
        assert!(status.success(), "Part B clean exit: {status}");
    }

    // Part C: Persistence failure during compaction/commit keeps the old route
    // and surfaces the direct-route error.
    {
        let server = MockServer::start().await;
        let responder_state = Arc::new(ChatResponderState::default());
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ChatResponder {
                state: Arc::clone(&responder_state),
            })
            .mount(&server)
            .await;

        *responder_state.prompt_replies.lock().unwrap() = vec![
            (
                "turn one".into(),
                format!("{} P1", "HISTORY-ONE ".repeat(800)),
            ),
            ("turn two".into(), "HISTORY-TWO P2".into()),
        ];

        let home = TempDir::new().expect("home");
        let cwd = TempDir::new().expect("cwd");
        write_pty_config(home.path(), cwd.path(), &server.uri(), 8192, 1024);

        let mut pty = PtySession::spawn(home.path(), cwd.path());
        pty.wait_for_screen(Duration::from_secs(10), "initial footer", |_, footer| {
            footer.contains("big-model")
        })
        .await;

        pty.send_line("turn one");
        pty.wait_for_screen(Duration::from_secs(10), "turn 1 done", |text, _| {
            text.split("P1")
                .nth(1)
                .is_some_and(|tail| tail.contains("Worked "))
        })
        .await;
        pty.send_line("turn two");
        pty.wait_for_screen(Duration::from_secs(10), "turn 2 done", |text, _| {
            text.split("P2")
                .nth(1)
                .is_some_and(|tail| tail.contains("Worked "))
        })
        .await;

        let requests_before_switch = responder_state.requests.lock().unwrap().len();
        pty.send_line("/model small-model");
        pty.wait_for_screen(
            Duration::from_secs(10),
            "confirmed target route",
            |text, footer| footer.contains("small-model") && text.contains("model: small-model"),
        )
        .await;
        assert!(
            pty.footer_text().contains("small-model"),
            "footer must remain on the confirmed target route:\n{}",
            pty.footer_text()
        );
        assert_eq!(
            responder_state.requests.lock().unwrap().len(),
            requests_before_switch,
            "route confirmation must not add a summary POST"
        );

        responder_state
            .fail_compaction
            .store(true, Ordering::SeqCst);
        let compacts_before_failure = responder_state.compaction_count.load(Ordering::SeqCst);
        pty.send_line("turn three");
        tokio::time::timeout(Duration::from_secs(10), async {
            while responder_state.compaction_count.load(Ordering::SeqCst) == compacts_before_failure
            {
                responder_state.compaction_notify.notified().await;
            }
        })
        .await
        .expect("target-model compaction request started");
        assert!(
            pty.footer_text().contains("small-model"),
            "compaction failure must not roll the confirmed target route back:\n{}",
            pty.footer_text()
        );

        pty.send_line("/exit");
        let status = pty.wait_exit(Duration::from_secs(8)).await;
        assert!(status.success(), "Part C clean exit: {status}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_exit_resume_command_restores_the_session_and_skips_empty_sessions() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ChatResponder {
            state: Arc::default(),
        })
        .mount(&server)
        .await;
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    write_pty_config(home.path(), cwd.path(), &server.uri(), 8192, 1024);
    let timeout = Duration::from_secs(12);
    let empty = PtySession::spawn(home.path(), cwd.path());
    empty
        .wait_for_screen(timeout, "empty session", |_, footer| {
            footer.contains("big-model")
        })
        .await;
    assert!(!empty
        .exit_output()
        .await
        .contains("Resume this session with:"));

    let stderr = home.path().join("stderr.log");
    let mut pty = PtySession::spawn_with_stderr(
        home.path(),
        cwd.path(),
        &[],
        Some(fs::File::create(&stderr).unwrap().into()),
    );
    pty.wait_for_screen(timeout, "ready", |_, footer| footer.contains("big-model"))
        .await;
    pty.send_line("Keep this turn");
    pty.wait_for_screen(timeout, "reply", |text, _| {
        text.contains("Default assistant reply")
    })
    .await;
    let output = pty.exit_output().await;
    let diagnostics = fs::read_to_string(stderr).unwrap();
    assert!(!diagnostics.contains("Resume this session with:"));
    assert!(!diagnostics.contains("tandrio_trace"));
    assert!(!output.contains("tandrio_trace"));
    assert!(!diagnostics.contains("tandrio::prompt_cache"));
    assert!(!output.contains("tandrio::prompt_cache"));
    assert!(fs::read_dir(home.path().join(".tandrio/logs"))
        .unwrap()
        .any(|file| {
            let text = fs::read_to_string(file.unwrap().path()).unwrap();
            assert!(!text.contains("Keep this turn"));
            assert!(!text.contains("Default assistant reply"));
            text.lines().any(|line| {
                let row: serde_json::Value = serde_json::from_str(line).unwrap();
                row["target"] == "tandrio::prompt_cache" && row["event"] == "request_policy"
            })
        }));
    let (_, restored) = output
        .rsplit_once("\x1b[?1049l")
        .expect("left alternate screen");
    let prefix = "\x1b[2mResume this session with: ";
    assert_eq!(
        output.matches("Resume this session with:").count(),
        1,
        "{restored:?}"
    );
    let command = restored
        .split_once(prefix)
        .unwrap()
        .1
        .split_once("\x1b[0m")
        .unwrap()
        .0;
    let sessions = chat::sessions_dir(home.path(), cwd.path()).unwrap();
    let paths = chat::list_session_paths(&sessions).unwrap();
    assert_eq!(paths.len(), 1);
    let id = chat::session_file_id(&paths[0]).unwrap();
    assert_eq!(command, format!("tandrio --resume {id}"));
    let args: Vec<_> = command.split_whitespace().skip(1).collect();
    let resumed = PtySession::spawn_with_args(home.path(), cwd.path(), &args);
    resumed
        .wait_for_screen(timeout, "restored conversation", |text, _| {
            text.contains("Keep this turn") && text.contains("Default assistant reply")
        })
        .await;
    assert!(resumed.exit_output().await.contains(command));

    let mut switched = PtySession::spawn_with_args(home.path(), cwd.path(), &args);
    switched
        .wait_for_screen(timeout, "before /new", |text, _| {
            text.contains("Keep this turn")
        })
        .await;
    switched.send_line("/new --no-worktree");
    switched
        .wait_for_screen(timeout, "new session", |text, footer| {
            !text.contains("Keep this turn")
                && !text.contains("Default assistant reply")
                && footer.contains("big-model")
        })
        .await;
    switched.send_line("Different session");
    switched
        .wait_for_screen(timeout, "new reply", |text, _| {
            text.contains("Different session") && text.contains("Default assistant reply")
        })
        .await;
    let output = switched.exit_output().await;
    let new_path = chat::list_session_paths(&sessions)
        .unwrap()
        .into_iter()
        .find(|p| p != &paths[0])
        .unwrap();
    let new_id = chat::session_file_id(&new_path).unwrap();
    assert!(output.contains(&format!("{prefix}tandrio --resume {new_id}")));
    assert!(!output.contains(command));

    // Keep the JSONL intact but make the rewind sidecar unreadable by the loader.
    let broken = PtySession::spawn_with_args(home.path(), cwd.path(), &args);
    broken
        .wait_for_screen(timeout, "before sidecar failure", |text, _| {
            text.contains("Keep this turn")
        })
        .await;
    let points = chat::rewind::rewind_points_path(&paths[0]);
    if points.exists() {
        fs::rename(&points, home.path().join("saved-points")).unwrap();
    }
    fs::create_dir(&points).unwrap();
    assert!(!broken
        .exit_output()
        .await
        .contains("Resume this session with:"));
    assert!(points.is_dir());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_skill_startup_warnings_are_display_only_and_do_not_repeat_on_resume() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ChatResponder {
            state: Arc::new(ChatResponderState::default()),
        })
        .mount(&server)
        .await;
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    write_pty_config(home.path(), cwd.path(), &server.uri(), 8192, 1024);
    let ignored = cwd.path().join(".agents/skills/ignored");
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(home.path().join(".tandrio/config.toml"))
            .unwrap(),
        "\n[skills]\ndisabled = [\"disabled\"]\nignore = [{ignored:?}]"
    )
    .unwrap();
    for (dir, body) in [
        (".tandrio/skills/broken", "---\nname: [invalid\n---\nBroken"),
        (".tandrio/skills/review", "Review files."),
        (".agents/skills/shadow", "---\nname: review\n---\nShadow"),
        (".agents/skills/valid", "Normal skill."),
        (
            ".agents/skills/disabled",
            "---\nname: disabled\nwrong_key: true\n---\nDisabled skill.",
        ),
        (
            ".agents/skills/ignored",
            "---\nname: [invalid\n---\nIgnored skill.",
        ),
    ] {
        let path = cwd.path().join(dir);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("SKILL.md"), body).unwrap();
    }
    let timeout = Duration::from_secs(12);
    let mut pty = PtySession::spawn(home.path(), cwd.path());
    pty.wait_for_screen(timeout, "skill warnings", |text, _| {
        text.contains("Fix the YAML") && text.contains("Rename one skill")
    })
    .await;
    let screen = pty.screen_text();
    assert_eq!(screen.matches("⚠ Skill").count(), 2, "{screen}");
    for marker in [
        "broken/SKILL.md",
        "invalid YAML",
        "shadow/SKILL.md",
        "review/SKILL.md",
    ] {
        assert!(screen.contains(marker), "{screen}");
    }
    assert!(!screen.contains("valid/SKILL.md"));
    assert!(!screen.contains("disabled/SKILL.md"));
    assert!(!screen.contains("ignored/SKILL.md"));
    pty.send_line("Check startup diagnostics");
    pty.wait_for_screen(timeout, "first response", |text, _| {
        text.contains("Default assistant reply")
    })
    .await;
    pty.send_line("/exit");
    assert!(pty.wait_exit(timeout).await.success());
    let requests = server.received_requests().await.unwrap();
    assert!(requests
        .iter()
        .any(|r| String::from_utf8_lossy(&r.body).contains("Check startup diagnostics")));
    let sessions = chat::sessions_dir(home.path(), cwd.path()).unwrap();
    let paths = chat::list_session_paths(&sessions).unwrap();
    assert_eq!(paths.len(), 1);
    let disk = fs::read_to_string(&paths[0]).unwrap();
    for req in requests {
        let body = String::from_utf8_lossy(&req.body);
        for marker in [
            "Fix the YAML",
            "Rename one skill",
            "broken/SKILL.md",
            "shadow/SKILL.md",
        ] {
            assert!(!body.contains(marker), "{marker} leaked into a request");
            assert!(
                !disk.contains(marker),
                "{marker} persisted in session history"
            );
        }
    }
    let mut resumed = PtySession::spawn_with_args(home.path(), cwd.path(), &["--resume"]);
    resumed
        .wait_for_screen(timeout, "restored reply", |text, footer| {
            text.contains("Default assistant reply") && footer.contains("big-model")
        })
        .await;
    assert!(resumed
        .frames_since(0)
        .iter()
        .all(|frame| !frame.contains("⚠ Skill")));
    resumed.send_line("/exit");
    assert!(resumed.wait_exit(timeout).await.success());

    // An empty session is still a resume when selected by id.
    let (id, empty) = chat::create_session_file(&sessions).unwrap();
    let chat = chat::ChatStateHandle::spawn(empty, "sys".into())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let mut empty = PtySession::spawn_with_args(home.path(), cwd.path(), &["--resume", &id]);
    empty
        .wait_for_screen(timeout, "empty resume", |_, footer| {
            footer.contains("big-model")
        })
        .await;
    assert!(!empty.screen_text().contains("⚠ Skill"));
    empty.send_line("/exit");
    assert!(empty.wait_exit(timeout).await.success());
}
