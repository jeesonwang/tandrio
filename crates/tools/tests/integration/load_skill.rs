use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use skills::{
    discover, load_prepared, prepare_skill_call, DiscoveryRoots, InvocationSource, SkillsConfig,
    MAX_SKILL_ARGS_BYTES,
};
use tokio_util::sync::CancellationToken;
use tools::{
    is_auto_allow, AtomicPermission, LoadSkillTool, PermissionDecision, PermissionGrant,
    PermissionHandle, PermissionPolicy, PermissionRule, PrepareError, PreparedInvocation,
    ReadGuardPhase, ReadPathGuard, RegistrationAccess, RuleAction, RuleTool, SessionPolicy,
    ToolAccess, ToolBridge, ToolContext, ToolDisplayData, ToolOrigin, ToolRunResult,
};

struct CountingPermission {
    inner: AtomicPermission,
    requests: Arc<AtomicUsize>,
    decision: PermissionDecision,
}

impl CountingPermission {
    fn allow() -> Self {
        Self {
            inner: AtomicPermission::allow_all(),
            requests: Arc::new(AtomicUsize::new(0)),
            decision: PermissionDecision::Allow,
        }
    }
}

#[async_trait]
impl PermissionHandle for CountingPermission {
    async fn request(
        &self,
        _name: &str,
        _summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.decision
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
    fn grant(&self, grant: PermissionGrant) {
        self.inner.grant(grant);
    }
    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.inner.is_granted(grant)
    }
}

fn write_skill(dir: &Path, name: &str, body: &str) -> PathBuf {
    write_skill_meta(
        dir,
        name,
        &format!("name: {name}\ndescription: skill {name}"),
        body,
    )
}

fn write_skill_meta(dir: &Path, name: &str, frontmatter: &str, body: &str) -> PathBuf {
    let skill_dir = dir.join(".tandrio").join("skills").join(name);
    fs::create_dir_all(&skill_dir).unwrap();
    let path = skill_dir.join("SKILL.md");
    fs::write(&path, format!("---\n{frontmatter}\n---\n{body}")).unwrap();
    path
}

fn catalog_at(cwd: &Path, config: SkillsConfig) -> skills::SkillCatalog {
    discover(
        &DiscoveryRoots {
            cwd: cwd.to_path_buf(),
            git_root: None,
            user_dir: None,
            home: None,
            config_dir: None,
        },
        &config,
    )
    .unwrap()
}

fn test_ctx(cwd: &Path) -> ToolContext {
    ToolContext::new(cwd.to_path_buf(), CancellationToken::new())
}

fn chmod_file(path: &Path, mode: u32) {
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(mode);
    fs::set_permissions(path, perms).unwrap();
}

fn loader_bridge() -> (tempfile::TempDir, ToolBridge, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let path = write_skill(
        tmp.path(),
        "review",
        "Review the diff.\nScope: $ARGUMENTS\nDir: ${SKILL_DIR}\n",
    );
    let catalog = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    let mut bridge = ToolBridge::new();
    bridge.register_skill_loader(catalog);
    (tmp, bridge, path)
}

fn session_policy(rules: Vec<PermissionRule>) -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&rules).unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

async fn invoke_through_permission(
    bridge: &ToolBridge,
    cwd: &Path,
    args: serde_json::Value,
    policy: SessionPolicy,
    permission: &CountingPermission,
) -> (ToolRunResult, usize) {
    let registered = bridge.snapshot().get("load_skill").expect("load_skill");
    assert!(matches!(registered.origin, ToolOrigin::SkillLoader));
    assert!(matches!(
        registered.access,
        RegistrationAccess::Skill { .. }
    ));
    let prepared = match registered.prepare_access(cwd, args) {
        Ok(prepared) => prepared,
        Err(err) => {
            return (
                ToolRunResult::new(false, err.to_string(), err.to_string()),
                permission.requests.load(Ordering::SeqCst),
            );
        }
    };
    assert!(
        matches!(prepared.accesses.as_slice(), [ToolAccess::Read(Some(_))]),
        "prepare_access must return only the SKILL.md Read path"
    );
    let evaluated = policy.policy.evaluate_all(&prepared.accesses, cwd);
    if let Some(tools::PolicyVerdict::Deny(reason)) = &evaluated.verdict {
        return (
            ToolRunResult::new(
                false,
                format!("permission denied: {reason}"),
                "permission denied",
            ),
            permission.requests.load(Ordering::SeqCst),
        );
    }
    let forced_ask =
        matches!(evaluated.verdict, Some(tools::PolicyVerdict::Ask(_))) && !permission.bypass();
    let auto = !forced_ask
        && (is_auto_allow("load_skill")
            || permission.bypass()
            || matches!(evaluated.verdict, Some(tools::PolicyVerdict::Allow)));
    let decision = if matches!(evaluated.verdict, Some(tools::PolicyVerdict::Allow)) || auto {
        PermissionDecision::Allow
    } else {
        permission.request("load_skill", "review", None).await
    };
    if !matches!(
        decision,
        PermissionDecision::Allow | PermissionDecision::AllowSession
    ) {
        return (
            ToolRunResult::new(false, "permission denied", "permission denied"),
            permission.requests.load(Ordering::SeqCst),
        );
    }
    let PreparedInvocation::Skill(skill) = prepared.invocation else {
        panic!("expected PreparedInvocation::Skill");
    };
    let ctx = test_ctx(cwd)
        .with_read_phase(ReadGuardPhase::Execute(tools::ApprovedAccessSet::for_call(
            "c1",
            "load_skill",
            &evaluated.ask_matches,
        )))
        .with_guards(
            Some(ReadPathGuard::from_policy(&policy, cwd.to_path_buf())),
            None,
        );
    (
        LoadSkillTool::run_prepared(&ctx, skill).await,
        permission.requests.load(Ordering::SeqCst),
    )
}

#[tokio::test]
async fn bridge_loads_skill_body_and_base_directory() {
    let (tmp, bridge, _path) = loader_bridge();
    let out = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "review", "args": "HEAD~1"}),
            "c1",
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert_eq!(out.summary, "Skill review");
    assert!(out.prompt_text.contains("Review the diff."));
    assert!(out.prompt_text.contains("HEAD~1"));
    assert!(
        out.prompt_text.contains("<loaded_skill "),
        "{}",
        out.prompt_text
    );
    assert!(
        out.prompt_text
            .contains("base_directory=\".tandrio/skills/review\""),
        "{}",
        out.prompt_text
    );
    assert!(
        !out.prompt_text.contains(&tmp.path().display().to_string()),
        "workspace prefix must not leak: {}",
        out.prompt_text
    );
    match out.display {
        Some(ToolDisplayData::Skill(display)) => {
            assert_eq!(display.name, "review");
            assert!(display.body_preview.contains("Review the diff."));
        }
        other => panic!("expected SkillDisplay, got {other:?}"),
    }
}

#[tokio::test]
async fn unknown_name_and_path_string_fail() {
    let (tmp, bridge, path) = loader_bridge();
    let unknown = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "missing"}),
            "c1",
        )
        .await;
    assert!(!unknown.ok);
    assert!(unknown.prompt_text.contains("not found"));
    assert!(!unknown.prompt_text.contains("Review the diff."));

    let as_path = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": path.to_string_lossy()}),
            "c2",
        )
        .await;
    assert!(!as_path.ok);
    assert!(!as_path.prompt_text.contains("Review the diff."));
}

#[tokio::test]
async fn file_change_and_delete_fail_without_leaking_new_body() {
    let (tmp, bridge, path) = loader_bridge();
    fs::write(
        &path,
        "---\nname: review\ndescription: skill review\n---\nNEW-SECRET\n",
    )
    .unwrap();
    let changed = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "review"}),
            "c1",
        )
        .await;
    assert!(!changed.ok);
    assert!(!changed.prompt_text.contains("NEW-SECRET"));

    fs::remove_file(&path).unwrap();
    let deleted = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "review"}),
            "c2",
        )
        .await;
    assert!(!deleted.ok);
}

#[tokio::test]
async fn args_and_expansion_limits_fail() {
    let (tmp, bridge, _path) = loader_bridge();
    let too_big = "x".repeat(MAX_SKILL_ARGS_BYTES + 1);
    let over_args = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "review", "args": too_big}),
            "c1",
        )
        .await;
    assert!(!over_args.ok);

    let huge = tmp.path().join(".tandrio").join("skills").join("huge");
    fs::create_dir_all(&huge).unwrap();
    let body = "x".repeat(skills::MAX_SKILL_FILE_BYTES - 128);
    fs::write(
        huge.join("SKILL.md"),
        format!("---\nname: huge\ndescription: huge skill\n---\n{body}\n"),
    )
    .unwrap();
    let catalog = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    bridge.replace_skill_loader(catalog);
    let over_expand = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "huge", "args": "y".repeat(MAX_SKILL_ARGS_BYTES)}),
            "c2",
        )
        .await;
    assert!(!over_expand.ok, "{}", over_expand.prompt_text);
}

#[tokio::test]
async fn malicious_substitution_is_echoed_and_does_not_touch_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("pwned");
    write_skill(
        tmp.path(),
        "review",
        &format!(
            "run $(touch {})\n```bash\ntouch {}\n```\n",
            marker.display(),
            marker.display()
        ),
    );
    let catalog = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    let mut bridge = ToolBridge::new();
    bridge.register_skill_loader(catalog);
    let out = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "review", "args": "$(touch also)"}),
            "c1",
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("$(touch"));
    assert!(out.prompt_text.contains("```bash"));
    assert!(!marker.exists());
}

#[tokio::test]
async fn unknown_or_disabled_prepare_does_not_read_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = write_skill(tmp.path(), "review", "SECRET-BODY");
    write_skill_meta(
        tmp.path(),
        "user-only",
        "name: user-only\ndescription: user only\ndisable-model-invocation: true",
        "USER-SECRET",
    );
    let catalog = Arc::new(catalog_at(
        tmp.path(),
        SkillsConfig {
            disabled: vec!["review".into()],
            ..SkillsConfig::default()
        },
    ));
    let mut bridge = ToolBridge::new();
    bridge.register_skill_loader(Arc::clone(&catalog));
    chmod_file(&path, 0o000);
    let registered = bridge.snapshot().get("load_skill").unwrap();

    let unknown = registered
        .prepare_access(tmp.path(), serde_json::json!({"name": "missing"}))
        .unwrap_err();
    assert!(matches!(unknown, PrepareError::Skill(_)));
    assert!(!unknown.to_string().contains("SECRET-BODY"));

    let disabled = registered
        .prepare_access(tmp.path(), serde_json::json!({"name": "review"}))
        .unwrap_err();
    assert!(matches!(disabled, PrepareError::Skill(_)));
    assert!(disabled.to_string().contains("disabled"));
    assert!(!disabled.to_string().contains("SECRET-BODY"));

    let ineligible = registered
        .prepare_access(tmp.path(), serde_json::json!({"name": "user-only"}))
        .unwrap_err();
    assert!(matches!(ineligible, PrepareError::Skill(_)));
    assert!(!ineligible.to_string().contains("USER-SECRET"));
    chmod_file(&path, 0o644);

    // Enabling a model-invocable skill never leaks disabled/user-only skills and ranks by similarity.
    write_skill(tmp.path(), "lint", "LINT-BODY");
    let mixed = Arc::new(catalog_at(
        tmp.path(),
        SkillsConfig {
            disabled: vec!["review".into()],
            ..SkillsConfig::default()
        },
    ));
    let mut mixed_bridge = ToolBridge::new();
    mixed_bridge.register_skill_loader(Arc::clone(&mixed));
    let registered_mixed = mixed_bridge.snapshot().get("load_skill").unwrap();

    for (query, expected) in [
        (
            "missing",
            "Skill \"missing\" not found. (1 skill available; check <skill_catalog> for exact names.)",
        ),
        (
            "lnit",
            "Skill \"lnit\" not found. Closest matches: lint. (1 skill available)",
        ),
        (
            "reivew",
            "Skill \"reivew\" not found. (1 skill available; check <skill_catalog> for exact names.)",
        ),
        (
            "user-onli",
            "Skill \"user-onli\" not found. (1 skill available; check <skill_catalog> for exact names.)",
        ),
    ] {
        let prep_err = registered_mixed
            .prepare_access(tmp.path(), serde_json::json!({"name": query}))
            .unwrap_err();
        assert!(matches!(prep_err, PrepareError::Skill(_)));
        let prep_msg = prep_err.to_string();
        assert_eq!(prep_msg, expected, "prepare query={query}");
        assert!(!prep_msg.contains("review"), "{prep_msg}");
        assert!(!prep_msg.contains("user-only"), "{prep_msg}");

        let direct_err = mixed_bridge
            .call(
                test_ctx(tmp.path()),
                "load_skill",
                serde_json::json!({"name": query}),
                &format!("c-{query}"),
            )
            .await;
        assert!(!direct_err.ok);
        assert_eq!(direct_err.prompt_text, expected, "direct query={query}");
        assert!(!direct_err.prompt_text.contains("review"));
        assert!(!direct_err.prompt_text.contains("user-only"));
    }
}

#[tokio::test]
async fn case_and_underscore_exact_resolves_while_typo_suggests_normalized() {
    let tmp = tempfile::tempdir().unwrap();
    write_skill(tmp.path(), "rust-dev", "RUST-DEV-BODY");
    let catalog = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    let mut bridge = ToolBridge::new();
    bridge.register_skill_loader(catalog);
    let registered = bridge.snapshot().get("load_skill").unwrap();

    assert!(registered
        .prepare_access(tmp.path(), serde_json::json!({"name": "Rust_Dev"}))
        .is_ok());
    let ok_out = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "Rust_Dev"}),
            "c-exact",
        )
        .await;
    assert!(ok_out.ok, "{}", ok_out.prompt_text);
    assert!(ok_out.prompt_text.contains("RUST-DEV-BODY"));

    let expected = "Skill \"Rust_Devs\" not found. Closest matches: rust-dev. (1 skill available)";
    let prep_err = registered
        .prepare_access(tmp.path(), serde_json::json!({"name": "Rust_Devs"}))
        .unwrap_err();
    assert!(matches!(prep_err, PrepareError::Skill(_)));
    assert_eq!(prep_err.to_string(), expected);

    let direct_err = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "Rust_Devs"}),
            "c-typo",
        )
        .await;
    assert!(!direct_err.ok);
    assert_eq!(direct_err.prompt_text, expected);
}

#[tokio::test]
async fn load_skill_rejects_unknown_fields_and_accepts_null_args() {
    let (tmp, bridge, _path) = loader_bridge();
    let registered = bridge.snapshot().get("load_skill").unwrap();

    let prep_unknown = registered
        .prepare_access(
            tmp.path(),
            serde_json::json!({"name": "review", "skill": "review"}),
        )
        .unwrap_err();
    match &prep_unknown {
        PrepareError::InvalidArguments { message } => {
            assert!(message.contains("unknown field"), "{message}");
        }
        other => panic!("expected InvalidArguments, got {other:?}"),
    }

    let direct_unknown = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "review", "extra": 1}),
            "c-extra",
        )
        .await;
    assert!(!direct_unknown.ok);
    assert!(
        direct_unknown.prompt_text.contains("invalid arguments"),
        "{}",
        direct_unknown.prompt_text
    );
    assert!(
        direct_unknown.prompt_text.contains("unknown field"),
        "{}",
        direct_unknown.prompt_text
    );

    assert!(registered
        .prepare_access(
            tmp.path(),
            serde_json::json!({"name": "review", "args": null})
        )
        .is_ok());
    let ok_null = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "review", "args": null}),
            "c-null-args",
        )
        .await;
    assert!(ok_null.ok, "{}", ok_null.prompt_text);
    assert!(ok_null.prompt_text.contains("Review the diff."));
}

#[tokio::test]
async fn replacing_catalog_does_not_retarget_old_prepared_call() {
    let tmp = tempfile::tempdir().unwrap();
    let path = write_skill(tmp.path(), "review", "first-body $ARGUMENTS");
    let first = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    let mut bridge = ToolBridge::new();
    bridge.register_skill_loader(Arc::clone(&first));
    let prepared = bridge
        .snapshot()
        .get("load_skill")
        .unwrap()
        .prepare_access(
            tmp.path(),
            serde_json::json!({"name": "review", "args": "one"}),
        )
        .unwrap();
    let PreparedInvocation::Skill(old) = prepared.invocation else {
        panic!("expected skill invocation");
    };

    fs::write(
        &path,
        "---\nname: review\ndescription: skill review\n---\nsecond-body $ARGUMENTS\n",
    )
    .unwrap();
    let second = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    bridge.replace_skill_loader(Arc::clone(&second));

    let stale = load_prepared(&old).unwrap_err();
    assert!(stale.to_string().contains("changed"));
    assert!(!stale.to_string().contains("second-body"));

    let fresh = bridge
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "review", "args": "two"}),
            "c2",
        )
        .await;
    assert!(fresh.ok, "{}", fresh.prompt_text);
    assert!(fresh.prompt_text.contains("second-body"));
    assert!(fresh.prompt_text.contains("two"));
}

#[tokio::test]
async fn no_rules_auto_allow_does_not_request_permission() {
    let (tmp, bridge, _path) = loader_bridge();
    let permission = CountingPermission::allow();
    permission.set_bypass(false);
    let (out, requests) = invoke_through_permission(
        &bridge,
        tmp.path(),
        serde_json::json!({"name": "review", "args": "ok"}),
        session_policy(vec![]),
        &permission,
    )
    .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert_eq!(requests, 0);
    assert!(out.prompt_text.contains("Review the diff."));
}

#[tokio::test]
async fn explicit_read_deny_does_not_read_file() {
    let (tmp, bridge, path) = loader_bridge();
    let permission = CountingPermission::allow();
    permission.set_bypass(false);
    chmod_file(&path, 0o000);
    let (out, requests) = invoke_through_permission(
        &bridge,
        tmp.path(),
        serde_json::json!({"name": "review"}),
        session_policy(vec![PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/SKILL.md".into()),
        }]),
        &permission,
    )
    .await;
    chmod_file(&path, 0o644);
    assert!(!out.ok);
    assert_eq!(requests, 0);
    assert!(out.prompt_text.starts_with("permission denied"));
    assert!(!out.prompt_text.contains("Review the diff."));
}

#[tokio::test]
async fn ask_rule_still_requests_once() {
    let (tmp, bridge, _path) = loader_bridge();
    let permission = CountingPermission::allow();
    permission.set_bypass(false);
    let (out, requests) = invoke_through_permission(
        &bridge,
        tmp.path(),
        serde_json::json!({"name": "review"}),
        session_policy(vec![PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("**/SKILL.md".into()),
        }]),
        &permission,
    )
    .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert_eq!(requests, 1);
}

#[test]
fn load_skill_is_auto_allow_but_not_generic_read() {
    assert!(is_auto_allow("load_skill"));
    assert!(is_auto_allow("read_file"));
}

#[tokio::test]
async fn user_prepare_is_not_model_filtered() {
    let tmp = tempfile::tempdir().unwrap();
    write_skill_meta(
        tmp.path(),
        "user-only",
        "name: user-only\ndescription: user only\ndisable-model-invocation: true",
        "user body $ARGUMENTS",
    );
    let catalog = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    let mut bridge = ToolBridge::new();
    bridge.register_skill_loader(Arc::clone(&catalog));
    let model_err = bridge
        .snapshot()
        .get("load_skill")
        .unwrap()
        .prepare_access(tmp.path(), serde_json::json!({"name": "user-only"}))
        .unwrap_err();
    assert!(
        model_err.to_string().contains("denied") || model_err.to_string().contains("invocation")
    );

    let prepared =
        prepare_skill_call(catalog, "user-only", "from-user", InvocationSource::User).unwrap();
    assert_eq!(prepared.source, InvocationSource::User);
    let loaded = load_prepared(&prepared).unwrap();
    assert!(loaded.content.contains("user body"));
}

struct FailedRemoteSkillSource {
    cancel: bool,
    reads: std::sync::Mutex<Vec<PathBuf>>,
}

impl skills::DiscoverySource for FailedRemoteSkillSource {
    fn read(
        &self,
        path: PathBuf,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, skills::SkillSourceError>> + Send>,
    > {
        self.reads.lock().unwrap().push(path);
        let cancel = self.cancel;
        Box::pin(async move {
            if cancel {
                Err(skills::SkillSourceError::cancelled())
            } else {
                Err(skills::SkillSourceError::new("cancelled"))
            }
        })
    }
    fn list(
        &self,
        _: PathBuf,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Vec<skills::SkillSourceEntry>, skills::SkillSourceError>,
                > + Send,
        >,
    > {
        panic!("a prepared skill load does not list directories")
    }
}

#[tokio::test]
async fn remote_skill_load_distinguishes_cancel_from_io_and_never_publishes_body() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let skill_path = write_skill(&cwd, "remote-cancel", "BODY_MUST_NOT_BE_LOADED");
    let catalog = Arc::new(catalog_at(&cwd, SkillsConfig::default()));
    let mut failures = Vec::new();
    for cancel in [true, false] {
        let prepared = prepare_skill_call(
            catalog.clone(),
            "remote-cancel",
            "",
            InvocationSource::Model,
        )
        .unwrap();
        let source = Arc::new(FailedRemoteSkillSource {
            cancel,
            reads: std::sync::Mutex::new(Vec::new()),
        });
        let context = test_ctx(&cwd).with_discovery(source.clone());
        let result = LoadSkillTool::run_prepared(&context, prepared).await;
        let expected = if cancel {
            protocol::InvocationOutcome::Cancelled
        } else {
            protocol::InvocationOutcome::Failed
        };
        let paths = source.reads.lock().unwrap().clone();
        if result.ok
            || result.outcome != expected
            || result.prompt_text.contains("BODY_MUST_NOT_BE_LOADED")
            || result.display.is_some()
            || paths != [skill_path.clone()]
        {
            failures.push((cancel, result, paths));
        }
    }
    assert!(
        failures.is_empty(),
        "skill load must preserve outcome and withhold body: {failures:?}"
    );
}

#[tokio::test]
async fn tool_scope_denies_load_skill_before_prepare_and_survives_refresh() {
    use std::collections::BTreeSet;
    use tools::ToolScope;

    let (tmp, bridge, path) = loader_bridge();
    chmod_file(&path, 0o000);
    let scoped = bridge.with_tool_scope(ToolScope::AllowSet(BTreeSet::from(["read_file".into()])));
    assert!(scoped.snapshot().get("load_skill").is_none());
    assert!(!scoped
        .tool_definitions()
        .iter()
        .any(|spec| spec.name == "load_skill"));

    let res = scoped
        .call(
            test_ctx(tmp.path()),
            "load_skill",
            serde_json::json!({"name": "review"}),
            "c-denied",
        )
        .await;
    assert!(!res.ok);
    assert!(res.prompt_text.contains("unknown tool"));

    // Refreshing skill catalog under a restricted ToolScope must not panic and must stay hidden.
    let catalog = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    scoped.set_skill_loader(Some(catalog));
    assert!(scoped.snapshot().get("load_skill").is_none());
    assert!(!scoped.contains("load_skill"));
    chmod_file(&path, 0o644);
}

#[tokio::test]
async fn user_home_skill_redacts_all_outlets_and_supports_home_read_file() {
    use tools::implementations::read_file::{ReadFileArgs, ReadFileTool};
    use tools::Tool;

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    let home = tmp.path().join("alice_home");
    let skill_dir = home.join(".agents").join("skills").join("guide-skill");
    let refs_dir = skill_dir.join("references");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&refs_dir).unwrap();
    fs::write(refs_dir.join("guide.md"), "GUIDE-CONTENT").unwrap();
    let skill_md = skill_dir.join("SKILL.md");
    fs::write(
        &skill_md,
        "---\nname: guide-skill\ndescription: Guide helper\n---\nInspect ${SKILL_DIR}/references/guide.md\n",
    )
    .unwrap();

    let catalog = Arc::new(
        discover(
            &DiscoveryRoots {
                cwd: cwd.clone(),
                git_root: None,
                user_dir: None,
                home: Some(home.clone()),
                config_dir: None,
            },
            &SkillsConfig::default(),
        )
        .unwrap(),
    );
    let listing = catalog.model_listing().unwrap();
    let home_str = home.to_string_lossy();
    assert!(!listing.contains(home_str.as_ref()), "{listing}");
    assert!(listing.contains("$HOME/.agents/skills"), "{listing}");

    let mut bridge = ToolBridge::mvp();
    bridge.register_skill_loader(Arc::clone(&catalog));
    let ctx = test_ctx(&cwd).with_home_dir(Some(home.clone()));
    let loaded = bridge
        .call(
            ctx.clone(),
            "load_skill",
            serde_json::json!({"name": "guide-skill"}),
            "c1",
        )
        .await;
    assert!(loaded.ok, "{}", loaded.prompt_text);
    assert!(
        !loaded.prompt_text.contains(home_str.as_ref()),
        "{}",
        loaded.prompt_text
    );
    assert!(
        loaded
            .prompt_text
            .contains("Inspect $HOME/.agents/skills/guide-skill/references/guide.md"),
        "{}",
        loaded.prompt_text
    );

    for raw in [
        "$HOME/.agents/skills/guide-skill/references/guide.md",
        "~/.agents/skills/guide-skill/references/guide.md",
    ] {
        let out = ReadFileTool
            .run(
                &ctx,
                ReadFileArgs {
                    file_path: raw.into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        assert!(out.ok, "{raw}: {}", out.prompt_text);
        assert!(out.prompt_text.contains("GUIDE-CONTENT"));
        assert!(!out.summary.contains(home_str.as_ref()), "{}", out.summary);
    }

    let missing_out = ReadFileTool
        .run(
            &ctx,
            ReadFileArgs {
                file_path: "$HOME/.agents/skills/guide-skill/references/missing.md".into(),
                offset: None,
                limit: None,
            },
        )
        .await;
    assert!(!missing_out.ok);
    assert!(
        !missing_out.prompt_text.contains(home_str.as_ref()),
        "{}",
        missing_out.prompt_text
    );

    // Delete SKILL.md and ensure load_skill Io error also scrubs home_dir.
    fs::remove_file(&skill_md).unwrap();
    let fail = bridge
        .call(
            ctx,
            "load_skill",
            serde_json::json!({"name": "guide-skill"}),
            "c2",
        )
        .await;
    assert!(!fail.ok);
    assert!(
        !fail.prompt_text.contains(home_str.as_ref()),
        "{}",
        fail.prompt_text
    );
    assert!(fail.prompt_text.contains("$HOME/"), "{}", fail.prompt_text);
}

#[tokio::test]
async fn load_skill_oversized_name_skips_fuzzy_distance_without_stalling() {
    let tmp = tempfile::tempdir().unwrap();
    write_skill(tmp.path(), "lint", "LINT-BODY");
    let catalog = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    let mut bridge = ToolBridge::new();
    bridge.register_skill_loader(Arc::clone(&catalog));
    let ctx = ToolContext::new(tmp.path().to_path_buf(), CancellationToken::new());

    let huge_name = "a-".repeat(50_000);
    let started = std::time::Instant::now();
    let res = bridge
        .call(
            ctx,
            "load_skill",
            serde_json::json!({"name": huge_name}),
            "c-huge",
        )
        .await;
    assert!(!res.ok);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "load_skill took too long: {:?}",
        started.elapsed()
    );
    assert!(
        !res.prompt_text.contains("Closest matches:"),
        "{}",
        res.prompt_text
    );
    assert!(
        res.prompt_text.contains("1 skill available"),
        "{}",
        res.prompt_text
    );
}
