//! Identify the actual final content owner after a real session closes.
//!
//! This complements the existing zero-balance assertion; it does not weaken it
//! or infer a leak solely from the numerical balance.

use std::sync::Arc;

use acp::ProtocolFlavor;
use serde_json::json;
use std::time::Duration;

use crate::common;

use common::runtime::AcpTestRig;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_session_preview_credit_follows_last_actual_reader() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = AcpTestRig::start(flavor).await;
        let init = rig.initialize().await;
        assert_eq!(init["result"]["protocolVersion"], flavor.version());
        let init_ticket = rig.response_ticket("init-1").await;
        rig.written(init_ticket)
            .await
            .expect("initialize physically written");
        rig.begin_call_id(
            "owner-new",
            "session/new",
            json!({
                "cwd": rig.cwd(), "mcpServers": []
            }),
        )
        .await;
        let opened = rig.wait_id("owner-new").await;
        let id = opened["result"]["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned();
        let new_ticket = rig.response_ticket("owner-new").await;
        rig.written(new_ticket)
            .await
            .expect("new physically written");
        let gateway = rig.gateway();
        let lifecycle = gateway.lifecycle();
        let cell = lifecycle.session(&id).expect("actual resident session");
        let actor_mailbox = cell.handle().actor_exit_probe();
        let running = cell
            .handle()
            .submit_prompt("running".into())
            .expect("submit running prompt");
        tokio::time::timeout(Duration::from_secs(3), running.accepted)
            .await
            .expect("running prompt acceptance timed out")
            .expect("running prompt acceptance channel closed")
            .expect("running prompt was rejected");
        let (queued_done, _queued_result) = tokio::sync::oneshot::channel();
        cell.handle().send(shell::SessionCommand::Prompt {
            prompt_id: "retained-preview".into(),
            text: "queued preview survives close".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to: queued_done,
            accepted_to: None,
            client_submission: None,
        });
        let preview = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let preview = cell.handle().queued_previews();
                if preview
                    .iter()
                    .any(|row| row == "queued preview survives close")
                {
                    break preview;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("queued paid preview was not published");
        let expected = std::mem::size_of::<shell::QueuePreviews>()
            + 2 * std::mem::size_of::<usize>()
            + preview
                .iter()
                .map(|row| std::mem::size_of::<String>() + row.len())
                .sum::<usize>();
        assert!(
            Arc::ptr_eq(&preview, &cell.handle().queued_previews()),
            "the hub owns the same paid snapshot"
        );

        // This is the same direct cell close used by the existing connection
        // test. It stops the actor and history writer but does not remove the
        // cell from the lifecycle table.
        cell.close().await.expect("confirmed direct close");
        println!(
            "{flavor:?} mailbox closed at direct close return: {}",
            actor_mailbox.exited()
        );
        // A closed mailbox is a real lifecycle observation, not an actor join.
        // Keep the separate physical actor-join requirement open.
        tokio::time::timeout(Duration::from_secs(3), async {
            while !actor_mailbox.exited() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual actor mailbox did not close");
        assert!(lifecycle.session(&id).is_some());
        let closed_preview = cell.handle().queued_previews();
        assert!(
            closed_preview.is_empty(),
            "closed hub publishes its shared empty sentinel"
        );
        assert!(
            !Arc::ptr_eq(&preview, &closed_preview),
            "the retained paid snapshot remains a distinct owner"
        );
        drop(closed_preview);
        assert_eq!(
            rig.content_bytes(),
            expected + rig.writer_idle_bytes(),
            "{flavor:?}: direct close retains the reader's paid snapshot"
        );

        // The lifecycle close removes the resident table owner; this test keeps
        // the original cell and one exact snapshot reader to isolate their drops.
        lifecycle
            .close(&id)
            .await
            .expect("confirmed lifecycle close");
        assert!(lifecycle.session(&id).is_none());
        assert_eq!(rig.session_count(), 0);
        drop(cell);
        tokio::time::timeout(Duration::from_secs(3), async {
            while Arc::strong_count(&preview) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("other actual preview owners did not retire");
        assert_eq!(
            Arc::strong_count(&preview),
            1,
            "{flavor:?}: final preview reader"
        );
        assert_eq!(
            rig.content_bytes(),
            expected + rig.writer_idle_bytes(),
            "{flavor:?}: reader still owns allocation"
        );
        drop(preview);
        assert_eq!(
            rig.content_bytes(),
            rig.writer_idle_bytes(),
            "{flavor:?}: last actual owner dropped"
        );
        rig.close_client().await;
        rig.join_agent().await;
        assert_eq!(rig.content_bytes(), 0);
    }
}
