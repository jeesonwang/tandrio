use std::time::Duration;

/// Default server budgets for one ACP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerLimits {
    pub frame_bytes: usize,
    pub text_bytes: usize,
    pub metadata_bytes: usize,
    pub max_blocks: usize,
    pub image_raw_bytes: usize,
    pub attachment_raw_bytes: usize,
    pub max_images: usize,
    pub resident_sessions: usize,
    pub parallel_foreground_turns: usize,
    pub outbound_items: usize,
    pub outbound_bytes: usize,
    pub outbound_reserved_items: usize,
    pub outbound_reserved_bytes: usize,
    pub permissions_per_session: usize,
    pub reverse_rpcs_per_connection: usize,
    pub content_resource_bytes: usize,
    pub short_rpc: Duration,
    pub output_idle: Duration,
    pub cleanup_soft: Duration,
    pub cleanup_hard: Duration,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            frame_bytes: 128 * 1024 * 1024,
            text_bytes: 2 * 1024 * 1024,
            metadata_bytes: 4 * 1024 * 1024,
            max_blocks: 256,
            image_raw_bytes: 32 * 1024 * 1024,
            attachment_raw_bytes: 64 * 1024 * 1024,
            max_images: 20,
            resident_sessions: 16,
            parallel_foreground_turns: 4,
            outbound_items: 1024,
            outbound_bytes: 128 * 1024 * 1024,
            outbound_reserved_items: 32,
            outbound_reserved_bytes: 256 * 1024,
            permissions_per_session: 16,
            reverse_rpcs_per_connection: 64,
            content_resource_bytes: 512 * 1024 * 1024,
            short_rpc: Duration::from_secs(30),
            output_idle: Duration::from_secs(30),
            cleanup_soft: Duration::from_secs(5),
            cleanup_hard: Duration::from_secs(30),
        }
    }
}
