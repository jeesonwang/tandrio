use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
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
        if intermediates == [b'?'] {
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
            .env_remove("TANDRIO_MODEL")
            .env_remove("OPENAI_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr.unwrap_or_else(Stdio::null));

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

    async fn wait_for_any_frame<F: FnMut(&str) -> bool>(
        &self,
        since: usize,
        timeout_dur: Duration,
        label: &str,
        mut pred: F,
    ) {
        let deadline = Instant::now() + timeout_dur;
        loop {
            let frames = self.frames_since(since);
            if frames.iter().any(|frame| pred(frame)) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for PTY frame ({label}).\n--- CURRENT SCREEN ---\n{}",
                self.screen_text()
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

struct DirModeGuard {
    dirs: Vec<PathBuf>,
}

impl DirModeGuard {
    fn lock_sessions_subdirs(home_dir: &Path) -> Self {
        let sessions_root = home_dir.join(".tandrio").join("sessions");
        let mut locked = Vec::new();
        if let Ok(entries) = fs::read_dir(&sessions_root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o555))
                        .expect("chmod 0555 session subdir");
                    locked.push(p);
                }
            }
        }
        assert!(
            !locked.is_empty(),
            "expected at least one session subdirectory under {}",
            sessions_root.display()
        );
        Self { dirs: locked }
    }

    fn restore(&mut self) {
        for dir in self.dirs.drain(..) {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        }
    }
}

impl Drop for DirModeGuard {
    fn drop(&mut self) {
        self.restore();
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

fn valid_summary(tag: &str, repeat_words: usize) -> String {
    let mut body = format!("{tag} ").repeat(repeat_words.max(1));
    while body.chars().count() < 560 {
        body.push_str(tag);
        body.push(' ');
    }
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
        let is_compaction = messages_text.contains("Summarize the conversation so far");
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
            let body_text = valid_summary("COMPACT-SUMMARY-MARKER", 20);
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

    // 1. Slow compaction switch interrupted by Ctrl+C stays on big-model cleanly.
    *responder_state.compaction_delay.lock().unwrap() = Some(Duration::from_millis(900));
    let frame_mark = pty.frame_count();
    let compacts_before_cancel = responder_state.compaction_count.load(Ordering::SeqCst);
    pty.send_line("/model small-model");

    pty.wait_for_any_frame(
        frame_mark,
        Duration::from_secs(8),
        "switch progress before cancel",
        |frame| {
            (frame.contains("Preparing context for small-model") || frame.contains("Compacting"))
                && frame.contains("Ctrl+C stop")
        },
    )
    .await;
    assert!(
        pty.footer_text().contains("big-model") && !pty.footer_text().contains("small-model"),
        "footer must remain big-model while switch is pending:\n{}",
        pty.footer_text()
    );

    // Send Ctrl+C while switch is actively compacting.
    tokio::time::timeout(Duration::from_secs(8), async {
        while responder_state.compaction_count.load(Ordering::SeqCst) == compacts_before_cancel {
            responder_state.compaction_notify.notified().await;
        }
    })
    .await
    .expect("compaction request started before Ctrl+C");

    pty.send_bytes(&[0x03]);
    pty.wait_for_screen(
        Duration::from_secs(10),
        "cancelled notice",
        |text, footer| text.contains("Model unchanged: cancelled") && footer.contains("big-model"),
    )
    .await;
    assert!(
        !pty.footer_text().contains("small-model"),
        "cancelled switch must keep big-model active:\n{}",
        pty.footer_text()
    );

    // 2. Retry /model small-model with visible progress, queue a prompt mid-switch, and finish cleanly.
    *responder_state.compaction_delay.lock().unwrap() = Some(Duration::from_millis(450));
    let retry_mark = pty.frame_count();
    pty.send_line("/model small-model");

    pty.wait_for_any_frame(
        retry_mark,
        Duration::from_secs(8),
        "preparing/compacting retry",
        |frame| frame.contains("Preparing context for small-model") || frame.contains("Compacting"),
    )
    .await;
    assert!(
        pty.footer_text().contains("big-model"),
        "footer must stay big-model until switch confirmation:\n{}",
        pty.footer_text()
    );

    // Queue a prompt mid-switch; once switch commits it runs against small-model.
    pty.send_line("queued mid switch");
    pty.wait_for_screen(
        Duration::from_secs(15),
        "small-model footer + queued reply",
        |text, footer| footer.contains("small-model") && text.contains("REPLY-QUEUED-AFTER-SWITCH"),
    )
    .await;

    // 3. Submit a post-switch follow-up prompt and verify wire traffic + compacted history.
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
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_unknown_window_and_error_notices() {
    // Part A: Unknown target window skips Preparing/Compacting progress and emits warning.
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
            "unknown window warning",
            |text, footer| {
                footer.contains("unknown-model")
                    && text.contains("Target context window unknown; fit check skipped")
                    && text.contains("next-turn overflow recovery remains active")
            },
        )
        .await;

        let frames = pty.frames_since(before_unknown);
        assert!(
            frames
                .iter()
                .all(|f| !f.contains("Preparing context for") && !f.contains("Compacting")),
            "unknown-window switch must skip Preparing/Compacting progress"
        );

        pty.send_line("/exit");
        let status = pty.wait_exit(Duration::from_secs(8)).await;
        assert!(status.success(), "Part A clean exit: {status}");
    }

    // Part B: Failing compaction returns HTTP 400 and surfaces "Model unchanged:".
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
        responder_state
            .fail_compaction
            .store(true, Ordering::SeqCst);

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

        let switch_mark = pty.frame_count();
        pty.send_line("/model small-model");
        pty.wait_for_any_frame(
            switch_mark,
            Duration::from_secs(12),
            "model unchanged error notice",
            |frame| frame.contains("Model unchanged:"),
        )
        .await;
        assert!(
            pty.footer_text().contains("big-model") && !pty.footer_text().contains("small-model"),
            "footer must remain big-model after failed compaction:\n{}",
            pty.footer_text()
        );

        pty.send_line("/exit");
        let status = pty.wait_exit(Duration::from_secs(8)).await;
        assert!(status.success(), "Part B clean exit: {status}");
    }

    // Part C: Persistence failure during compaction/commit surfaces
    // "Model switch state unconfirmed; sampling paused:".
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

        let switch_mark = pty.frame_count();
        let mut dir_guard = DirModeGuard::lock_sessions_subdirs(home.path());
        pty.send_line("/model small-model");
        pty.wait_for_any_frame(
            switch_mark,
            Duration::from_secs(10),
            "unconfirmed sampling paused notice",
            |frame| frame.contains("Model switch state unconfirmed; sampling paused:"),
        )
        .await;
        assert!(
            pty.footer_text().contains("big-model") && !pty.footer_text().contains("small-model"),
            "footer must remain big-model after UnconfirmedSamplingBlocked:\n{}",
            pty.footer_text()
        );
        dir_guard.restore();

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
    assert!(!fs::read_to_string(stderr)
        .unwrap()
        .contains("Resume this session with:"));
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
