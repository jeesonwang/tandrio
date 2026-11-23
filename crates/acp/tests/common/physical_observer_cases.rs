use super::physical_observer::*;
use futures::io::AsyncWrite;
use futures::{executor::block_on, io::AsyncWriteExt};
use serde_json::json;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

struct Fixture {
    max_write: usize,
    pending_flush: bool,
    fail_flush: bool,
}
impl AsyncWrite for Fixture {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.max_write == usize::MAX {
            return Poll::Ready(Err(io::Error::other("fixture write failure")));
        }
        if self.max_write == usize::MAX - 1 {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(Ok(bytes.len().min(self.max_write)))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending_flush {
            self.pending_flush = false;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if self.fail_flush {
            return Poll::Ready(Err(io::Error::other("fixture flush failure")));
        }
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[test]
fn only_complete_successful_flush_binds_typed_id_and_connection() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 3,
        pending_flush: true,
        fail_flush: false,
    });
    block_on(
        writer.write_all(br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file","params":{}}"#),
    )
    .unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(Pin::new(&mut writer).poll_flush(&mut cx).is_pending());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!("7")));
    assert!(!observer.observed(
        acp::ConnectionId::fresh(),
        1,
        "fs/read_text_file",
        &json!(7)
    ));
    assert!(!observer.observed(connection, 2, "fs/read_text_file", &json!(7)));
    assert!(!observer.observed(connection, 1, "fs/write_text_file", &json!(7)));
}

#[test]
fn failed_flush_does_not_certify_request() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: true,
        fail_flush: true,
    });
    block_on(
        writer.write_all(br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file","params":{}}"#),
    )
    .unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(Pin::new(&mut writer).poll_flush(&mut cx).is_pending());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    assert!(block_on(writer.flush()).is_err());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
}

#[test]
fn incomplete_oversize_or_duplicate_frames_do_not_certify() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut incomplete = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    block_on(incomplete.write_all(br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#))
        .unwrap();
    assert!(block_on(incomplete.flush()).is_err());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));

    let observer = Observer::new(connection, 1);
    let mut oversized = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    assert!(block_on(oversized.write_all(&vec![b'x'; MAX_FRAME + 1])).is_err());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));

    let observer = Observer::new(connection, 1);
    let mut duplicate = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    let batch = br#"[{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"},{"jsonrpc":"2.0","id":7,"method":"fs/write_text_file"}]"#;
    block_on(duplicate.write_all(batch)).unwrap();
    block_on(duplicate.write_all(b"\n")).unwrap();
    block_on(duplicate.flush()).unwrap();
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    assert!(!observer.observed(connection, 1, "fs/write_text_file", &json!(7)));
}

#[test]
fn dropping_before_flush_never_certifies() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: true,
        fail_flush: false,
    });
    block_on(writer.write_all(br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#))
        .unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(Pin::new(&mut writer).poll_flush(&mut cx).is_pending());
    drop(writer);
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
}

#[test]
fn batch_distinct_ids_are_bound_and_observation_limit_fails_closed() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    let batch = br#"[{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"},{"jsonrpc":"2.0","id":8,"method":"fs/write_text_file"}]"#;
    block_on(writer.write_all(batch)).unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    assert!(observer.observed(connection, 1, "fs/write_text_file", &json!(8)));
    let ids = (0..MAX_OBSERVATIONS)
        .map(|i| json!({"jsonrpc":"2.0","id":i+100,"method":"fs/read_text_file"}))
        .collect::<Vec<_>>();
    let mut data = serde_json::to_vec(&ids).unwrap();
    data.push(b'\n');
    block_on(writer.write_all(&data)).unwrap();
    assert!(block_on(writer.flush()).is_err());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(100)));
}

#[test]
fn failure_after_a_confirmed_frame_invalidates_shared_observations() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    let frame = br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#;
    block_on(writer.write_all(frame)).unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    block_on(writer.write_all(frame)).unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    writer.inner_mut_for_test().fail_flush = true;
    assert!(block_on(writer.flush()).is_err());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
}

#[test]
fn oversized_second_frame_invalidates_shared_observations() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    block_on(writer.write_all(br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#))
        .unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    assert!(block_on(writer.write_all(&vec![b'x'; MAX_FRAME + 1])).is_err());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
}

#[test]
fn zero_write_after_confirmed_frame_invalidates_shared_observations() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    let frame = br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#;
    block_on(writer.write_all(frame)).unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    writer.inner_mut_for_test().max_write = 0;
    assert!(block_on(writer.write_all(frame)).is_err());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
}

#[test]
fn dropping_unflushed_duplicate_invalidates_previous_observation() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    let frame = br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#;
    block_on(writer.write_all(frame)).unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    block_on(writer.write_all(frame)).unwrap();
    drop(writer);
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
}

#[test]
fn failed_write_after_confirmed_frame_invalidates_shared_observations() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    let frame = br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#;
    block_on(writer.write_all(frame)).unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    writer.inner_mut_for_test().max_write = usize::MAX;
    assert!(block_on(writer.write_all(frame)).is_err());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
}

#[test]
fn pending_duplicate_frame_does_not_match_prior_observation() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    let frame = br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#;
    block_on(writer.write_all(frame)).unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    block_on(writer.write_all(frame)).unwrap();
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    block_on(writer.write_all(b"\n")).unwrap();
    writer.inner_mut_for_test().pending_flush = true;
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(Pin::new(&mut writer).poll_flush(&mut cx).is_pending());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    block_on(writer.flush()).unwrap();
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
}

#[test]
fn pending_distinct_frame_temporarily_hides_prior_observation() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    let first = br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#;
    let second = br#"{"jsonrpc":"2.0","id":8,"method":"fs/write_text_file"}"#;
    block_on(writer.write_all(first)).unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    block_on(writer.write_all(second)).unwrap();
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    assert!(observer.observed(connection, 1, "fs/write_text_file", &json!(8)));
}

#[test]
fn pending_write_without_accepted_bytes_blocks_prior_and_drop_invalidates() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let mut writer = observer.writer(Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    });
    let first = br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#;
    let second = br#"{"jsonrpc":"2.0","id":8,"method":"fs/write_text_file"}"#;
    block_on(writer.write_all(first)).unwrap();
    block_on(writer.write_all(b"\n")).unwrap();
    block_on(writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    writer.inner_mut_for_test().max_write = usize::MAX - 1;
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(Pin::new(&mut writer)
        .poll_write(&mut cx, second)
        .is_pending());
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    drop(writer);
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
}

#[test]
fn one_pending_writer_hides_all_observations_until_every_writer_settles() {
    let connection = acp::ConnectionId::fresh();
    let observer = Observer::new(connection, 1);
    let fixture = || Fixture {
        max_write: 1024,
        pending_flush: false,
        fail_flush: false,
    };
    let mut first_writer = observer.writer(fixture());
    let mut second_writer = observer.writer(fixture());
    let prior = br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file"}"#;
    let first = br#"{"jsonrpc":"2.0","id":8,"method":"fs/write_text_file"}"#;
    let second = br#"{"jsonrpc":"2.0","id":9,"method":"fs/read_text_file"}"#;
    block_on(first_writer.write_all(prior)).unwrap();
    block_on(first_writer.write_all(b"\n")).unwrap();
    block_on(first_writer.flush()).unwrap();
    block_on(first_writer.write_all(first)).unwrap();
    block_on(first_writer.write_all(b"\n")).unwrap();
    block_on(second_writer.write_all(second)).unwrap();
    block_on(second_writer.write_all(b"\n")).unwrap();
    block_on(second_writer.flush()).unwrap();
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    assert!(!observer.observed(connection, 1, "fs/read_text_file", &json!(9)));
    block_on(first_writer.flush()).unwrap();
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(7)));
    assert!(observer.observed(connection, 1, "fs/write_text_file", &json!(8)));
    assert!(observer.observed(connection, 1, "fs/read_text_file", &json!(9)));
}
