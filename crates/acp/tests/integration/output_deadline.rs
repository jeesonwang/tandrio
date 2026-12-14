use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use acp::{GatedWrite, SdkTransportControl};
use agent_client_protocol::{AdmitKind, FlushAccount};
use futures::io::{AsyncWrite, AsyncWriteExt};

struct SlowProgress {
    next: Pin<Box<tokio::time::Sleep>>,
    written: Arc<AtomicUsize>,
}

impl AsyncWrite for SlowProgress {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.next.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        let count = bytes.len().min(1);
        self.written.fetch_add(count, Ordering::SeqCst);
        self.next
            .as_mut()
            .reset(tokio::time::Instant::now() + Duration::from_secs(1));
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(start_paused = true)]
async fn written_waits_for_a_frame_that_keeps_making_physical_progress() {
    let control = SdkTransportControl::new(1024);
    let hook = control.hook();
    hook.admit(AdmitKind::Notification, 12).unwrap();
    let ticket = control.notification_ticket().unwrap();
    let progress = Arc::new(AtomicUsize::new(0));
    let writer = SlowProgress {
        next: Box::pin(tokio::time::sleep(Duration::from_secs(1))),
        written: progress.clone(),
    };
    let mut output = GatedWrite::new(writer, control.clone());
    let send = tokio::spawn(async move {
        output.write_all(b"hello world!").await.unwrap();
        output.flush().await.unwrap();
        // This test models the SDK's callback only after the entire physical
        // frame has actually been flushed.
        hook.flushed(&FlushAccount {
            notifications: 1,
            ..FlushAccount::default()
        });
    });
    let result = control.written(ticket).await;
    let at_barrier = progress.load(Ordering::SeqCst);
    send.await.unwrap();
    assert_eq!(progress.load(Ordering::SeqCst), 12);
    assert!(control.ticket_flush(ticket).is_some());
    assert!(
        result.is_ok(),
        "the write barrier failed after {at_barrier} progressing bytes: {result:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn written_timeout_keeps_the_unconfirmed_ticket_until_a_real_flush() {
    let control = SdkTransportControl::new(1024);
    let hook = control.hook();
    hook.admit(AdmitKind::Notification, 1).unwrap();
    let ticket = control.notification_ticket().unwrap();
    let result = control.written(ticket).await;
    assert!(
        result.is_err(),
        "a writer without progress must still time out"
    );
    assert!(
        control.ticket_flush(ticket).is_none(),
        "timeout is not a write receipt"
    );
    hook.flushed(&FlushAccount {
        notifications: 1,
        ..FlushAccount::default()
    });
    assert!(
        control.written(ticket).await.is_ok(),
        "the same ticket must remain observable after its real flush"
    );
}
