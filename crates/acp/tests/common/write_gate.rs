//! Pause only the selected physical frame; startup traffic can drain.

pub struct FinalGate {
    pub idle: bool,
    pub text: Option<&'static str>,
    pub update: Option<&'static str>,
    pub blocked: std::sync::atomic::AtomicBool,
    pub failed: std::sync::atomic::AtomicBool,
    pub entered: tokio::sync::Notify,
    pub waker: futures::task::AtomicWaker,
}
pub struct ResponseWriter<W> {
    pub writer: W,
    pub gate: std::sync::Arc<FinalGate>,
}
impl<W: futures::io::AsyncWrite + Unpin> futures::io::AsyncWrite for ResponseWriter<W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.gate.waker.register(cx.waker());
        if self.gate.failed.load(std::sync::atomic::Ordering::SeqCst) {
            return std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "actual writer failed",
            )));
        }
        if self.gate.blocked.load(std::sync::atomic::Ordering::SeqCst)
            && self.gate.text.is_none_or(|text| {
                bytes
                    .windows(text.len())
                    .any(|part| part == text.as_bytes())
            })
            && serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|v| {
                if let Some(update) = self.gate.update {
                    v["params"]["update"]["sessionUpdate"] == update
                } else if self.gate.idle {
                    v["params"]["update"]["sessionUpdate"] == "state_update"
                        && v["params"]["update"]["state"] == "idle"
                } else {
                    v["id"] == "held-final"
                        || v.as_array().is_some_and(|entries| {
                            entries.iter().any(|entry| entry["id"] == "held-final")
                        })
                }
            })
        {
            self.gate.entered.notify_one();
            return std::task::Poll::Pending;
        }
        std::pin::Pin::new(&mut self.writer).poll_write(cx, bytes)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_flush(cx)
    }
    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_close(cx)
    }
}
