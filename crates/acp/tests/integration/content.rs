//! Content crosses the real SDK, session actor, sidecar, and sampler.
use crate::common;
use acp::{ProtocolFlavor, ServerLimits, SessionStorageLayout, ShellSessionFactory};
use common::runtime::AcpTestRig;
use protocol::{ConversationItem, ConversationResponse};
use sampler::EndpointUpdate;
use sampler::{scripted_handle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use serde_json::json;
use shell::RouteSnapshot;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn ordered_content_roundtrip_and_limits() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().to_path_buf();
        let probes = Arc::new(Mutex::new(Vec::<ScriptedProbe>::new()));
        let capture = probes.clone();
        let factory = Arc::new(
            ShellSessionFactory::new(SessionStorageLayout { root: root.clone() })
                .with_sampler_factory(move || {
                    let (handle, probe) = scripted_handle(vec![ScriptedResponse::Events(vec![
                        SamplingEvent::Completed {
                            request_id: String::new(),
                            response: ConversationResponse::assistant("done", vec![]),
                        },
                    ])]);
                    capture.lock().unwrap().push(probe);
                    handle
                }),
        );
        let mut rig =
            AcpTestRig::start_with_factory(version, ServerLimits::default(), factory, home).await;
        rig.initialize().await;
        let id = rig.open_session().await;
        let blocks = json!([
            {"type":"text", "text":"前文", "_meta":{"untrusted":"do not elevate"}},
            {"type":"resource", "resource":{"uri":"opaque:note", "mimeType":"text/plain", "text":"引用正文"}},
            {"type":"resource_link", "uri":"custom:not-downloadable", "name":"参考"},
            {"type":"text", "text":"后文"}
        ]);
        let response = rig
            .call("session/prompt", json!({"sessionId":id,"prompt":blocks}))
            .await;
        assert!(
            response.get("result").is_some(),
            "embedded text must reach the model: {response}"
        );
        for _ in 0..100 {
            if probes.lock().unwrap()[0].submits.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let requests = probes.lock().unwrap()[0].captured_requests();
        let user = requests[0]
            .items
            .iter()
            .rev()
            .find_map(|item| {
                if let ConversationItem::User(user) = item {
                    Some(user)
                } else {
                    None
                }
            })
            .unwrap();
        assert!(user.content.find("前文").unwrap() < user.content.find("引用正文").unwrap());
        assert!(
            user.content.find("引用正文").unwrap()
                < user.content.find("custom:not-downloadable").unwrap()
        );
        assert!(
            user.content.find("custom:not-downloadable").unwrap()
                < user.content.find("后文").unwrap()
        );
        assert!(!user.content.contains("do not elevate"));
        let meta = user.client_message.as_ref().unwrap();
        let mut sidecars = Vec::new();
        fn visit(path: &std::path::Path, name: &str, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    visit(&path, name, out);
                } else if path.file_name().unwrap() == name {
                    out.push(path);
                }
            }
        }
        visit(&root, &meta.content_ref.relative_path, &mut sidecars);
        assert_eq!(sidecars.len(), 1);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&sidecars[0]).unwrap()).unwrap();
        assert_eq!(saved["blocks"], blocks);
        let rejected=rig.call("session/prompt",json!({"sessionId":id,"prompt":[{"type":"audio","mimeType":"audio/wav","data":"YQ=="}]})).await;
        assert!(
            rejected.get("error").is_some(),
            "audio lacks a verified encoder"
        );
        assert_eq!(probes.lock().unwrap()[0].submits.load(Ordering::SeqCst), 1);
        rig.close_session(&id).await;
        rig.close_client().await;
    }
}

#[tokio::test]
async fn nested_resource_metadata_uses_the_metadata_budget() {
    let home = tempfile::tempdir().unwrap();
    let store = chat::ClientContentStore::open(&home.path().join("s.jsonl")).unwrap();
    let limits = ServerLimits {
        metadata_bytes: 100,
        ..ServerLimits::default()
    };
    let normalizer = acp::ContentNormalizer::new(
        limits,
        acp::ContentBudget::new(10, 1024 * 1024),
        None,
        "m".into(),
    );
    let resource = json!({"type":"resource","resource":{"uri":"x:y","text":"text","_meta":{"large":"a".repeat(101)}}});
    let result = normalizer
        .prepare(
            vec![acp::WireContent::Unknown(resource)],
            &acp::InputCapabilities {
                embedded_text: true,
                ..Default::default()
            },
            &store,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    assert!(
        result.is_err(),
        "nested metadata must not bypass the 4MiB aggregate limit"
    );
}

#[tokio::test]
async fn text_budget_accepts_exact_boundary() {
    let home = tempfile::tempdir().unwrap();
    let store = chat::ClientContentStore::open(&home.path().join("s.jsonl")).unwrap();
    let limits = ServerLimits {
        text_bytes: 4,
        ..ServerLimits::default()
    };
    let normalizer = acp::ContentNormalizer::new(
        limits,
        acp::ContentBudget::new(10, 1024 * 1024),
        None,
        "m".into(),
    );
    let result = normalizer
        .prepare(
            vec![acp::WireContent::Unknown(
                json!({"type":"text","text":"1234"}),
            )],
            &Default::default(),
            &store,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    assert!(
        result.is_ok(),
        "the separator after the last block is not content"
    );
}

fn live_route(context_window: u64) -> RouteSnapshot {
    RouteSnapshot {
        route_name: "local".into(),
        model_id: "tandrio".into(),
        endpoint: EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "tandrio".into(),
            context_window,
            max_completion_tokens: 4_096,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: std::collections::BTreeMap::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn images_reach_sampler_in_their_original_position() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().to_path_buf();
        let probes = Arc::new(Mutex::new(Vec::<ScriptedProbe>::new()));
        let capture = probes.clone();
        let factory = Arc::new(
            ShellSessionFactory::new(SessionStorageLayout { root })
                .with_route(live_route(64_000))
                .with_sampler_factory(move || {
                    let (handle, probe) = scripted_handle(vec![ScriptedResponse::Events(vec![
                        SamplingEvent::Completed {
                            request_id: String::new(),
                            response: ConversationResponse::assistant("done", vec![]),
                        },
                    ])]);
                    capture.lock().unwrap().push(probe);
                    handle
                }),
        );
        let mut rig =
            AcpTestRig::start_with_factory(version, ServerLimits::default(), factory, home).await;
        let init = rig.initialize().await;
        let image_cap = match version {
            ProtocolFlavor::V1 => init
                .pointer("/result/agentCapabilities/promptCapabilities/image")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            ProtocolFlavor::V2 => init
                .pointer("/result/capabilities/session/prompt/image")
                .is_some(),
        };
        assert!(
            image_cap,
            "verified image route must advertise the actual capability: {init}"
        );
        let id = rig.open_session().await;
        let response=rig.call("session/prompt",json!({"sessionId":id,"prompt":[
            {"type":"text","text":"前"},
            {"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="},
            {"type":"resource_link","name":"参考","uri":"urn:custom:opaque"},
            {"type":"text","text":"后"}
        ]})).await;
        assert!(response.get("result").is_some(), "{response}");
        for _ in 0..100 {
            if probes.lock().unwrap()[0].submits.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let requests = probes.lock().unwrap()[0].captured_requests();
        let user = requests[0]
            .items
            .iter()
            .rev()
            .find_map(|item| {
                if let ConversationItem::User(user) = item {
                    Some(user)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(user.images.len(), 1, "image must not be silently omitted");
        assert!(
            user.content.find("前").unwrap() < user.content.find("[attached image 1]").unwrap()
        );
        assert!(
            user.content.find("[attached image 1]").unwrap()
                < user.content.find("urn:custom:opaque").unwrap()
        );
        let kinds = user.content.clone();
        assert!(kinds.find("urn:custom:opaque").unwrap() < kinds.find("后").unwrap());
        rig.close_session(&id).await;
        rig.close_client().await;
    }
}

#[tokio::test]
async fn binary_validation_and_cancel_have_no_committed_side_effects() {
    use acp::{ContentNormalizer, InputCapabilities, WireContent};
    use base64::Engine as _;
    use tokio_util::sync::CancellationToken;
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("s.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let image_store = Arc::new(chat::SessionImageStore::open(&session).unwrap());
    let budget = acp::ContentBudget::new(100, 512 * 1024 * 1024);
    let normalizer = ContentNormalizer::new(
        ServerLimits::default(),
        budget.clone(),
        Some(image_store),
        "m".into(),
    );
    let gif = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";
    let mut bomb = base64::engine::general_purpose::STANDARD
        .decode(gif)
        .unwrap();
    bomb[6..10].copy_from_slice(&[255, 255, 255, 255]);
    let bomb = base64::engine::general_purpose::STANDARD.encode(bomb);
    let caps = InputCapabilities {
        images: true,
        embedded_text: true,
        embedded_images: true,
        audio: false,
    };
    let cases = vec![
        json!({"type":"image","mimeType":"image/png","data":gif}),
        json!({"type":"image","mimeType":"image/gif","data":"bad%base64"}),
        json!({"type":"image","mimeType":"image/gif","data":bomb}),
        json!({"type":"image","mimeType":"image/gif"}),
        json!({"type":"resource","resource":{"uri":"x:y","blob":"YQ==","mimeType":"application/octet-stream"}}),
    ];
    for block in cases {
        assert!(normalizer
            .prepare(
                vec![WireContent::Unknown(block)],
                &caps,
                &store,
                CancellationToken::new()
            )
            .await
            .is_err());
        assert_eq!(budget.snapshot().bytes, 0);
    }
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(normalizer
        .prepare(
            vec![WireContent::Unknown(
                json!({"type":"text","text":"never insert"})
            )],
            &caps,
            &store,
            cancel
        )
        .await
        .is_err());
    assert!(!home.path().join("s.jsonl.client").exists());
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn unsupported_later_blocks_are_rejected_before_image_storage() {
    use acp::{ContentNormalizer, InputCapabilities, ProtocolError, WireContent};
    use tokio_util::sync::CancellationToken;

    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("s.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let image_store = Arc::new(chat::SessionImageStore::open(&session).unwrap());
    // Keep the opened directory handle, but remove the empty directory. An
    // attempted image write must then fail, making the order observable without
    // relying on a cleanup that could hide a prior write.
    std::fs::remove_dir(chat::image_dir_for(&session)).unwrap();
    let budget = acp::ContentBudget::new(100, 512 * 1024 * 1024);
    let normalizer = ContentNormalizer::new(
        ServerLimits::default(),
        budget.clone(),
        Some(image_store),
        "m".into(),
    );
    let caps = InputCapabilities {
        images: true,
        embedded_text: true,
        embedded_images: true,
        audio: false,
    };
    let image = json!({"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="});
    let storage_error = normalizer
        .prepare(
            vec![WireContent::Unknown(image.clone())],
            &caps,
            &store,
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("the removed storage directory must reject image creation");
    assert_eq!(storage_error.code, ProtocolError::INTERNAL_ERROR);
    assert_eq!(budget.snapshot().items, 0);
    assert_eq!(budget.snapshot().bytes, 0);

    for later in [
        json!({"type":"audio","mimeType":"audio/wav","data":"YQ=="}),
        json!({"type":"resource","resource":{"uri":"x:y","blob":"YQ==","mimeType":"application/octet-stream"}}),
    ] {
        let error = normalizer
            .prepare(
                vec![
                    WireContent::Unknown(image.clone()),
                    WireContent::Unknown(later),
                ],
                &caps,
                &store,
                CancellationToken::new(),
            )
            .await
            .err()
            .expect("unsupported content must be rejected");
        assert_eq!(error.code, ProtocolError::INVALID_PARAMS);
        assert_eq!(budget.snapshot().items, 0);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}

#[tokio::test]
async fn typed_unsupported_blocks_are_rejected_before_image_storage() {
    use acp::{ContentNormalizer, InputCapabilities, ProtocolError, WireContent};
    use agent_client_protocol::schema::{v1, v2};
    use tokio_util::sync::CancellationToken;

    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("typed.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let image_store = Arc::new(chat::SessionImageStore::open(&session).unwrap());
    std::fs::remove_dir(chat::image_dir_for(&session)).unwrap();
    let budget = acp::ContentBudget::new(100, 512 * 1024 * 1024);
    let normalizer = ContentNormalizer::new(
        ServerLimits::default(),
        budget.clone(),
        Some(image_store),
        "typed".into(),
    );
    let caps = InputCapabilities {
        images: true,
        embedded_text: false,
        embedded_images: true,
        audio: false,
    };
    let image = json!({"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="});
    for version in [1, 2] {
        let typed_image = if version == 1 {
            WireContent::V1(serde_json::from_value::<v1::ContentBlock>(image.clone()).unwrap())
        } else {
            WireContent::V2(serde_json::from_value::<v2::ContentBlock>(image.clone()).unwrap())
        };
        let storage_error = normalizer
            .prepare(vec![typed_image], &caps, &store, CancellationToken::new())
            .await
            .err()
            .expect("the removed storage directory must reject image creation");
        assert_eq!(storage_error.code, ProtocolError::INTERNAL_ERROR);
        assert_eq!(budget.snapshot().items, 0);
        assert_eq!(budget.snapshot().bytes, 0);

        for (later, expected) in [
            (
                json!({"type":"audio","mimeType":"audio/wav","data":"YQ=="}),
                "audio is not supported by the selected API encoder",
            ),
            (
                json!({"type":"resource","resource":{"uri":"x:y","text":"synthetic"}}),
                "embedded text is not supported by this model",
            ),
        ] {
            let blocks = if version == 1 {
                vec![
                    WireContent::V1(
                        serde_json::from_value::<v1::ContentBlock>(image.clone()).unwrap(),
                    ),
                    WireContent::V1(serde_json::from_value::<v1::ContentBlock>(later).unwrap()),
                ]
            } else {
                vec![
                    WireContent::V2(
                        serde_json::from_value::<v2::ContentBlock>(image.clone()).unwrap(),
                    ),
                    WireContent::V2(serde_json::from_value::<v2::ContentBlock>(later).unwrap()),
                ]
            };
            let error = normalizer
                .prepare(blocks, &caps, &store, CancellationToken::new())
                .await
                .err()
                .expect("typed unsupported content must be rejected");
            assert_eq!(error.code, ProtocolError::INVALID_PARAMS);
            assert_eq!(error.message, expected);
            assert_eq!(budget.snapshot().items, 0);
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }
}

#[tokio::test]
async fn excessive_typed_images_are_rejected_before_image_storage() {
    use acp::{ContentNormalizer, InputCapabilities, ProtocolError, WireContent};
    use agent_client_protocol::schema::{v1, v2};
    use tokio_util::sync::CancellationToken;

    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("image-limit.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let image_store = Arc::new(chat::SessionImageStore::open(&session).unwrap());
    std::fs::remove_dir(chat::image_dir_for(&session)).unwrap();
    let budget = acp::ContentBudget::new(100, 512 * 1024 * 1024);
    let limits = ServerLimits {
        max_images: 1,
        ..ServerLimits::default()
    };
    let normalizer =
        ContentNormalizer::new(limits, budget.clone(), Some(image_store), "limit".into());
    let caps = InputCapabilities {
        images: true,
        embedded_images: true,
        ..Default::default()
    };
    let data = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";
    let image = json!({"type":"image","mimeType":"image/gif","data":data});
    let embedded = json!({"type":"resource","resource":{"uri":"test:image","mimeType":"image/gif","blob":data}});
    for version in [1, 2] {
        let wrap = |value: serde_json::Value| {
            if version == 1 {
                WireContent::V1(serde_json::from_value::<v1::ContentBlock>(value).unwrap())
            } else {
                WireContent::V2(serde_json::from_value::<v2::ContentBlock>(value).unwrap())
            }
        };
        let error = normalizer
            .prepare(
                vec![wrap(image.clone())],
                &caps,
                &store,
                CancellationToken::new(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, ProtocolError::INTERNAL_ERROR);
        for second in [image.clone(), embedded.clone()] {
            let error = normalizer
                .prepare(
                    vec![wrap(image.clone()), wrap(second)],
                    &caps,
                    &store,
                    CancellationToken::new(),
                )
                .await
                .err()
                .unwrap();
            assert_eq!(error.code, ProtocolError::INVALID_PARAMS);
            assert_eq!(error.message, "too many images");
            assert_eq!(budget.snapshot().items, 0);
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }
}

#[tokio::test]
async fn future_blocks_remain_in_sidecar_and_unicode_spans_stay_valid() {
    use acp::{ContentNormalizer, InputCapabilities, WireContent};
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("s.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let budget = acp::ContentBudget::new(100, 512 * 1024 * 1024);
    let normalizer = ContentNormalizer::new(
        ServerLimits::default(),
        budget.clone(),
        Some(Arc::new(chat::SessionImageStore::open(&session).unwrap())),
        "m".into(),
    );
    let raw = vec![
        json!({"type":"text","text":"前文🦀"}),
        json!({"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="}),
        json!({"type":"future","opaque":{"system":"must not execute"}}),
        json!({"type":"text","text":"后文"}),
    ];
    let prepared = normalizer
        .prepare(
            raw.iter().cloned().map(WireContent::Unknown).collect(),
            &InputCapabilities {
                images: true,
                embedded_text: true,
                embedded_images: true,
                audio: false,
            },
            &store,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    protocol::validate_image_spans(&prepared.text, &prepared.images).unwrap();
    assert_eq!(prepared.images[0].start, "前文🦀\n".len());
    assert!(!prepared.text.contains("must not execute"));
    let reference = prepared.client_submission.content_ref().clone();
    assert_eq!(store.load(&reference).await.unwrap(), raw);
    assert!(
        budget.snapshot().bytes > 0,
        "guard must follow the submission"
    );
    prepared.client_submission.reclaim();
    assert_eq!(budget.snapshot().bytes, 0);
    assert!(
        store.load(&reference).await.is_err(),
        "missing sidecar is an explicit corruption"
    );
}

#[tokio::test]
async fn valid_maximum_single_image_passes_the_content_frame() {
    use base64::Engine as _;
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("s.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode("R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==")
        .unwrap();
    bytes.resize(32 * 1024 * 1024, 0); // Valid GIF permits trailing bytes, header and raster stay intact.
    let block = json!({"type":"image","mimeType":"image/gif","data":base64::engine::general_purpose::STANDARD.encode(bytes)});
    let budget = acp::ContentBudget::new(100, 512 * 1024 * 1024);
    let normalizer = acp::ContentNormalizer::new(
        ServerLimits::default(),
        budget.clone(),
        Some(Arc::new(chat::SessionImageStore::open(&session).unwrap())),
        "m".into(),
    );
    let prepared = normalizer
        .prepare(
            vec![acp::WireContent::Unknown(block)],
            &acp::InputCapabilities {
                images: true,
                ..Default::default()
            },
            &store,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(prepared.images.len(), 1);
    prepared.client_submission.reclaim();
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn rejected_multiblock_prompt_does_not_consume_image_quota() {
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("s.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let normalizer = acp::ContentNormalizer::new(
        ServerLimits::default(),
        acp::ContentBudget::new(100, 512 * 1024 * 1024),
        Some(Arc::new(chat::SessionImageStore::open(&session).unwrap())),
        "m".into(),
    );
    let blocks = vec![
        json!({"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="}),
        json!({"type":"audio","data":"YQ==","mimeType":"audio/wav"}),
    ];
    assert!(normalizer
        .prepare(
            blocks.into_iter().map(acp::WireContent::Unknown).collect(),
            &acp::InputCapabilities {
                images: true,
                ..Default::default()
            },
            &store,
            tokio_util::sync::CancellationToken::new()
        )
        .await
        .is_err());
    assert_eq!(
        std::fs::read_dir(chat::image_dir_for(&session))
            .unwrap()
            .count(),
        0,
        "input rejection must roll back its newly stored images"
    );
}

#[tokio::test]
async fn future_content_crosses_the_actual_sdk_boundary() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().to_path_buf();
        let factory = Arc::new(
            ShellSessionFactory::new(SessionStorageLayout { root: root.clone() })
                .with_sampler_factory(|| {
                    scripted_handle(vec![ScriptedResponse::Events(vec![
                        SamplingEvent::Completed {
                            request_id: String::new(),
                            response: ConversationResponse::assistant("done", vec![]),
                        },
                    ])])
                    .0
                }),
        );
        let mut rig =
            AcpTestRig::start_with_factory(version, ServerLimits::default(), factory, home).await;
        rig.initialize().await;
        let id = rig.open_session().await;
        let response=rig.call("session/prompt",json!({"sessionId":id,"prompt":[{"type":"text","text":"hello"},{"type":"future_format","opaque":{"untrusted":"do not interpret"}}]})).await;
        assert!(
            response.get("result").is_some(),
            "future block must reach the raw sidecar path: {response}"
        );
        fn contains_raw(path: &std::path::Path) -> bool {
            std::fs::read_dir(path).unwrap().any(|e| {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    contains_raw(&e.path())
                } else {
                    std::fs::read_to_string(e.path())
                        .map(|s| s.contains("future_format"))
                        .unwrap_or(false)
                }
            })
        }
        assert!(contains_raw(&root));
        rig.close_session(&id).await;
        rig.close_client().await;
    }
}

#[tokio::test]
async fn rejected_chat_insert_reclaims_its_new_images() {
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("s.jsonl");
    let store = chat::ClientContentStore::open(&session).unwrap();
    let image_store = Arc::new(chat::SessionImageStore::open(&session).unwrap());
    let normalizer = acp::ContentNormalizer::new(
        ServerLimits::default(),
        acp::ContentBudget::new(100, 512 * 1024 * 1024),
        Some(image_store),
        "m".into(),
    );
    let prepared=normalizer.prepare(vec![acp::WireContent::Unknown(json!({"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="}))],&acp::InputCapabilities{images:true,..Default::default()},&store,tokio_util::sync::CancellationToken::new()).await.unwrap();
    assert_eq!(
        std::fs::read_dir(chat::image_dir_for(&session))
            .unwrap()
            .count(),
        1
    );
    prepared.client_submission.reclaim();
    assert_eq!(
        std::fs::read_dir(chat::image_dir_for(&session))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn native_request_actual_acp_sampler_capture_owns_shared_connection_storage() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let probes = Arc::new(Mutex::new(Vec::<ScriptedProbe>::new()));
        let capture = probes.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let script_started = started.clone();
        let script_release = release.clone();
        let factory = Arc::new(
            ShellSessionFactory::new(SessionStorageLayout {
                root: home.path().to_owned(),
            })
            .with_sampler_factory(move || {
                let (handle, probe) = scripted_handle(vec![ScriptedResponse::Gated {
                    started: script_started.clone(),
                    release: script_release.clone(),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("done", vec![]),
                    }],
                }]);
                capture.lock().unwrap().push(probe);
                handle
            }),
        );
        let mut rig =
            AcpTestRig::start_with_factory(version, ServerLimits::default(), factory, home).await;
        rig.initialize().await;
        let id = rig.open_session().await;
        let body = "actual ACP request body".repeat(128);
        let call = rig
            .begin_call(
                "session/prompt",
                json!({"sessionId":id,"prompt":[{"type":"text","text":body}]}),
            )
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        release.notify_one();
        let response = rig.wait_id(&call).await;
        assert!(response.get("result").is_some(), "{response}");
        let captured = probes.lock().unwrap()[0].captured_requests();
        assert_eq!(captured.len(), 1);
        let request = captured[0].clone();
        let budget = request
            .budget()
            .expect("actual ACP sampler request uses connection ledger")
            .clone();
        assert!(std::ptr::eq(
            request.items.as_ptr(),
            captured[0].items.as_ptr()
        ));
        assert!(request
            .items
            .iter()
            .any(|item| matches!(item,ConversationItem::User(u) if u.content==body)));
        let close = rig.call("session/close", json!({"sessionId":id})).await;
        assert!(close.get("result").is_some(), "{close}");
        drop(captured);
        probes.lock().unwrap()[0].requests.lock().unwrap().clear();
        let before = budget.snapshot();
        assert!(
            before.bytes >= body.len(),
            "escaped actual request stays paid after real ACP close"
        );
        drop(request);
        let after = budget.snapshot();
        assert!(after.bytes<before.bytes,"last actual request owner must release its own allocation: before={before:?} after={after:?}");
        assert!(after.items < before.items);
        rig.close_client().await;
    }
}
