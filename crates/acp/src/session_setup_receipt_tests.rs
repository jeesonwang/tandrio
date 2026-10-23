use super::*;

// The actor receives config_snapshot, but its caller is dropped at the first
// Pending. Only the lifecycle's retained setup may keep mutation authority.
#[tokio::test]
async fn setup_config_future_drop_keeps_real_authority_and_close_reuses_it() {
    for version in [1, 2] {
        for method in ["new", "resume", "load", "fork"] {
            let (home, gateway, source, driver, _client) = fixture_for(version).await;
            let lifecycle = gateway.lifecycle();
            let source_id = source.native_id();
            if matches!(method, "resume" | "load") {
                lifecycle.close(&source_id).await.unwrap();
            }
            let response = lifecycle.setup_response(None);
            let bindings = gateway.inner.bindings(home.path().into()).unwrap();
            let start = gateway.inner.start_for(bindings.workspace.clone());
            let setup = match method {
                "new" => {
                    lifecycle
                        .create_for_response(start, bindings, &response)
                        .await
                }
                "fork" => {
                    lifecycle
                        .fork_for_response(&source_id, start, bindings, &response)
                        .await
                }
                "load" => {
                    lifecycle
                        .load_with_response(&source_id, start, bindings, Some(&response))
                        .await
                }
                _ => {
                    lifecycle
                        .resume_with_response(&source_id, start, bindings, Some(&response))
                        .await
                }
            }
            .unwrap();
            let id = setup.session.handle.session_id();
            let cell = lifecycle.session(&id).unwrap();
            let mut config = Box::pin(cell.config_view());
            assert!(
                futures::poll!(&mut config).is_pending(),
                "real actor config request must be in flight"
            );
            drop(config);
            assert!(
                lifecycle.close(&id).await.is_err(),
                "active setup must not race close"
            );
            drop(setup);
            drop(response);
            assert!(
                cell.enter_mutation().is_err(),
                "v{version} {method}: config future Drop released the actual lifecycle guard"
            );
            assert!(
                cell.try_begin().is_err(),
                "v{version} {method}: next actor turn was admitted"
            );
            lifecycle
                .close(&id)
                .await
                .expect("close must reuse the retained operation authority after Drop");
            assert!(lifecycle.session(&id).is_none());
            assert!(
                cell.handle().config_snapshot().await.is_err(),
                "confirmed close must stop the actual actor"
            );
            if id != source_id {
                lifecycle.close(&source_id).await.unwrap();
            }
            driver.abort();
        }
    }
}

#[tokio::test]
async fn internal_recreate_has_no_unfulfillable_rpc_receipt() {
    for version in [1, 2] {
        let (_home, gateway, source, driver, _client) = fixture_for(version).await;
        let lifecycle = gateway.lifecycle();
        let origin = lifecycle.origin(&source.native_id()).unwrap();
        let recreated = lifecycle.recreate(origin).await.unwrap();
        assert!(
            recreated.receipt.is_none(),
            "internal recreation has no RPC terminal response"
        );
        let id = recreated.session.handle.session_id();
        let cell = lifecycle.session(&id).unwrap();
        drop(recreated);
        let mutation = cell
            .enter_mutation()
            .expect("internal setup must not wait for an RPC that never exists");
        drop(mutation);
        lifecycle.close(&id).await.unwrap();
        lifecycle.close(&source.native_id()).await.unwrap();
        driver.abort();
    }
}
