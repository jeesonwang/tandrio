use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use mcp::{
    McpClient, McpServerConfig, McpServerRole, McpSource, McpWorkspaceBackend, McpWorkspaceBinding,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, BackendError, BackendErrorKind, BackendOperationContext, ExecutionOwner,
    FileBackend, FileIntent, ReadGuardPhase, WritePrecondition,
};

const HTTP_PEER: &str = include_str!("../ambiguous_http_support/server.py");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transport {
    PostJsonGet,
    PostJsonGetRace,
    PostSse,
    GetSse,
    LegacyGet,
}

impl Transport {
    fn name(self) -> &'static str {
        match self {
            Self::PostJsonGet => "post_json_get",
            Self::PostJsonGetRace => "post_json_get_race",
            Self::PostSse => "post_sse",
            Self::GetSse => "get_sse",
            Self::LegacyGet => "legacy_get",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Success,
    Error,
    AmbiguousThenSuccess,
    EarlySuccess,
    WrongPostId,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Error => "error",
            Self::AmbiguousThenSuccess => "ambiguous_then_success",
            Self::EarlySuccess => "early_success",
            Self::WrongPostId => "wrong_post_id",
        }
    }
}

fn operation(session: &str) -> BackendOperationContext {
    BackendOperationContext {
        owner: ExecutionOwner {
            session_id: session.into(),
            executor_id: Some("executor".into()),
            turn_id: Some("turn".into()),
        },
        cancel: CancellationToken::new(),
        phase: ReadGuardPhase::Preview,
    }
}

fn journal(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|body| {
            body.lines()
                .map(|line| serde_json::from_str(line).ok())
                .collect()
        })
        .unwrap_or_default()
}

async fn wait_for(path: &Path, predicate: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let events = journal(path);
            if predicate(&events) {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "fixture journal never reached expected state: {:?}",
            journal(path)
        )
    })
}

fn has_event(events: &[Value], name: &str, ordinal: u64) -> bool {
    events
        .iter()
        .any(|entry| entry["event"] == name && (ordinal == 0 || entry["ordinal"] == ordinal))
}

fn written_frame_count(events: &[Value], ordinal: u64) -> usize {
    events
        .iter()
        .filter(|entry| entry["event"] == "frames" && entry["ordinal"] == ordinal)
        .filter_map(|entry| entry["frames"].as_array())
        .map(Vec::len)
        .sum()
}

struct HttpFixture {
    dir: tempfile::TempDir,
    child: tokio::process::Child,
    url: String,
    journal: PathBuf,
}

impl HttpFixture {
    async fn start(transport: Transport, mode: Mode) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let stderr = std::fs::File::create(dir.path().join("peer.stderr")).unwrap();
        let child = tokio::process::Command::new("python3")
            .args(["-u", "-c", HTTP_PEER])
            .env("FIXTURE_ROOT", dir.path())
            .env("FIXTURE_TRANSPORT", transport.name())
            .env("FIXTURE_MODE", mode.name())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .kill_on_drop(true)
            .spawn()
            .expect("start controlled HTTP peer");
        let port_file = dir.path().join("port");
        let port = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(port) = std::fs::read_to_string(&port_file) {
                    if let Ok(port) = port.parse::<u16>() {
                        return port;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "HTTP fixture did not start: {}",
                std::fs::read_to_string(dir.path().join("peer.stderr")).unwrap_or_default()
            )
        });
        let path = if transport == Transport::LegacyGet {
            "sse"
        } else {
            "mcp"
        };
        let url = format!("http://127.0.0.1:{port}/{path}");
        let journal = dir.path().join("http-journal.jsonl");
        Self {
            dir,
            child,
            url,
            journal,
        }
    }

    fn release(&self, ordinal: u64) {
        std::fs::write(self.dir.path().join(format!("release-{ordinal}")), "ready").unwrap();
    }

    async fn shutdown(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

async fn exercise(transport: Transport, mode: Mode) {
    let fixture = HttpFixture::start(transport, mode).await;
    let namespace = format!("ambiguous-{}-{}", transport.name(), mode.name());
    let mut config = if transport == Transport::LegacyGet {
        McpServerConfig::sse(&namespace, &fixture.url)
    } else {
        McpServerConfig::http(&namespace, &fixture.url)
    };
    config.role = McpServerRole::WorkspaceHelper;
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    let client = McpClient::connect(
        config,
        fixture.dir.path().to_path_buf(),
        CancellationToken::new(),
    )
    .await
    .expect("connect the real loopback HTTP/SSE peer");
    wait_for(&fixture.journal, |events| has_event(events, "get_open", 0)).await;
    let binding = McpWorkspaceBinding::new(
        &namespace,
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    );
    let backend = Arc::new(McpWorkspaceBackend::new(
        binding,
        client.message_transport(),
        McpSource {
            server: namespace,
            session_id: "session".into(),
        },
    ));
    let path = backend
        .resolve(
            Path::new("/workspace/target.txt"),
            FileIntent::Write,
            &operation("first"),
        )
        .await
        .expect("resolve via HTTP workspace peer");
    let first_backend = backend.clone();
    let first_path = path.clone();
    let mut first_task = tokio::spawn(async move {
        first_backend
            .write_text(
                &first_path,
                "first mutation",
                WritePrecondition::None,
                &operation("first"),
            )
            .await
    });
    let initial = wait_for(&fixture.journal, |events| has_event(events, "frames", 1)).await;
    if transport == Transport::PostJsonGetRace && mode == Mode::AmbiguousThenSuccess {
        // The peer flushed both the contradictory POST body and the same-ID
        // GET success but has not completed the POST HTTP framing.
        wait_for(&fixture.journal, |events| {
            written_frame_count(events, 1) == 2
        })
        .await;
    }
    let early = if matches!(
        transport,
        Transport::PostJsonGet | Transport::PostJsonGetRace
    ) && mode == Mode::AmbiguousThenSuccess
    {
        // In PostJsonGet the POST is complete; in PostJsonGetRace it remains
        // deliberately incomplete. No private client state is assumed.
        tokio::select! {
            result = &mut first_task => Some(result.expect("first write task")),
            _ = tokio::time::sleep(Duration::from_millis(300)) => None,
        }
    } else {
        None
    };
    let returned_before_release = early.is_some();
    fixture.release(1);
    let first = match early {
        Some(result) => result,
        None => tokio::time::timeout(Duration::from_secs(8), first_task)
            .await
            .expect("first write deadline")
            .expect("first task"),
    };
    let first_quarantined =
        workspace_mutations().is_quarantined(&backend.authority(), &path.logical_path);
    let first_content =
        std::fs::read_to_string(fixture.dir.path().join("http-effect.txt")).unwrap();
    if mode == Mode::AmbiguousThenSuccess && first.is_ok() {
        // The RED observation is only meaningful when both frames were actually
        // flushed by the server, not merely scheduled by the fixture.
        wait_for(&fixture.journal, |events| {
            written_frame_count(events, 1) == 2
        })
        .await;
    }
    fixture.release(2);
    let second = tokio::time::timeout(
        Duration::from_secs(8),
        backend.write_text(
            &path,
            "second mutation",
            WritePrecondition::None,
            &operation("second"),
        ),
    )
    .await
    .expect("second write deadline");
    if second.is_ok() {
        wait_for(&fixture.journal, |events| has_event(events, "frames", 2)).await;
    }
    let events = journal(&fixture.journal);
    let final_content =
        std::fs::read_to_string(fixture.dir.path().join("http-effect.txt")).unwrap();
    client.shutdown().await.expect("HTTP client shutdown");
    fixture.shutdown().await;

    println!("transport={} mode={} first={first:?} quarantine={first_quarantined} second={second:?} returned_before_release={returned_before_release} sent_first={} events={events:?}", transport.name(), mode.name(), written_frame_count(&events, 1));
    let effect = initial
        .iter()
        .find(|event| event["event"] == "effect" && event["ordinal"] == 1)
        .expect("first real side effect");
    assert_eq!(effect["request"]["method"], "workspace/write");
    assert_eq!(effect["request"]["params"]["text"], "first mutation");
    let planned = initial
        .iter()
        .find(|event| event["event"] == "planned" && event["ordinal"] == 1)
        .expect("fixture frame plan");
    let frames = planned["frames"].as_array().unwrap();
    assert_eq!(
        frames.len(),
        if mode == Mode::AmbiguousThenSuccess {
            2
        } else {
            1
        }
    );
    for frame in frames {
        assert_eq!(frame["id"], effect["request"]["id"]);
    }
    assert!(
        written_frame_count(&initial, 1) >= 1,
        "first frame must really be flushed"
    );
    if mode == Mode::AmbiguousThenSuccess {
        assert_eq!(frames[0]["result"]["operationId"], "http-operation-1");
        assert_eq!(frames[0]["error"]["code"], -32603);
        assert_eq!(frames[1]["result"]["operationId"], "http-operation-1");
        assert!(frames[1].get("error").is_none());
    }
    assert_eq!(first_content, "first mutation");
    match mode {
        Mode::Success => {
            assert_eq!(
                first.expect("legal success").operation_id,
                "http-operation-1"
            );
            assert!(!first_quarantined);
            assert_eq!(
                second.expect("subsequent write").operation_id,
                "http-operation-2"
            );
            assert_eq!(final_content, "second mutation");
        }
        Mode::EarlySuccess | Mode::WrongPostId => unreachable!("use dedicated ordering cases"),
        Mode::Error | Mode::AmbiguousThenSuccess => {
            assert_eq!(
                first.as_ref().err().map(|error| error.kind()),
                Some(BackendErrorKind::CommitUnknown),
                "unconfirmed write reported success: {first:?}"
            );
            assert!(first_quarantined, "unconfirmed write must quarantine path");
            assert_eq!(
                second.as_ref().err().map(|error| error.kind()),
                Some(BackendErrorKind::Conflict),
                "second write must be rejected: {second:?}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event["event"] == "effect")
                    .count(),
                1,
                "second write reached peer: {events:?}"
            );
            assert_eq!(final_content, "first mutation");
        }
    }
}

#[tokio::test]
async fn http_json_post_followed_by_same_id_get_sse() {
    for mode in [Mode::Success, Mode::Error, Mode::AmbiguousThenSuccess] {
        exercise(Transport::PostJsonGet, mode).await;
    }
}

#[tokio::test]
async fn http_post_sse_ambiguous_then_same_id_success() {
    for mode in [Mode::Success, Mode::Error, Mode::AmbiguousThenSuccess] {
        exercise(Transport::PostSse, mode).await;
    }
}

#[tokio::test]
async fn http_get_sse_ambiguous_then_same_id_success() {
    for mode in [Mode::Success, Mode::Error, Mode::AmbiguousThenSuccess] {
        exercise(Transport::GetSse, mode).await;
    }
}

#[tokio::test]
async fn legacy_get_sse_ambiguous_then_same_id_success() {
    for mode in [Mode::Success, Mode::Error, Mode::AmbiguousThenSuccess] {
        exercise(Transport::LegacyGet, mode).await;
    }
}

#[tokio::test]
async fn http_get_success_cannot_overtake_incomplete_contradictory_post() {
    for mode in [Mode::Success, Mode::Error, Mode::AmbiguousThenSuccess] {
        exercise(Transport::PostJsonGetRace, mode).await;
    }
}

async fn ordering_setup(
    mode: Mode,
    case: &str,
) -> (HttpFixture, Arc<McpClient>, Arc<McpWorkspaceBackend>) {
    let fixture = HttpFixture::start(Transport::PostJsonGetRace, mode).await;
    let namespace = format!("ordering-{case}");
    let mut config = McpServerConfig::http(&namespace, &fixture.url);
    config.role = McpServerRole::WorkspaceHelper;
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    let client = McpClient::connect(
        config,
        fixture.dir.path().to_path_buf(),
        CancellationToken::new(),
    )
    .await
    .expect("connect ordering peer");
    wait_for(&fixture.journal, |events| has_event(events, "get_open", 0)).await;
    let binding = McpWorkspaceBinding::new(
        &namespace,
        "workspace/read",
        "workspace/write",
        "workspace/list",
        "workspace/binary",
        "workspace/metadata",
        "workspace/revision",
    );
    let backend = Arc::new(McpWorkspaceBackend::new(
        binding,
        client.message_transport(),
        McpSource {
            server: namespace,
            session_id: "session".into(),
        },
    ));
    (fixture, client, backend)
}

async fn ordering_path(backend: &McpWorkspaceBackend, path: &str) -> tools::PathIdentity {
    backend
        .resolve(Path::new(path), FileIntent::Write, &operation("resolve"))
        .await
        .expect("resolve ordering path")
}

fn begin_write(
    backend: Arc<McpWorkspaceBackend>,
    path: tools::PathIdentity,
    text: &'static str,
    op: BackendOperationContext,
) -> tokio::task::JoinHandle<Result<tools::WriteReceipt, Box<BackendError>>> {
    tokio::spawn(async move {
        backend
            .write_text(&path, text, WritePrecondition::None, &op)
            .await
            .map_err(Box::new)
    })
}

async fn next_result(
    task: &mut tokio::task::JoinHandle<Result<tools::WriteReceipt, Box<BackendError>>>,
) -> Option<Result<tools::WriteReceipt, Box<BackendError>>> {
    tokio::select! {
        result = task => Some(result.expect("write task joined")),
        _ = tokio::time::sleep(Duration::from_millis(180)) => None,
    }
}

async fn finish_write(
    task: tokio::task::JoinHandle<Result<tools::WriteReceipt, Box<BackendError>>>,
) -> Result<tools::WriteReceipt, Box<BackendError>> {
    tokio::time::timeout(Duration::from_secs(8), task)
        .await
        .expect("write task deadline")
        .expect("write task joined")
}

#[tokio::test]
async fn valid_get_response_waits_for_its_accepted_post() {
    let (fixture, client, backend) = ordering_setup(Mode::EarlySuccess, "valid-early").await;
    let path = ordering_path(&backend, "/workspace/valid-early.txt").await;
    let mut first_task = begin_write(
        backend.clone(),
        path.clone(),
        "first mutation",
        operation("first"),
    );
    wait_for(&fixture.journal, |events| {
        written_frame_count(events, 1) == 1
    })
    .await;
    let early = next_result(&mut first_task).await;
    fixture.release(1);
    let first = match early.clone() {
        Some(result) => result,
        None => finish_write(first_task).await,
    };
    fixture.release(2);
    let second = backend
        .write_text(
            &path,
            "second mutation",
            WritePrecondition::None,
            &operation("second"),
        )
        .await;
    let events = wait_for(&fixture.journal, |events| {
        written_frame_count(events, 2) == 1
    })
    .await;
    client.shutdown().await.unwrap();
    fixture.shutdown().await;
    assert!(
        early.is_none(),
        "GET response completed before its POST was accepted: {early:?}"
    );
    assert_eq!(first.unwrap().operation_id, "http-operation-1");
    assert_eq!(second.unwrap().operation_id, "http-operation-2");
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "effect")
            .count(),
        2
    );
}

#[tokio::test]
async fn cancelled_early_get_responses_do_not_saturate_later_posts() {
    const CANCELLED: u64 = 18; // Greater than the SDK's default 16 concurrent POSTs.
    let (fixture, client, backend) = ordering_setup(Mode::EarlySuccess, "cancel-early").await;
    for ordinal in 1..=CANCELLED {
        let path = ordering_path(&backend, &format!("/workspace/cancel-{ordinal}.txt")).await;
        let op = operation("cancelled");
        let cancel = op.cancel.clone();
        let mut first_task = begin_write(backend.clone(), path.clone(), "cancelled mutation", op);
        wait_for(&fixture.journal, |events| {
            written_frame_count(events, ordinal) == 1
        })
        .await;
        // The first iteration establishes the observable gate while the POST is
        // deliberately held. Subsequent iterations exercise cleanup capacity.
        let early = if ordinal == 1 {
            next_result(&mut first_task).await
        } else {
            None
        };
        cancel.cancel();
        let result = match early {
            Some(result) => result,
            None => finish_write(first_task).await,
        };
        fixture.release(ordinal);
        assert_eq!(
            result.as_ref().err().map(|error| error.kind()),
            Some(BackendErrorKind::CommitUnknown),
            "cancellation {ordinal}: {result:?}"
        );
        assert!(workspace_mutations().is_quarantined(&backend.authority(), &path.logical_path));
    }
    let good_path = ordering_path(&backend, "/workspace/after-cancel.txt").await;
    let good_task = begin_write(
        backend.clone(),
        good_path,
        "after cancellations",
        operation("good"),
    );
    wait_for(&fixture.journal, |events| {
        written_frame_count(events, CANCELLED + 1) == 1
    })
    .await;
    fixture.release(CANCELLED + 1);
    let result = finish_write(good_task).await;
    client.shutdown().await.unwrap();
    fixture.shutdown().await;
    assert_eq!(
        result.unwrap().operation_id,
        format!("http-operation-{}", CANCELLED + 1)
    );
}

#[tokio::test]
async fn closing_with_an_early_get_preserves_unknown_write_and_finishes() {
    let (fixture, client, backend) = ordering_setup(Mode::EarlySuccess, "close-early").await;
    let path = ordering_path(&backend, "/workspace/close-early.txt").await;
    let mut first_task = begin_write(
        backend.clone(),
        path.clone(),
        "first mutation",
        operation("first"),
    );
    wait_for(&fixture.journal, |events| {
        written_frame_count(events, 1) == 1
    })
    .await;
    let early = next_result(&mut first_task).await;
    tokio::time::timeout(Duration::from_secs(8), client.shutdown())
        .await
        .expect("client closes with a held POST")
        .expect("client shutdown");
    fixture.release(1);
    let first = match early.clone() {
        Some(result) => result,
        None => finish_write(first_task).await,
    };
    let second = backend
        .write_text(
            &path,
            "second mutation",
            WritePrecondition::None,
            &operation("second"),
        )
        .await;
    let events = journal(&fixture.journal);
    fixture.shutdown().await;
    assert!(
        early.is_none(),
        "GET response completed before its POST finished: {early:?}"
    );
    assert_eq!(
        first.as_ref().err().map(|error| error.kind()),
        Some(BackendErrorKind::CommitUnknown)
    );
    assert_eq!(
        second.as_ref().err().map(|error| error.kind()),
        Some(BackendErrorKind::Conflict)
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "effect")
            .count(),
        1
    );
}

#[tokio::test]
async fn wrong_post_response_id_cannot_complete_another_inflight_write() {
    let (fixture, client, backend) = ordering_setup(Mode::WrongPostId, "wrong-post-id").await;
    // Resolve both first so the write request IDs are consecutive.
    let first_path = ordering_path(&backend, "/workspace/first-id.txt").await;
    let second_path = ordering_path(&backend, "/workspace/second-id.txt").await;
    let first_task = begin_write(
        backend.clone(),
        first_path,
        "first mutation",
        operation("first"),
    );
    wait_for(&fixture.journal, |events| {
        written_frame_count(events, 1) == 1
    })
    .await;
    let mut second_task = begin_write(
        backend.clone(),
        second_path,
        "second mutation",
        operation("second"),
    );
    let ready = wait_for(&fixture.journal, |events| has_event(events, "effect", 2)).await;
    let first_effect = ready
        .iter()
        .find(|event| event["event"] == "effect" && event["ordinal"] == 1)
        .unwrap();
    let second_effect = ready
        .iter()
        .find(|event| event["event"] == "effect" && event["ordinal"] == 2)
        .unwrap();
    let wrong = ready
        .iter()
        .find(|event| event["event"] == "frames" && event["ordinal"] == 1)
        .unwrap();
    assert_ne!(
        first_effect["request"]["id"],
        second_effect["request"]["id"]
    );
    assert_eq!(
        wrong["frames"][0]["id"], second_effect["request"]["id"],
        "fixture must target a live foreign request"
    );
    fixture.release(1);
    let first = finish_write(first_task).await;
    let early_second = next_result(&mut second_task).await;
    fixture.release(2);
    let second = match early_second.clone() {
        Some(result) => result,
        None => finish_write(second_task).await,
    };
    client.shutdown().await.unwrap();
    fixture.shutdown().await;
    assert_eq!(
        first.as_ref().err().map(|error| error.kind()),
        Some(BackendErrorKind::CommitUnknown),
        "wrong response id must not confirm the first write: {first:?}"
    );
    assert!(
        early_second.is_none(),
        "wrong POST response completed another live request: {early_second:?}"
    );
    assert_eq!(second.unwrap().operation_id, "http-operation-2");
}
