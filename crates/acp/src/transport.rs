//! Connection ids and the ordered outbox. Quota stays until the SDK flushes.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::{AdmitKind, FlushAccount, SharedBudgetHook, TransportBudgetHook};
use protocol::ExecutionOwner;
use serde_json::Value;

use crate::error::{AcpResult, ProtocolError};
use crate::limits::ServerLimits;
use crate::sdk_transport::{SdkTransportControl, WriteTicket};

static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Opaque id for one ACP connection.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ConnectionId(u64);

impl ConnectionId {
    pub fn fresh() -> Self {
        Self(NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn raw(self) -> u64 {
        self.0
    }
}

/// Opaque id for one in-flight RPC. Cross-task code carries this, not a responder.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct RpcToken(u64);

impl RpcToken {
    pub fn fresh() -> Self {
        Self(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed))
    }
}

/// Who owns a registered resource. The execution id is the session, not a wire id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceOwner {
    pub connection: ConnectionId,
    pub execution: ExecutionOwner,
}

impl ResourceOwner {
    pub(crate) fn key(&self) -> String {
        format!("{}:{}", self.connection.raw(), self.execution.session_id)
    }
}

/// Known client methods the agent may call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientMethod {
    RequestPermission,
    ReadTextFile,
    WriteTextFile,
    CreateTerminal,
    TerminalOutput,
    ReleaseTerminal,
    WaitForTerminalExit,
    KillTerminal,
    CreateElicitation,
}

impl ClientMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RequestPermission => "session/request_permission",
            Self::ReadTextFile => "fs/read_text_file",
            Self::WriteTextFile => "fs/write_text_file",
            Self::CreateTerminal => "terminal/create",
            Self::TerminalOutput => "terminal/output",
            Self::ReleaseTerminal => "terminal/release",
            Self::WaitForTerminalExit => "terminal/wait_for_exit",
            Self::KillTerminal => "terminal/kill",
            Self::CreateElicitation => "elicitation/create",
        }
    }
}

/// Owned outbound work. The connection task is the only one that touches the SDK.
#[derive(Clone, Debug)]
pub enum OutboundAction {
    Notification {
        method: String,
        params: Value,
    },
    Reply(RpcToken),
    ClientRequest {
        token: RpcToken,
        method: ClientMethod,
        params: Value,
        owner: ResourceOwner,
    },
}

impl OutboundAction {
    pub fn notification(method: impl Into<String>, params: Value) -> Self {
        Self::Notification {
            method: method.into(),
            params,
        }
    }

    pub fn estimated_bytes(&self) -> usize {
        match self {
            Self::Notification { method, params } => {
                method.len().saturating_add(params.to_string().len())
            }
            Self::Reply(_) => 48,
            Self::ClientRequest { method, params, .. } => method
                .as_str()
                .len()
                .saturating_add(params.to_string().len()),
        }
        .max(1)
    }

    pub fn is_control(&self) -> bool {
        match self {
            Self::Reply(_) => true,
            Self::Notification { method, .. } => {
                method == "session/cancel" || method.starts_with("$/")
            }
            Self::ClientRequest { .. } => false,
        }
    }

    fn kind_tag(&self) -> u8 {
        match self {
            Self::Notification { .. } => 1,
            Self::ClientRequest { .. } => 2,
            Self::Reply(_) => 3,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReserveKind {
    Notification,
    Request,
    Reply,
}

struct Reservation {
    bytes: usize,
    kind: ReserveKind,
    admitted: bool,
    ticket: WriteTicket,
}

struct ItemAccount {
    next_ticket: u64,
    reserved_items: usize,
    reserved_bytes: usize,
    admitted_items: usize,
    reservations: VecDeque<Reservation>,
    remembered: Vec<(String, WriteTicket)>,
}

impl ItemAccount {
    fn fits(
        &self,
        control: bool,
        add_items: usize,
        add_bytes: usize,
        limits: &ServerLimits,
        inner_bytes: usize,
    ) -> bool {
        let items = self
            .reserved_items
            .saturating_add(self.admitted_items)
            .saturating_add(add_items);
        let bytes = self
            .reserved_bytes
            .saturating_add(inner_bytes)
            .saturating_add(add_bytes);
        let max_items = if control {
            limits.outbound_items
        } else {
            limits
                .outbound_items
                .saturating_sub(limits.outbound_reserved_items)
        };
        let max_bytes = if control {
            limits.outbound_bytes
        } else {
            limits
                .outbound_bytes
                .saturating_sub(limits.outbound_reserved_bytes)
        };
        items <= max_items && bytes <= max_bytes
    }
}

struct OutboxState {
    control: SdkTransportControl,
    hook: SharedBudgetHook,
    limits: ServerLimits,
    items: Mutex<ItemAccount>,
}

impl OutboxState {
    fn remember(&self, id: &str, ticket: WriteTicket) {
        let mut items = self.items.lock().expect("outbox items");
        if let Some(slot) = items.remembered.iter_mut().find(|(key, _)| key == id) {
            slot.1 = ticket;
        } else {
            items.remembered.push((id.to_string(), ticket));
        }
    }
}

impl TransportBudgetHook for OutboxState {
    fn admit(&self, kind: AdmitKind, bytes: usize) -> Result<u64, agent_client_protocol::Error> {
        let control = matches!(kind, AdmitKind::Response(_) | AdmitKind::Other);
        let matched_ticket = {
            let mut items = self.items.lock().expect("outbox items");
            let found = items
                .reservations
                .iter()
                .find(|reservation| {
                    !reservation.admitted && reservation_matches(&kind, reservation.kind)
                })
                .map(|reservation| reservation.ticket);
            if found.is_some() {
                found
            } else if !items.fits(
                control,
                1,
                bytes,
                &self.limits,
                self.control.snapshot().internal_queued_bytes,
            ) {
                return Err(
                    agent_client_protocol::Error::internal_error().data("outbound budget exceeded")
                );
            } else {
                items.admitted_items = items.admitted_items.saturating_add(1);
                None
            }
        };
        if matches!(kind, AdmitKind::Notification) {
            if let Some(ticket) = matched_ticket {
                self.control.use_reserved_ticket(ticket);
            }
        }
        let token = self.hook.admit(kind.clone(), bytes).map_err(|error| {
            if matched_ticket.is_none() {
                let mut items = self.items.lock().expect("outbox items");
                items.admitted_items = items.admitted_items.saturating_sub(1);
            }
            error
        })?;
        if let Some(ticket) = matched_ticket {
            let mut items = self.items.lock().expect("outbox items");
            if let Some(reservation) = items
                .reservations
                .iter_mut()
                .find(|reservation| reservation.ticket == ticket && !reservation.admitted)
            {
                let reserved_bytes = reservation.bytes;
                reservation.admitted = true;
                items.reserved_items = items.reserved_items.saturating_sub(1);
                items.reserved_bytes = items.reserved_bytes.saturating_sub(reserved_bytes);
                items.admitted_items = items.admitted_items.saturating_add(1);
            }
        }
        if let AdmitKind::Response(id) = kind {
            if let Some(ticket) = self.control.response_tickets(&id).last().copied() {
                self.remember(&id, ticket);
            }
        }
        Ok(token)
    }

    fn rollback(&self, token: u64) {
        self.hook.rollback(token);
    }

    fn begin_dispatch(&self) {
        self.hook.begin_dispatch();
    }

    fn end_dispatch(&self) {
        self.hook.end_dispatch();
    }

    fn flushed(&self, account: &FlushAccount) {
        self.hook.flushed(account);
        let finished = account
            .notifications
            .saturating_add(account.requests)
            .saturating_add(account.responses.len())
            .saturating_add(account.others);
        let mut items = self.items.lock().expect("outbox items");
        items.admitted_items = items.admitted_items.saturating_sub(finished);
        let mut left = finished;
        items.reservations.retain(|reservation| {
            if left > 0 && reservation.admitted {
                left -= 1;
                false
            } else {
                true
            }
        });
    }
}

fn reservation_matches(kind: &AdmitKind, reserved: ReserveKind) -> bool {
    match kind {
        AdmitKind::Notification => reserved == ReserveKind::Notification,
        AdmitKind::Request => reserved == ReserveKind::Request,
        AdmitKind::Response(_) => reserved == ReserveKind::Reply,
        AdmitKind::Other => false,
    }
}

/// Item and byte gate in front of [`SdkTransportControl`]. Bytes move into the
/// SDK hook only when it admits, and leave only when that hook observes a flush.
#[derive(Clone)]
pub struct OrderedOutbox {
    state: Arc<OutboxState>,
}

impl OrderedOutbox {
    pub fn new(limits: ServerLimits) -> Self {
        Self::with_control(SdkTransportControl::new(limits.outbound_bytes), limits)
    }

    pub fn with_control(control: SdkTransportControl, limits: ServerLimits) -> Self {
        let hook = control.hook();
        Self {
            state: Arc::new(OutboxState {
                control,
                hook,
                limits,
                items: Mutex::new(ItemAccount {
                    next_ticket: 1,
                    reserved_items: 0,
                    reserved_bytes: 0,
                    admitted_items: 0,
                    reservations: VecDeque::new(),
                    remembered: Vec::new(),
                }),
            }),
        }
    }

    pub fn control(&self) -> SdkTransportControl {
        self.state.control.clone()
    }

    pub fn hook(&self) -> SharedBudgetHook {
        self.state.clone()
    }

    pub fn queued_bytes(&self) -> usize {
        let items = self.state.items.lock().expect("outbox items");
        items
            .reserved_bytes
            .saturating_add(self.state.control.snapshot().internal_queued_bytes)
    }

    pub fn remembered_response(&self, id: &str) -> Option<WriteTicket> {
        self.state
            .items
            .lock()
            .expect("outbox items")
            .remembered
            .iter()
            .rev()
            .find(|(key, _)| key == id)
            .map(|(_, ticket)| *ticket)
            .or_else(|| self.state.control.response_tickets(id).last().copied())
    }

    pub fn enqueue(&self, action: OutboundAction) -> AcpResult<WriteTicket> {
        let bytes = action.estimated_bytes();
        let control = action.is_control();
        let kind = match action.kind_tag() {
            1 => ReserveKind::Notification,
            2 => ReserveKind::Request,
            _ => ReserveKind::Reply,
        };
        let mut items = self.state.items.lock().expect("outbox items");
        let inner_bytes = self.state.control.snapshot().internal_queued_bytes;
        if !items.fits(control, 1, bytes, &self.state.limits, inner_bytes) {
            return Err(ProtocolError::internal("outbound budget exceeded"));
        }
        let ticket = if kind == ReserveKind::Notification {
            self.state.control.reserve_ticket()
        } else {
            let ticket = WriteTicket {
                id: items.next_ticket,
            };
            items.next_ticket = items.next_ticket.saturating_add(1);
            ticket
        };
        items.reserved_items = items.reserved_items.saturating_add(1);
        items.reserved_bytes = items.reserved_bytes.saturating_add(bytes);
        items.reservations.push_back(Reservation {
            bytes,
            kind,
            admitted: false,
            ticket,
        });
        Ok(ticket)
    }

    /// Wait until this ticket's frame has been flushed. Does not wait for any
    /// other ticket, earlier or later.
    pub async fn written(&self, ticket: WriteTicket) -> AcpResult<()> {
        self.state.control.written(ticket).await?;
        if self.state.control.ticket_flush(ticket).is_none() {
            return Err(ProtocolError::internal(
                "write barrier completed without a ticket flush",
            ));
        }
        Ok(())
    }

    pub async fn barrier(&self, tickets: &[WriteTicket]) -> AcpResult<()> {
        for ticket in tickets {
            self.written(*ticket).await?;
        }
        Ok(())
    }
}

/// Separate from the outbox. The numeric caps match, they are not added together.
#[derive(Debug)]
pub struct InboundBudget {
    items: usize,
    bytes: usize,
    max_items: usize,
    max_bytes: usize,
}

impl InboundBudget {
    pub fn from_limits(limits: &ServerLimits) -> Self {
        Self {
            items: 0,
            bytes: 0,
            max_items: limits.outbound_items,
            max_bytes: limits.outbound_bytes,
        }
    }

    pub fn try_admit(&mut self, items: usize, bytes: usize) -> AcpResult<()> {
        let next_items = self
            .items
            .checked_add(items)
            .ok_or_else(|| ProtocolError::internal("inbound budget exceeded"))?;
        let next_bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| ProtocolError::internal("inbound budget exceeded"))?;
        if next_items > self.max_items || next_bytes > self.max_bytes {
            return Err(ProtocolError::internal("inbound budget exceeded"));
        }
        self.items = next_items;
        self.bytes = next_bytes;
        Ok(())
    }

    pub fn release(&mut self, items: usize, bytes: usize) {
        self.items = self.items.saturating_sub(items);
        self.bytes = self.bytes.saturating_sub(bytes);
    }
}
