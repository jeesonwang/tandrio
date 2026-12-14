use acp::{AuthError, CatalogAccess, ConnectionAuth, CredentialSource, CONFIGURED_CREDENTIALS};
use clap::Parser;
use protocol::{ApiBackend, ConversationItem, ConversationRequest, ProviderScope};
use sampler::{SamplerHandle, SamplingAccessError, SamplingEvent, SamplingPermit};
use std::{sync::Arc, time::Duration};
use tandrio::{acp_auth::AppCredentialSource, Cli, EnvSnapshot};
use tokio::time::timeout;
fn cli() -> Cli {
    Cli::try_parse_from(["tandrio"]).unwrap()
}
fn loader(path: &std::path::Path, global: Option<&str>) -> AppCredentialSource {
    let key = global.map(str::to_string);
    AppCredentialSource::with_env_reader(Some(path.to_path_buf()), cli(), move || EnvSnapshot {
        api_key: key.clone(),
        ..Default::default()
    })
}
fn scope(provider: &str) -> ProviderScope {
    ProviderScope::new(ApiBackend::ChatCompletions, provider, "m")
}
fn named(id: &str, key: &str, url: &str) -> String {
    format!("[[providers]]\nid=\"{id}\"\nbase_url=\"{url}\"\napi_key=\"{key}\"\nmodel_discovery=false\nmodels=[{{id=\"m\",context_window=64000,max_completion_tokens=2048}}]\n")
}
struct EnvVar {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    key: String,
}
impl EnvVar {
    fn new_blocking(value: &str) -> Self {
        let lock = crate::ENV_LOCK.blocking_lock();
        let key = format!("TANDRIO_AUTH_FIXTURE_{}", uuid::Uuid::now_v7().simple());
        std::env::set_var(&key, value);
        Self { _lock: lock, key }
    }

    async fn new(value: &str) -> Self {
        let lock = crate::ENV_LOCK.lock().await;
        let key = format!("TANDRIO_AUTH_FIXTURE_{}", uuid::Uuid::now_v7().simple());
        std::env::set_var(&key, value);
        Self { _lock: lock, key }
    }
}
impl Drop for EnvVar {
    fn drop(&mut self) {
        std::env::remove_var(&self.key);
    }
}
#[test]
fn actual_loader_preserves_named_and_legacy_priority_and_rereads_sources() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let var = EnvVar::new_blocking("NAMED_ENV_CANARY_1");
    let text = format!(
        "{}api_key_env=\"{}\"\n{}api_key_env=\"{}\"\n",
        named("alpha", "INLINE_CANARY", "https://a.example/v1"),
        var.key,
        named("beta", "", "https://b.example/v1"),
        var.key
    );
    std::fs::write(&path, text).unwrap();
    let source = loader(&path, Some("GLOBAL_CANARY"));
    assert_eq!(
        source
            .reload("alpha")
            .unwrap()
            .sampler_config(&scope("alpha"))
            .unwrap()
            .api_key
            .as_deref(),
        Some("INLINE_CANARY")
    );
    assert_eq!(
        source
            .reload("beta")
            .unwrap()
            .sampler_config(&scope("beta"))
            .unwrap()
            .api_key
            .as_deref(),
        Some("NAMED_ENV_CANARY_1")
    );
    std::env::set_var(&var.key, "NAMED_ENV_CANARY_2");
    assert_eq!(
        source
            .reload("beta")
            .unwrap()
            .sampler_config(&scope("beta"))
            .unwrap()
            .api_key
            .as_deref(),
        Some("NAMED_ENV_CANARY_2")
    );
    std::env::remove_var(&var.key);
    assert!(source.reload("beta").is_err());
    assert!(source.reload("unknown").is_err());
    std::fs::write(
        &path,
        "base_url='https://legacy.example/v1'\napi_key='TOP_INLINE_CANARY'\nmodel='m'\n",
    )
    .unwrap();
    assert_eq!(
        source
            .reload("default")
            .unwrap()
            .sampler_config(&scope("default"))
            .unwrap()
            .api_key
            .as_deref(),
        Some("GLOBAL_CANARY")
    );
    assert_eq!(
        loader(&path, None)
            .reload("default")
            .unwrap()
            .sampler_config(&scope("default"))
            .unwrap()
            .api_key
            .as_deref(),
        Some("TOP_INLINE_CANARY")
    );
}
#[test]
fn actual_loader_errors_and_debug_never_reveal_source_canaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, named("alpha", "KEY_CANARY", "https://a.example/v1")).unwrap();
    let source = loader(&path, None);
    let state = source.reload("alpha").unwrap();
    assert!(!format!("{source:?} {state:?}").contains("CANARY"));
    for text in ["api_key='MALFORMED_CANARY", "[[providers]]\nid='alpha'\nbase_url='URL_CANARY'\napi_key='KEY_CANARY'\nmodels=[{id='m'}]\n"]{
        std::fs::write(&path,text).unwrap();let error=source.reload("alpha").unwrap_err();assert!(!format!("{error:?}: {error}").contains("CANARY"));
    }
}
async fn endpoint(expected: usize) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for _ in 0..expected {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut bytes = [0; 4096];
            let mut total = None;
            loop {
                let n = stream.read(&mut bytes).await.unwrap();
                assert!(n > 0);
                data.extend_from_slice(&bytes[..n]);
                if total.is_none() {
                    if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&data[..end]);
                        let len = headers
                            .lines()
                            .find_map(|line| {
                                line.split_once(':')
                                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        total = Some(end + 4 + len);
                    }
                }
                if total.is_some_and(|len| data.len() >= len) {
                    break;
                }
            }
            requests.push(String::from_utf8(data).unwrap());
            let body = "data: [DONE]\n\n";
            let response=format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    (url, task)
}
async fn sample(handle: &SamplerHandle, permit: &SamplingPermit, id: &str) {
    let mut events = handle.subscribe();
    handle
        .submit_with_permit(
            id.into(),
            ConversationRequest::new(
                permit.replay_scope().clone(),
                vec![ConversationItem::user("hi")],
                vec![],
            ),
            permit,
        )
        .unwrap();
    loop {
        match timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SamplingEvent::Completed { request_id, .. } if request_id == id => return,
            SamplingEvent::Error { error, .. } => panic!("{error}"),
            _ => {}
        }
    }
}
#[tokio::test]
async fn real_loader_auth_permit_rotation_logout_and_connection_isolation() {
    let (url, record) = endpoint(5).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, named("alpha", "FILE_KEY_ONE", &url)).unwrap();
    let source = Arc::new(loader(&path, None));
    let left = Arc::new(
        ConnectionAuth::new(source.clone(), "alpha", Arc::new(CatalogAccess::default())).unwrap(),
    );
    left.login(CONFIGURED_CREDENTIALS).unwrap();
    let handle = SamplerHandle::spawn_with_access(
        source
            .reload("alpha")
            .unwrap()
            .sampler_config(&scope("alpha"))
            .unwrap(),
        left.clone(),
    );
    let old = handle.begin_turn().unwrap();
    sample(&handle, &old, "first").await;
    std::fs::write(&path, named("alpha", "FILE_KEY_TWO", &url)).unwrap();
    assert!(!sampler::SamplingAccess::is_current(left.as_ref(), &old));
    let new = handle.begin_turn().unwrap();
    assert!(new.auth_generation() > old.auth_generation());
    sample(&handle, &old, "old").await;
    sample(&handle, &new, "new").await;
    let right = Arc::new(
        ConnectionAuth::new(source.clone(), "alpha", Arc::new(CatalogAccess::default())).unwrap(),
    );
    right.login(CONFIGURED_CREDENTIALS).unwrap();
    let other = SamplerHandle::spawn_with_access(
        source
            .reload("alpha")
            .unwrap()
            .sampler_config(&scope("alpha"))
            .unwrap(),
        right.clone(),
    );
    assert!(other
        .submit_with_permit(
            "foreign".into(),
            ConversationRequest::new(scope("alpha"), vec![], vec![]),
            &old
        )
        .is_err());
    let before = std::fs::read(&path).unwrap();
    left.logout().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(matches!(
        handle.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    sample(&handle, &old, "old-after-logout").await;
    let live = other.begin_turn().unwrap();
    sample(&other, &live, "other-connection").await;
    let rows = timeout(Duration::from_secs(3), record)
        .await
        .unwrap()
        .unwrap();
    for (row, key) in rows.iter().zip([
        "FILE_KEY_ONE",
        "FILE_KEY_ONE",
        "FILE_KEY_TWO",
        "FILE_KEY_ONE",
        "FILE_KEY_TWO",
    ]) {
        assert!(row.to_ascii_lowercase().contains(&format!(
            "authorization: bearer {}",
            key.to_ascii_lowercase()
        )));
    }
}
#[tokio::test]
async fn real_source_overlay_replaces_all_headers_and_shared_disable_never_falls_back() {
    let (old_url, old_record) = endpoint(2).await;
    let (url, record) = endpoint(2).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let env = EnvVar::new("ENV_HEADER_CANARY").await;
    let text=format!("{}headers={{x-old='SOURCE_HEADER_CANARY',x-env='${{{}}}'}}\nquery_params={{token='QUERY_CANARY'}}\n{}",named("alpha","SOURCE_KEY_CANARY",&old_url),env.key,named("beta","OTHER_KEY_CANARY","https://other.example/v1"));
    std::fs::write(&path, &text).unwrap();
    let source = Arc::new(loader(&path, None));
    let catalog = Arc::new(CatalogAccess::default());
    let auth = Arc::new(ConnectionAuth::new(source.clone(), "alpha", catalog.clone()).unwrap());
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    let old_handle = SamplerHandle::spawn_with_access(
        source
            .reload("alpha")
            .unwrap()
            .sampler_config(&scope("alpha"))
            .unwrap(),
        auth.clone(),
    );
    let old_permit = old_handle.begin_turn().unwrap();
    sample(&old_handle, &old_permit, "original-before-replace").await;
    auth.replace_provider(
        "alpha",
        "chat_completions",
        &url,
        vec![
            ("authorization".into(), "Bearer OVERLAY_CANARY".into()),
            ("x-first".into(), "FIRST_CANARY".into()),
        ],
    )
    .unwrap();
    let handle = SamplerHandle::spawn_with_access(
        source
            .reload("alpha")
            .unwrap()
            .sampler_config(&scope("alpha"))
            .unwrap(),
        auth.clone(),
    );
    let first = handle.begin_turn().unwrap();
    sample(&handle, &first, "overlay-first").await;
    auth.replace_provider(
        "alpha",
        "chat_completions",
        &url,
        vec![("x-second".into(), "SECOND_CANARY".into())],
    )
    .unwrap();
    let second = handle.begin_turn().unwrap();
    sample(&handle, &second, "overlay-second").await;
    sample(&old_handle, &old_permit, "original-after-replace").await;
    let old_rows = timeout(Duration::from_secs(3), old_record)
        .await
        .unwrap()
        .unwrap();
    for row in old_rows {
        for canary in [
            "SOURCE_KEY_CANARY",
            "SOURCE_HEADER_CANARY",
            "ENV_HEADER_CANARY",
            "QUERY_CANARY",
        ] {
            assert!(row.contains(canary));
        }
        assert!(!row.contains("OVERLAY_CANARY"));
        assert!(!row.contains("SECOND_CANARY"));
    }
    assert_eq!(
        source
            .reload("beta")
            .unwrap()
            .sampler_config(&scope("beta"))
            .unwrap()
            .api_key
            .as_deref(),
        Some("OTHER_KEY_CANARY")
    );
    auth.disable_provider("alpha").unwrap();
    assert!(catalog.check_turn(&scope("alpha")).is_err());
    assert!(matches!(
        handle.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    let rows = timeout(Duration::from_secs(3), record)
        .await
        .unwrap()
        .unwrap();
    assert!(rows[0].contains("OVERLAY_CANARY"));
    assert!(rows[1].contains("SECOND_CANARY"));
    assert!(!rows[1].to_ascii_lowercase().contains("authorization:"));
    for row in rows {
        for canary in [
            "SOURCE_KEY_CANARY",
            "SOURCE_HEADER_CANARY",
            "ENV_HEADER_CANARY",
            "QUERY_CANARY",
        ] {
            assert!(!row.contains(canary));
        }
    }
}
#[test]
fn explicit_anonymous_source_works_but_localhost_does_not_imply_anonymous() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let source = Arc::new(loader(&path, None));
    std::fs::write(&path,"[[providers]]\nid='alpha'\nbase_url='http://127.0.0.1:12345/v1'\nauth_scheme='none'\nmodels=[{id='m'}]\n").unwrap();
    let auth =
        ConnectionAuth::new(source.clone(), "alpha", Arc::new(CatalogAccess::default())).unwrap();
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    std::fs::write(
        &path,
        "[[providers]]\nid='alpha'\nbase_url='http://127.0.0.1:12345/v1'\nmodels=[{id='m'}]\n",
    )
    .unwrap();
    assert_eq!(
        auth.login(CONFIGURED_CREDENTIALS),
        Err(AuthError::AuthRequired)
    );
}

#[test]
fn complete_overlay_is_applied_before_missing_key_validation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, named("alpha", "", "https://old.example/v1")).unwrap();
    let source = Arc::new(loader(&path, None));
    assert!(source.reload("alpha").is_err());
    let catalog = Arc::new(CatalogAccess::default());
    let auth = ConnectionAuth::new(source.clone(), "alpha", catalog.clone()).unwrap();
    auth.replace_provider(
        "alpha",
        "chat_completions",
        "https://new.example/v1",
        vec![("authorization".into(), "OVERLAY_ONLY_CANARY".into())],
    )
    .unwrap();
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    let state = source
        .reload_with_overlay("alpha", catalog.snapshot().overrides.get("alpha"))
        .unwrap();
    let cfg = state.sampler_config(&scope("alpha")).unwrap();
    assert!(cfg.api_key.is_none());
    assert_eq!(cfg.auth_scheme, protocol::AuthScheme::None);
    assert_eq!(
        cfg.headers,
        vec![("authorization".into(), "OVERLAY_ONLY_CANARY".into())]
    );
    auth.replace_provider(
        "alpha",
        "chat_completions",
        "https://new.example/v1",
        vec![],
    )
    .unwrap();
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    assert!(source.reload("alpha").is_err());
    std::fs::write(
        &path,
        "model='m'\nbase_url='https://old.example/v1'\napi_key='TOP_KEY_CANARY'\n",
    )
    .unwrap();
    let source = loader(&path, Some("GLOBAL_KEY_CANARY"));
    let overlay = acp::ProviderOverlay::new(catalog.clone());
    overlay
        .replace(
            "default",
            "chat_completions",
            "https://new.example/v1",
            vec![],
        )
        .unwrap();
    let state = source
        .reload_with_overlay("default", catalog.snapshot().overrides.get("default"))
        .unwrap();
    let cfg = state.sampler_config(&scope("default")).unwrap();
    assert!(cfg.api_key.is_none());
    assert!(cfg.headers.is_empty());
    assert!(cfg.query_params.is_empty());
    assert!(cfg.models_url.is_none());
}

#[test]
fn global_snapshot_is_refreshed_and_unknown_scope_never_falls_back() {
    use sampler::SamplingAccess;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model='m'\nbase_url='https://legacy.example/v1'\n").unwrap();
    let global = Arc::new(std::sync::Mutex::new(Some("GLOBAL_ONE_CANARY".to_string())));
    let reader = global.clone();
    let source = Arc::new(AppCredentialSource::with_env_reader(
        Some(path),
        cli(),
        move || EnvSnapshot {
            api_key: reader.lock().unwrap().clone(),
            ..Default::default()
        },
    ));
    let auth = ConnectionAuth::new(
        source.clone(),
        "default",
        Arc::new(CatalogAccess::default()),
    )
    .unwrap();
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    let old = auth.begin_turn(&scope("default")).unwrap();
    *global.lock().unwrap() = Some("GLOBAL_TWO_CANARY".into());
    let next = auth.begin_turn(&scope("default")).unwrap();
    assert!(next.auth_generation() > old.auth_generation());
    assert_eq!(
        source
            .reload("default")
            .unwrap()
            .sampler_config(&scope("default"))
            .unwrap()
            .api_key
            .as_deref(),
        Some("GLOBAL_TWO_CANARY")
    );
    let mut wrong = scope("default");
    wrong.model = "unknown-model".into();
    assert!(matches!(
        auth.begin_turn(&wrong),
        Err(SamplingAccessError::ScopeMismatch)
    ));
    wrong = scope("default");
    wrong.backend = ApiBackend::Messages;
    assert!(matches!(
        auth.begin_turn(&wrong),
        Err(SamplingAccessError::ScopeMismatch)
    ));
    assert!(source.reload("unknown-provider").is_err());
    *global.lock().unwrap() = None;
    assert!(matches!(
        auth.begin_turn(&scope("default")),
        Err(SamplingAccessError::AuthRequired)
    ));
}

#[tokio::test]
async fn removed_source_key_denies_new_turn_without_http_but_old_turn_finishes() {
    let (url, record) = endpoint(2).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, named("alpha", "OLD_SOURCE_CANARY", &url)).unwrap();
    let source = Arc::new(loader(&path, None));
    let auth = Arc::new(
        ConnectionAuth::new(source.clone(), "alpha", Arc::new(CatalogAccess::default())).unwrap(),
    );
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    let handle = SamplerHandle::spawn_with_access(
        source
            .reload("alpha")
            .unwrap()
            .sampler_config(&scope("alpha"))
            .unwrap(),
        auth,
    );
    let old = handle.begin_turn().unwrap();
    sample(&handle, &old, "before-removal").await;
    std::fs::write(&path, named("alpha", "", &url)).unwrap();
    assert!(matches!(
        handle.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    sample(&handle, &old, "after-removal").await;
    let rows = timeout(Duration::from_secs(3), record)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert!(row.contains("OLD_SOURCE_CANARY"));
    }
}

#[tokio::test]
async fn named_env_and_legacy_global_keys_never_follow_replacement_endpoint() {
    let named_key = EnvVar::new("NAMED_KEY_MUST_STAY_CANARY").await;
    for legacy in [false, true] {
        let (url, record) = endpoint(1).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let id = if legacy { "default" } else { "alpha" };
        let text = if legacy {
            "model='m'\nbase_url='https://old.example/v1'\napi_key='TOP_KEY_MUST_STAY_CANARY'\nmodel_discovery=false\nquery_params={token='QUERY_MUST_STAY_CANARY'}\n".to_string()
        } else {
            format!(
                "{}api_key_env='{}'\nquery_params={{token='QUERY_MUST_STAY_CANARY'}}\n",
                named("alpha", "", "https://old.example/v1"),
                named_key.key
            )
        };
        std::fs::write(&path, &text).unwrap();
        let source = Arc::new(loader(&path, Some("GLOBAL_KEY_MUST_STAY_CANARY")));
        let catalog = Arc::new(CatalogAccess::default());
        let auth = Arc::new(ConnectionAuth::new(source.clone(), id, catalog).unwrap());
        auth.login(CONFIGURED_CREDENTIALS).unwrap();
        let cfg = source
            .reload(id)
            .unwrap()
            .sampler_config(&scope(id))
            .unwrap();
        assert_eq!(
            cfg.api_key.as_deref(),
            Some(if legacy {
                "GLOBAL_KEY_MUST_STAY_CANARY"
            } else {
                "NAMED_KEY_MUST_STAY_CANARY"
            })
        );
        auth.replace_provider(
            id,
            "chat_completions",
            &url,
            vec![("x-only".into(), "WIRE_NEW_HEADER".into())],
        )
        .unwrap();
        let handle = SamplerHandle::spawn_with_access(cfg, auth);
        let permit = handle.begin_turn().unwrap();
        sample(&handle, &permit, "replacement").await;
        let rows = timeout(Duration::from_secs(3), record)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains("WIRE_NEW_HEADER"));
        assert!(!rows[0].contains("MUST_STAY_CANARY"));
        assert!(!rows[0].to_ascii_lowercase().contains("authorization:"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }
}

#[tokio::test]
async fn explicit_provider_switch_revalidates_its_own_source_and_keeps_keys_isolated() {
    let (a_url, a_record) = endpoint(2).await;
    let (b_url, b_record) = endpoint(1).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        format!(
            "{}{}",
            named("alpha", "ALPHA_ONLY_CANARY", &a_url),
            named("beta", "BETA_ONLY_CANARY", &b_url)
        ),
    )
    .unwrap();
    let source = Arc::new(loader(&path, Some("GLOBAL_NOT_FOR_NAMED_CANARY")));
    let auth = Arc::new(
        ConnectionAuth::new(source.clone(), "alpha", Arc::new(CatalogAccess::default())).unwrap(),
    );
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    let a = SamplerHandle::spawn_with_access(
        source
            .reload("alpha")
            .unwrap()
            .sampler_config(&scope("alpha"))
            .unwrap(),
        auth.clone(),
    );
    let old_a = a.begin_turn().unwrap();
    assert!(matches!(
        sampler::SamplingAccess::begin_turn(auth.as_ref(), &scope("beta")),
        Err(SamplingAccessError::AuthRequired)
    ));
    auth.authorize_provider("beta").unwrap();
    let b = SamplerHandle::spawn_with_access(
        source
            .reload("beta")
            .unwrap()
            .sampler_config(&scope("beta"))
            .unwrap(),
        auth.clone(),
    );
    let new_b = b.begin_turn().unwrap();
    assert!(new_b.auth_generation() > old_a.auth_generation());
    assert!(b
        .submit_with_permit(
            "borrow-alpha".into(),
            ConversationRequest::new(scope("beta"), vec![], vec![]),
            &old_a
        )
        .is_err());
    sample(&a, &old_a, "alpha-existing-turn").await;
    sample(&b, &new_b, "beta-new-turn").await;
    let next_a = a.begin_turn().unwrap();
    sample(&a, &next_a, "alpha-next-turn").await;
    auth.logout().unwrap();
    assert_eq!(
        auth.authorize_provider("beta"),
        Err(AuthError::AuthRequired)
    );
    assert_eq!(
        auth.authorize_provider("alpha"),
        Err(AuthError::AuthRequired)
    );
    assert!(matches!(
        b.begin_turn(),
        Err(SamplingAccessError::AuthRequired)
    ));
    // Only the explicit auth handler may restore the connection's login grant.
    auth.login_provider(CONFIGURED_CREDENTIALS, "beta").unwrap();
    assert!(b.begin_turn().is_ok());
    let a_rows = timeout(Duration::from_secs(3), a_record)
        .await
        .unwrap()
        .unwrap();
    let b_rows = timeout(Duration::from_secs(3), b_record)
        .await
        .unwrap()
        .unwrap();
    for row in a_rows {
        assert!(row.contains("ALPHA_ONLY_CANARY"));
        assert!(!row.contains("BETA_ONLY_CANARY"));
        assert!(!row.contains("GLOBAL_NOT_FOR_NAMED_CANARY"));
    }
    for row in b_rows {
        assert!(row.contains("BETA_ONLY_CANARY"));
        assert!(!row.contains("ALPHA_ONLY_CANARY"));
        assert!(!row.contains("GLOBAL_NOT_FOR_NAMED_CANARY"));
    }
}

fn fix1_source(text: &str) -> (tempfile::TempDir, AppCredentialSource) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.toml");
    std::fs::write(&path, text).unwrap();
    let source = loader(&path, None);
    (dir, source)
}
fn fix1_overlay_accepts(text: &str, id: &str) {
    let (_dir, source) = fix1_source(text);
    source
        .reload(id)
        .expect("existing real parser accepts baseline");
    let catalog = Arc::new(CatalogAccess::default());
    acp::ProviderOverlay::new(catalog.clone())
        .replace(
            id,
            "messages",
            "https://replacement.invalid/v1",
            vec![("x-new".into(), "WIRE_HEADER_CANARY".into())],
        )
        .unwrap();
    let state = source
        .reload_with_overlay(id, catalog.snapshot().overrides.get(id))
        .unwrap();
    let cfg = state
        .sampler_config(&ProviderScope::new(ApiBackend::Messages, id, "m"))
        .unwrap();
    assert_eq!(cfg.base_url, "https://replacement.invalid/v1");
    assert_eq!(
        cfg.headers,
        vec![("x-new".into(), "WIRE_HEADER_CANARY".into())]
    );
    assert!(cfg.api_key.is_none());
    assert!(cfg.query_params.is_empty());
    assert!(cfg.models_url.is_none());
    assert_eq!(
        std::fs::read_to_string(_dir.path().join("synthetic.toml")).unwrap(),
        text
    );
}
#[test]
fn fix1_inline_provider_array_accepts_complete_overlay() {
    fix1_overlay_accepts("providers=[{id='alpha',base_url='https://original.invalid/v1',api_key='SOURCE_CANARY',headers={xold='OLD_HEADER_CANARY'},query_params={token='OLD_QUERY_CANARY'},models_url='https://old-models.invalid/v1',models=[{id='m'}]}]", "alpha");
}
#[test]
fn fix1_implicit_default_with_named_accepts_complete_overlay() {
    fix1_overlay_accepts(&format!("base_url='https://default.invalid/v1'\napi_key='DEFAULT_CANARY'\nmodels=[{{id='m'}}]\n{}", named("alpha", "ALPHA_CANARY", "https://alpha.invalid/v1")), "default");
}
fn fix1_rejects_selected(text: &str) {
    let (_dir, source) = fix1_source(text);
    assert!(matches!(
        source.reload("alpha"),
        Err(AuthError::InvalidConfiguration)
    ));
    let catalog = Arc::new(CatalogAccess::default());
    acp::ProviderOverlay::new(catalog.clone())
        .replace(
            "alpha",
            "messages",
            "https://replacement.invalid/v1",
            vec![],
        )
        .unwrap();
    assert!(matches!(
        source.reload_with_overlay("alpha", catalog.snapshot().overrides.get("alpha")),
        Err(AuthError::InvalidConfiguration)
    ));
    let auth = ConnectionAuth::new(Arc::new(source), "alpha", catalog).unwrap();
    assert_eq!(
        auth.login(CONFIGURED_CREDENTIALS),
        Err(AuthError::InvalidConfiguration)
    );
}
#[test]
fn fix1_duplicate_selected_provider_is_rejected_before_lenient_drops() {
    fix1_rejects_selected(&format!(
        "{}{}",
        named("alpha", "FIRST_CANARY", "https://first.invalid/v1"),
        named("alpha", "SECOND_CANARY", "https://second.invalid/v1")
    ));
}
#[test]
fn fix1_duplicate_normalized_selected_model_is_rejected_before_lenient_drops() {
    for models in ["[{id='m'},{id='m'}]", "[{id=' m '},{id='m'}]"] {
        fix1_rejects_selected(&format!("[[providers]]\nid='alpha'\nbase_url='https://alpha.invalid/v1'\napi_key='KEY_CANARY'\nmodels={models}\n"));
    }
}
#[test]
fn fix1_empty_selected_model_is_rejected_before_lenient_drops() {
    for models in [
        "[{id='m'},{id=''}]",
        "[{id='m'},{id='  '}]",
        "[{id='m'},{}]",
    ] {
        fix1_rejects_selected(&format!("providers=[{{id='alpha',base_url='https://alpha.invalid/v1',api_key='KEY_CANARY',models={models}}}]"));
    }
}
#[test]
fn fix1_unrelated_bad_provider_does_not_block_selected_valid_alpha() {
    fix1_overlay_accepts(&format!("{}[[providers]]\nid='broken'\nbase_url='BAD_URL_CANARY'\nmodels=[{{id=''}},{{id='b'}},{{id='b'}}]\n", named("alpha", "ALPHA_CANARY", "https://alpha.invalid/v1")), "alpha");
}
#[test]
fn fix1_implicit_default_without_explicit_models_keeps_model_synthesis() {
    let base = "base_url='https://default.invalid/v1'\napi_key='DEFAULT_CANARY'\nmodel='m'\n";
    fix1_overlay_accepts(base, "default");
    fix1_overlay_accepts(
        &format!(
            "{base}{}",
            named("alpha", "ALPHA_CANARY", "https://alpha.invalid/v1")
        ),
        "default",
    );
    fix1_overlay_accepts(&format!("{base}models=[]\n"), "default");
}

#[test]
fn fix1_selected_typed_model_drop_cannot_silently_reduce_authorized_models() {
    fix1_rejects_selected("providers=[{id='alpha',base_url='https://alpha.invalid/v1',api_key='KEY_CANARY',models=[{id='m'},{id='other',reasoning='INVALID_TYPE_CANARY'}]}]");
}

#[test]
fn missing_file_is_an_empty_source_but_other_io_errors_remain_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");
    let source = loader(&path, Some("ENV_ONLY"));
    assert_eq!(source.known_providers().unwrap(), vec!["default"]);
    assert!(source.reload("default").is_ok());
    assert!(!path.exists());
    assert_eq!(
        loader(&path, None).reload("default").unwrap_err(),
        AuthError::AuthRequired
    );
    assert_eq!(
        loader(dir.path(), Some("ENV_ONLY"))
            .reload("default")
            .unwrap_err(),
        AuthError::Unavailable
    );
}
#[test]
fn known_providers_preserves_metadata_without_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[[providers]]\nid=\"alpha\"\nbase_url=\"https://example.invalid/v1\"\nauth_scheme=\"bearer\"\napi_key_env=\"TANDRIO_TASK2_ABSENT\"\nmodels=[{id=\"m\"}]\n").unwrap();
    let source = loader(&path, None);
    assert_eq!(source.known_providers().unwrap(), vec!["alpha"]);
    assert_eq!(source.reload("alpha").unwrap_err(), AuthError::AuthRequired);
}

#[test]
fn known_providers_keeps_invalid_default_cache_fallback_with_root_datetime_marker() {
    let (_dir, source) = fix1_source(
        "'$__toml_private_datetime' = 'ordinary string'\nauth_scheme = 'none'\nprompt_cache = 'bad'\n",
    );
    assert_eq!(source.known_providers().unwrap(), vec!["default"]);
    assert_eq!(
        source.reload("default").unwrap_err(),
        AuthError::InvalidConfiguration
    );
}

#[test]
fn acp_startup_defers_credentials_without_changing_auth_or_metadata_and_tui_stays_strict() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".tandrio/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "provider=\"alpha\"\n[[providers]]\nid=\"alpha\"\napi=\"messages\"\nbase_url=\"https://example.invalid/v1\"\napi_key_env=\"TANDRIO_TASK2_ABSENT\"\nheaders={X-Auth=\"TANDRIO_TASK2_HEADER_ABSENT\"}\nmodels=[{id=\"m\",context_window=12345,max_completion_tokens=456}]\n").unwrap();
    let acp_cli = Cli::try_parse_from(["tandrio", "--acp"]).unwrap();
    let cfg =
        tandrio::load_startup_config(&acp_cli, &EnvSnapshot::default(), Some(home.path())).unwrap();
    assert_eq!(cfg.auth, protocol::AuthScheme::XApiKey);
    assert!(cfg.api_key.is_none());
    assert_eq!(cfg.route_name, "alpha");
    assert_eq!(cfg.context_window, 12345);
    assert_eq!(cfg.max_completion_tokens, 456);
    assert_eq!(
        loader(&path, None).known_providers().unwrap(),
        vec!["alpha"]
    );
    assert_eq!(
        loader(&path, None).reload("alpha").unwrap_err(),
        AuthError::AuthRequired
    );
    assert!(
        tandrio::load_startup_config(&cli(), &EnvSnapshot::default(), Some(home.path())).is_err()
    );
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(
        tandrio::load_startup_config(&acp_cli, &EnvSnapshot::default(), Some(home.path())).is_err()
    );
}

#[test]
fn pc_route_acp_overlay() {
    let file = format!("prompt_cache=false\n{}api='responses'\nsupports_prompt_cache_breakpoints=true\nprompt_cache_ttl='12h'\nprompt_cache_key='PRIVATE_KEY_CANARY'\n", named("alpha", "SENSITIVE_CANARY", "https://api.openai.com/v1"));
    let (_dir, source) = fix1_source(&file);
    let catalog = Arc::new(CatalogAccess::default());
    let overlay = acp::ProviderOverlay::new(catalog.clone());
    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        overlay
            .replace("alpha", backend.as_str(), "https://api.x.ai/v1", vec![])
            .unwrap();
        let result = source.reload_with_overlay("alpha", catalog.snapshot().overrides.get("alpha"));
        if backend == ApiBackend::ChatCompletions {
            assert!(matches!(result, Err(AuthError::InvalidConfiguration)));
        } else {
            let state = result.unwrap();
            let cfg = state
                .sampler_config(&ProviderScope::new(backend, "alpha", "m"))
                .unwrap();
            assert!(!cfg.prompt_cache.enabled);
            if backend == ApiBackend::Messages {
                assert!(!cfg.prompt_cache.supports_prompt_cache_key);
                assert!(cfg.prompt_cache.openai_breakpoints.is_none());
                assert_eq!(state.warnings().len(), 1);
                let warning = &state.warnings()[0];
                assert!(warning.contains("alpha/m") && warning.contains("prompt_cache_ttl"));
                assert!(!warning.contains("CANARY") && !warning.contains("12h"));
            } else {
                assert!(state.warnings().is_empty());
                assert_eq!(
                    cfg.prompt_cache.session_header.as_deref(),
                    Some("x-grok-conv-id")
                );
            }
        }
    }
    let (_old_invalid, source) =
        fix1_source(&file.replace("api='responses'", "api='chat_completions'"));
    assert!(source.reload("alpha").is_err());
    overlay
        .replace("alpha", "responses", "https://api.openai.com/v1", vec![])
        .unwrap();
    let state = source
        .reload_with_overlay("alpha", catalog.snapshot().overrides.get("alpha"))
        .unwrap();
    assert!(state
        .sampler_config(&ProviderScope::new(ApiBackend::Responses, "alpha", "m"))
        .unwrap()
        .prompt_cache
        .openai_breakpoints
        .is_some());
}

#[tokio::test]
async fn pc_route_acp_discovered_model_uses_live_root_and_final_backend() {
    use sampler::SamplingAccess;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "prompt_cache=false").unwrap();
    let auth = ConnectionAuth::new(
        Arc::new(loader(&path, None)),
        "remote",
        Arc::new(CatalogAccess::default()),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let serve = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0; 2048];
        let _ = stream.read(&mut buf).await.unwrap();
        let body = r#"{"data":[{"id":"remote-model"}]}"#;
        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    });
    assert_eq!(
        auth.install_endpoint("remote", "responses", &url, vec![])
            .await
            .unwrap(),
        ["remote-model"]
    );
    serve.await.unwrap();
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    let scope = ProviderScope::new(ApiBackend::Responses, "remote", "remote-model");
    let first = auth.begin_turn(&scope).unwrap();
    assert!(!first.prompt_cache_policy().enabled);
    assert!(first.prompt_cache_policy().supports_prompt_cache_key);
    std::fs::write(&path, "prompt_cache=true").unwrap();
    let next = auth.begin_turn(&scope).unwrap();
    assert!(next.prompt_cache_policy().enabled);
    assert!(!first.prompt_cache_policy().enabled);
    assert!(next.auth_generation() > first.auth_generation());
    for bad in [
        "prompt_cache_mode='bogus'\nmodels=[{id='remote-model'}]",
        "models=[{id='remote-model',prompt_cache_ttl='bogus'}]",
    ] {
        std::fs::write(&path, format!("[[providers]]\nid='remote'\nbase_url='https://new.invalid'\nauth_scheme='none'\n{bad}\n{}",named("good", "key", "https://good.invalid"))).unwrap();
        assert!(auth.begin_turn(&scope).is_err());
        assert!(auth.login(CONFIGURED_CREDENTIALS).is_err());
    }
}

#[test]
fn pc_route_acp_invalid_unselected_catalog_entry_is_a_configuration_error_when_requested() {
    let file = format!(
        "{}prompt_cache_ttl='12h'\nsupports_prompt_cache_breakpoints=true\n{}",
        named("bad", "API_KEY", "https://api.openai.com/v1"),
        named("good", "VALID_KEY", "https://good.example/v1")
    );
    let (_dir, source) = fix1_source(&file);
    assert!(source.reload("good").is_ok());
    assert!(matches!(
        source.reload("bad"),
        Err(AuthError::InvalidConfiguration)
    ));
    assert!(matches!(
        source.reload("missing"),
        Err(AuthError::AuthRequired)
    ));
    let (_dir, source) = fix1_source(&file.replace("API_KEY", "").replace("12h", "30m"));
    assert!(matches!(source.reload("bad"), Err(AuthError::AuthRequired)));
}

#[test]
fn pc_review_invalid_raw_source_blocks_discovery_fallback() {
    for bad in [
        "prompt_cache_mode='bogus'\nmodels=[{id='m'}]",
        "models=[{id='m',prompt_cache_ttl='bogus'}]",
    ] {
        let text = format!(
            "[[providers]]\nid='bad'\nauth_scheme='none'\nbase_url='https://a.invalid'\n{bad}\n{}",
            named("good", "key", "https://good.invalid")
        );
        let (_dir, source) = fix1_source(&text);
        assert!(source
            .known_providers()
            .unwrap()
            .contains(&"bad".to_string()));
        assert!(matches!(
            source.reload("bad"),
            Err(AuthError::InvalidConfiguration)
        ));
        assert!(source.reload("good").is_ok());
        assert!(matches!(
            source.reload("absent"),
            Err(AuthError::AuthRequired)
        ));
    }
}

#[test]
fn pc_review_cache_warning_redacts_credential_colliding_model() {
    let secret = "ordinary-Mango-123";
    let text=format!("[[providers]]\nid='msg'\napi='messages'\nauth_scheme='none'\nbase_url='https://gateway.invalid'\nheaders={{x-private='{secret}'}}\nprompt_cache_mode='explicit'\nmodels=[{{id='{secret}'}}]");
    let c = tandrio::load_config(&cli(), &EnvSnapshot::default(), Some(&text)).unwrap();
    let (_dir, source) = fix1_source(&text);
    #[derive(Clone, Default)]
    struct Capture(Arc<std::sync::Mutex<String>>);
    impl tracing::field::Visit for Capture {
        fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write;
            write!(&mut *self.0.lock().unwrap(), "{value:?}").unwrap();
        }
    }
    impl tracing::Subscriber for Capture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            event.record(&mut self.clone());
        }
    }
    let capture = Capture::default();
    let state =
        tracing::subscriber::with_default(capture.clone(), || source.reload("msg").unwrap());
    let logged = capture.0.lock().unwrap();
    assert!(logged.contains("msg/") && logged.contains("prompt_cache_mode"));
    assert!(!logged.contains(secret));
    for warnings in [&c.catalog.warnings[..], state.warnings()] {
        assert_eq!(warnings.len(), 1);
        assert!(!warnings[0].contains(secret));
        assert!(warnings[0].contains("msg/") && warnings[0].contains("prompt_cache_mode"));
    }
}

#[tokio::test]
async fn pc_review_cache_rejected_install_leaves_old_overlay_and_grant() {
    use sampler::SamplingAccess;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let serve = tokio::spawn(async move {
        for status in ["200 OK", "200 OK", "404 Not Found", "404 Not Found"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            assert!(socket.read(&mut buf).await.unwrap() > 0);
            let body = r#"{"data":[{"id":"m"}]}"#;
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    });
    let text = format!(
        "{}api='responses'\nsupports_prompt_cache_breakpoints=true\nprompt_cache_ttl='12h'",
        named("alpha", "key", "https://source.invalid")
    );
    let (_dir, source) = fix1_source(&text);
    let catalog = Arc::new(CatalogAccess::default());
    let auth = ConnectionAuth::new(Arc::new(source), "alpha", catalog.clone()).unwrap();
    let old = format!("{base}/old");
    auth.install_endpoint("alpha", "responses", &old, vec![])
        .await
        .unwrap();
    auth.login(CONFIGURED_CREDENTIALS).unwrap();
    let generation = auth.generation();
    let scope = ProviderScope::new(ApiBackend::Responses, "alpha", "m");
    for suffix in ["bad-with-discovery", "bad-without-discovery"] {
        assert_eq!(
            auth.install_endpoint(
                "alpha",
                "chat_completions",
                &format!("{base}/{suffix}"),
                vec![]
            )
            .await,
            Err(AuthError::InvalidConfiguration)
        );
        assert_eq!(catalog.snapshot().overrides["alpha"].base_url, old);
        assert_eq!(catalog.snapshot().models["alpha"], ["m"]);
        assert_eq!(auth.generation(), generation);
        auth.begin_turn(&scope).unwrap();
    }
    let valid = format!("{base}/valid-without-discovery");
    assert!(auth
        .install_endpoint("alpha", "responses", &valid, vec![])
        .await
        .unwrap()
        .is_empty());
    assert_eq!(catalog.snapshot().overrides["alpha"].base_url, valid);
    auth.begin_turn(&scope).unwrap();
    serve.await.unwrap();
}

#[test]
fn acp_credential_source_forwards_legacy_header_warnings_and_merges_compat_layer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let text = format!(
        "{}extra_headers = {{ \"x-old\" = \"from-extra\", \"x-win\" = \"lose\" }}\nenv_http_headers = {{ \"x-env\" = \"ACP_LEGACY_ENV\" }}\nheaders = {{ \"X-Win\" = \"from-headers\" }}\n",
        named("alpha", "KEY_CANARY", "https://a.example/v1"),
    );
    std::fs::write(&path, text).unwrap();
    let source = loader(&path, None);
    let state = source.reload("alpha").unwrap();
    assert_eq!(
        state.warnings(),
        &[
            "provider alpha: extra_headers is deprecated; use headers".to_string(),
            "provider alpha: env_http_headers is deprecated; use headers with \"$VAR\" or \"${VAR}\"".to_string(),
        ]
    );
    let cfg = state.sampler_config(&scope("alpha")).unwrap();
    assert_eq!(
        cfg.headers,
        vec![
            ("x-old".to_string(), "from-extra".to_string()),
            ("X-Win".to_string(), "from-headers".to_string()),
            ("x-env".to_string(), "${ACP_LEGACY_ENV}".to_string()),
        ]
    );
}
