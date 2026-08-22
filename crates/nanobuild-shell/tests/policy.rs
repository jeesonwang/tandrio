use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use nanobuild_shell::{AgentHost, SessionCommand, SessionHandle, SessionWiring, TurnOutcome};
use nanobuild_tools::{
    AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle, PermissionPolicy,
    PermissionRule, RuleAction, RuleTool, SessionPolicy, ToolAccess,
};
use nanobuild_types::{
    ApiBackend, ConversationItem, ConversationResponse, ProviderScope, ToolCall,
};
use tokio::sync::oneshot;
use tokio::time::timeout;

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

async fn prompt_and_wait(h: &SessionHandle, prompt_id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: prompt_id.into(),
        text: text.into(),
        respond_to: tx,
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap()
}

fn tool_results(items: &[ConversationItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.content.clone()),
            _ => None,
        })
        .collect()
}

async fn spawn_policy_session(
    scripts: Vec<ScriptedResponse>,
    permission: Arc<dyn PermissionHandle>,
    policy: SessionPolicy,
) -> (SessionHandle, ChatStateHandle, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        permission,
        test_wiring().with_policy(policy),
        None,
    );
    std::mem::forget(dir);
    (handle, chat, cwd)
}

struct SwapThenAllow {
    link: PathBuf,
    outside: PathBuf,
    swapped: AtomicBool,
}

#[async_trait]
impl PermissionHandle for SwapThenAllow {
    async fn request(
        &self,
        _name: &str,
        _summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        std::fs::remove_file(&self.link).ok();
        std::os::unix::fs::symlink(&self.outside, &self.link).unwrap();
        self.swapped.store(true, Ordering::SeqCst);
        PermissionDecision::Allow
    }
    fn set_bypass(&self, _on: bool) {}
    fn bypass(&self) -> bool {
        false
    }
    fn set_accept_edits(&self, _on: bool) {}
    fn accept_edits(&self) -> bool {
        false
    }
    fn grant(&self, _grant: PermissionGrant) {}
    fn is_granted(&self, _grant: &PermissionGrant) -> bool {
        false
    }
}

struct ScriptedPermission {
    bypass: AtomicBool,
    accept_edits: AtomicBool,
    grants: Mutex<Vec<PermissionGrant>>,
    decisions: Mutex<VecDeque<PermissionDecision>>,
    seen: Mutex<Vec<(String, String)>>,
}

impl ScriptedPermission {
    fn new(decisions: impl IntoIterator<Item = PermissionDecision>) -> Self {
        Self {
            bypass: AtomicBool::new(false),
            accept_edits: AtomicBool::new(false),
            grants: Mutex::new(Vec::new()),
            decisions: Mutex::new(decisions.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl PermissionHandle for ScriptedPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.seen
            .lock()
            .expect("scripted permission seen")
            .push((name.to_string(), summary.to_string()));
        self.decisions
            .lock()
            .expect("scripted permission decisions")
            .pop_front()
            .unwrap_or(PermissionDecision::Deny)
    }
    fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Ordering::SeqCst);
    }
    fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
    }
    fn set_accept_edits(&self, on: bool) {
        self.accept_edits.store(on, Ordering::SeqCst);
    }
    fn accept_edits(&self) -> bool {
        self.accept_edits.load(Ordering::SeqCst)
    }
    fn grant(&self, grant: PermissionGrant) {
        self.grants.lock().expect("scripted grants").push(grant);
    }
    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .expect("scripted grants")
            .iter()
            .any(|stored| stored == grant)
    }
}

#[tokio::test]
async fn policy_deny_wins_over_bypass() {
    let policy = PermissionPolicy::compile(&[PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Edit,
        pattern: Some("**/blocked.rs".into()),
    }])
    .unwrap();
    let session = SessionPolicy {
        policy,
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let (h, chat, cwd) = spawn_policy_session(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"path":"blocked.rs","content":"nope"}"#,
                )],
            ),
            completed_text("denied"),
        ],
        Arc::new(AtomicPermission::allow_all()),
        session,
    )
    .await;
    let outcome = prompt_and_wait(&h, "p1", "write blocked").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "denied".into()
        }
    );
    assert!(!cwd.join("blocked.rs").exists());
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results.iter().any(|c| c.starts_with("permission denied")),
        "{results:?}"
    );
}

#[tokio::test]
async fn write_outside_cwd_denied_even_with_bypass() {
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("escaped.txt");
    let args = serde_json::json!({"path": target, "content": "nope"}).to_string();
    let session = SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let (h, chat, _) = spawn_policy_session(
        vec![
            completed_with_calls("", vec![tool_call("c1", "write_file", &args)]),
            completed_text("stopped"),
        ],
        Arc::new(AtomicPermission::allow_all()),
        session,
    )
    .await;
    let _ = prompt_and_wait(&h, "p1", "escape").await;
    assert!(!target.exists());
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results
            .iter()
            .any(|c| c.contains("outside configured writable roots")),
        "{results:?}"
    );
}

#[tokio::test]
async fn ask_plus_bypass_does_not_prompt() {
    let policy = PermissionPolicy::compile(&[PermissionRule {
        action: RuleAction::Ask,
        tool: RuleTool::Edit,
        pattern: Some("**/*.rs".into()),
    }])
    .unwrap();
    let session = SessionPolicy {
        policy,
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let requested = Arc::new(Mutex::new(0usize));
    struct CountRequests {
        inner: AtomicPermission,
        hits: Arc<Mutex<usize>>,
    }
    #[async_trait]
    impl PermissionHandle for CountRequests {
        async fn request(
            &self,
            name: &str,
            summary: &str,
            grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            *self.hits.lock().unwrap() += 1;
            self.inner.request(name, summary, grant).await
        }
        fn set_bypass(&self, on: bool) {
            self.inner.set_bypass(on);
        }
        fn bypass(&self) -> bool {
            self.inner.bypass()
        }
        fn set_accept_edits(&self, on: bool) {
            self.inner.set_accept_edits(on);
        }
        fn accept_edits(&self) -> bool {
            self.inner.accept_edits()
        }
        fn grant(&self, g: PermissionGrant) {
            self.inner.grant(g);
        }
        fn is_granted(&self, g: &PermissionGrant) -> bool {
            self.inner.is_granted(g)
        }
    }
    let permission = Arc::new(CountRequests {
        inner: AtomicPermission::allow_all(),
        hits: requested.clone(),
    });
    let (h, _, cwd) = spawn_policy_session(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"path":"ok.rs","content":"fn main() {}"}"#,
                )],
            ),
            completed_text("ok"),
        ],
        permission,
        session,
    )
    .await;
    let _ = prompt_and_wait(&h, "p1", "write").await;
    assert_eq!(*requested.lock().unwrap(), 0);
    assert!(cwd.join("ok.rs").exists());
}

#[tokio::test]
async fn explicit_bash_deny_wins_over_bypass() {
    let policy = PermissionPolicy::compile(&[PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Bash,
        pattern: Some("rm *".into()),
    }])
    .unwrap();
    let session = SessionPolicy {
        policy,
        writable_roots: vec![],
        enforce_workspace_boundary: false,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let (h, chat, _) = spawn_policy_session(
        vec![
            completed_with_calls(
                "",
                vec![tool_call("c1", "bash", r#"{"command":"rm -rf /tmp/x"}"#)],
            ),
            completed_text("blocked"),
        ],
        Arc::new(AtomicPermission::allow_all()),
        session,
    )
    .await;
    let _ = prompt_and_wait(&h, "p1", "rm").await;
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results.iter().any(|c| c.starts_with("permission denied")),
        "{results:?}"
    );
}

#[tokio::test]
async fn undecomposable_bash_deny_wins_over_bypass() {
    let policy = PermissionPolicy::compile(&[PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Bash,
        pattern: Some("rm *".into()),
    }])
    .unwrap();
    let session = SessionPolicy {
        policy,
        writable_roots: vec![],
        enforce_workspace_boundary: false,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let (h, chat, _) = spawn_policy_session(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "bash",
                    r#"{"command":"$(cat /etc/passwd)"}"#,
                )],
            ),
            completed_text("blocked"),
        ],
        Arc::new(AtomicPermission::allow_all()),
        session,
    )
    .await;
    let _ = prompt_and_wait(&h, "p1", "bad").await;
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results
            .iter()
            .any(|c| c.contains("fail closed") || c.starts_with("permission denied")),
        "{results:?}"
    );
}

#[tokio::test]
async fn bash_requires_sandbox_denies_even_under_bypass() {
    let session = SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![],
        enforce_workspace_boundary: false,
        bash_enforcement: nanobuild_tools::BashEnforcement::RequireSandbox,
        sandbox_available: false,
    };
    let (h, chat, _) = spawn_policy_session(
        vec![
            completed_with_calls(
                "",
                vec![tool_call("c1", "bash", r#"{"command":"echo hi"}"#)],
            ),
            completed_text("blocked"),
        ],
        Arc::new(AtomicPermission::allow_all()),
        session,
    )
    .await;
    let _ = prompt_and_wait(&h, "p1", "hi").await;
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results.iter().any(|c| c.contains("bash_requires_sandbox")),
        "{results:?}"
    );
}

#[tokio::test]
async fn write_file_use_time_guard_catches_symlink_swap() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let inside = cwd.join("inside");
    std::fs::create_dir(&inside).unwrap();
    let link = cwd.join("alias");
    std::os::unix::fs::symlink(&inside, &link).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let permission = Arc::new(SwapThenAllow {
        link: link.clone(),
        outside: outside.path().to_path_buf(),
        swapped: AtomicBool::new(false),
    });
    let session = SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"alias/pwned.txt","content":"escaped"}"#,
            )],
        ),
        completed_text("done"),
    ]);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        permission,
        test_wiring().with_policy(session),
        None,
    );
    let _ = prompt_and_wait(&handle, "p1", "swap").await;
    assert!(!outside.path().join("pwned.txt").exists());
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results.iter().any(|c| c.starts_with("permission denied")),
        "{results:?}"
    );
    std::mem::forget(dir);
}

#[tokio::test]
async fn delete_file_use_time_guard_catches_symlink_swap() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let inside = cwd.join("inside");
    std::fs::create_dir(&inside).unwrap();
    std::fs::write(inside.join("pwned.txt"), "inside").unwrap();
    let link = cwd.join("alias");
    std::os::unix::fs::symlink(&inside, &link).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("pwned.txt");
    std::fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();
    let permission = Arc::new(SwapThenAllow {
        link: link.clone(),
        outside: outside.path().to_path_buf(),
        swapped: AtomicBool::new(false),
    });
    let session = SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "delete_file",
                r#"{"path":"alias/pwned.txt"}"#,
            )],
        ),
        completed_text("done"),
    ]);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        permission,
        test_wiring().with_policy(session),
        None,
    );
    let _ = prompt_and_wait(&handle, "p1", "swap-delete").await;
    assert_eq!(
        std::fs::read_to_string(&sentinel).unwrap(),
        "OUTSIDE-SECRET"
    );
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results.iter().any(|c| c.starts_with("permission denied")
            || c.contains("delete refused")
            || c.contains("failed to delete")),
        "{results:?}"
    );
    std::mem::forget(dir);
}

#[tokio::test]
async fn delete_file_use_time_guard_catches_leaf_symlink_swap() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let victim = cwd.join("victim.txt");
    std::fs::write(&victim, "inside").unwrap();
    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("leaked.txt");
    std::fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();
    let permission = Arc::new(SwapThenAllow {
        link: victim.clone(),
        outside: sentinel.clone(),
        swapped: AtomicBool::new(false),
    });
    let session = SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call("c1", "delete_file", r#"{"path":"victim.txt"}"#)],
        ),
        completed_text("done"),
    ]);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        permission,
        test_wiring().with_policy(session),
        None,
    );
    let _ = prompt_and_wait(&handle, "p1", "swap-leaf-delete").await;
    assert_eq!(
        std::fs::read_to_string(&sentinel).unwrap(),
        "OUTSIDE-SECRET"
    );
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results.iter().any(|c| c.starts_with("permission denied")
            || c.contains("delete refused")
            || c.contains("failed to delete")),
        "{results:?}"
    );
    std::mem::forget(dir);
}

#[test]
fn empty_session_policy_allows_echo_hi() {
    let session = SessionPolicy::default();
    assert!(session.bash_verdict().is_none());
    let cwd = std::env::temp_dir();
    assert!(session
        .policy
        .evaluate(&ToolAccess::Bash("echo hi".into()), &cwd)
        .is_none());
}

#[test]
fn host_with_policy_survives_provider_scope_overwrite() {
    let mut wiring = test_wiring().with_policy(SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    });
    wiring.provider_scope = ProviderScope::new(ApiBackend::Messages, "anthropic", "claude");
    assert!(wiring.policy.enforce_workspace_boundary);
    assert!(wiring.policy.bash_verdict().is_none());
}

#[tokio::test]
async fn approved_ask_allows_exact_read_but_not_unapproved_children() {
    let policy = PermissionPolicy::compile(&[PermissionRule {
        action: RuleAction::Ask,
        tool: RuleTool::Read,
        pattern: Some("**/*.txt".into()),
    }])
    .unwrap();
    let session = SessionPolicy {
        policy,
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let permission = Arc::new(ScriptedPermission::new([
        PermissionDecision::Allow,
        PermissionDecision::Deny,
        PermissionDecision::Deny,
        PermissionDecision::Deny,
    ]));
    let (h, chat, cwd) = spawn_policy_session(
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call("c1", "read_file", r#"{"target_file":"docs/secret.txt"}"#),
                    tool_call("c2", "read_file", r#"{"target_file":"docs/sibling.txt"}"#),
                    tool_call(
                        "c3",
                        "grep",
                        r#"{"pattern":"alpha-classified|beta-neighbor","path":"docs"}"#,
                    ),
                    tool_call("c4", "list_dir", r#"{"target_directory":"docs"}"#),
                ],
            ),
            completed_text("done"),
        ],
        permission.clone(),
        session,
    )
    .await;
    let docs = cwd.join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("secret.txt"), "alpha-classified-42").unwrap();
    std::fs::write(docs.join("sibling.txt"), "beta-neighbor-99").unwrap();
    std::fs::write(docs.join("public.rs"), "pub fn ok() {}").unwrap();
    let _ = prompt_and_wait(&h, "p1", "read").await;
    let seen = permission.seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|(name, summary)| name == "read_file" && !summary.contains("alpha-classified-42")),
        "preview must not read content: {seen:?}"
    );
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results.iter().any(|c| c.contains("alpha-classified-42")),
        "Allow must execute the approved canonical path: {results:?}"
    );
    assert!(
        !results.iter().any(|c| c.contains("beta-neighbor-99")),
        "exact token must not authorize sibling.txt: {results:?}"
    );
    let after_secret = results
        .iter()
        .filter(|c| !c.contains("alpha-classified-42"))
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        !after_secret.iter().any(|c| c.contains("alpha-classified")),
        "unapproved grep/list child must not leak secret: {after_secret:?}"
    );
}

#[tokio::test]
async fn bypass_approves_ask_for_exact_access_but_never_deny() {
    let policy = PermissionPolicy::compile(&[
        PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("**/secret.txt".into()),
        },
        PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/.env".into()),
        },
    ])
    .unwrap();
    let session = SessionPolicy {
        policy,
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let permission = Arc::new(ScriptedPermission::new([]));
    permission.set_bypass(true);
    let (h, chat, cwd) = spawn_policy_session(
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call("c1", "read_file", r#"{"target_file":"docs/secret.txt"}"#),
                    tool_call("c2", "read_file", r#"{"target_file":"docs/.env"}"#),
                    tool_call("c3", "grep", r#"{"pattern":"SECRET","path":"docs"}"#),
                ],
            ),
            completed_text("done"),
        ],
        permission.clone(),
        session,
    )
    .await;
    let docs = cwd.join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("secret.txt"), "ask-body").unwrap();
    std::fs::write(docs.join(".env"), "SECRET=1").unwrap();
    let _ = prompt_and_wait(&h, "p1", "read").await;
    assert!(
        permission.seen.lock().unwrap().is_empty(),
        "--bypass must skip Ask prompt"
    );
    let results = tool_results(&chat.items().await.unwrap());
    assert!(
        results.iter().any(|c| c.contains("ask-body")),
        "bypass must execute Ask exact read: {results:?}"
    );
    assert!(
        results.iter().any(|c| c.starts_with("permission denied")),
        "deny must stay hard-deny under bypass: {results:?}"
    );
    assert!(
        !results.iter().any(|c| c.contains("SECRET")),
        "denied path must not leak content: {results:?}"
    );
}
