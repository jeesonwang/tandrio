//! Connection ids and the ordered outbox. Quota stays until the SDK flushes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::{AdmitKind, FlushAccount, SharedBudgetHook, TransportBudgetHook};
use protocol::ExecutionOwner;
use serde_json::Value;

use crate::error::{AcpResult, ProtocolError};
use crate::limits::ServerLimits;
use crate::sdk_transport::{ReceiptKind, SdkTransportControl, WriteTicket};

static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
thread_local! {
    static TEST_AFTER_UNMATCHED_FITS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static TEST_AFTER_MATCHED_CLAIM: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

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

    pub(crate) fn raw(self) -> u64 {
        self.0
    }
}

/// Who owns a registered resource. The execution id is the session, not a wire id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceOwner {
    pub connection: ConnectionId,
    pub execution: ExecutionOwner,
}

impl ResourceOwner {
    pub fn new(connection: ConnectionId, session_id: impl Into<String>) -> Self {
        Self {
            connection,
            execution: ExecutionOwner {
                session_id: session_id.into(),
                executor_id: None,
                turn_id: None,
            },
        }
    }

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
    MessageMcp,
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
            Self::MessageMcp => "mcp/message",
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

    /// Final session updates and terminal cleanup. Ordinary body traffic stays outside the reserve.
    pub fn is_control(&self) -> bool {
        match self {
            Self::Reply(_) => true,
            Self::Notification { method, params } => {
                method == "session/cancel"
                    || method.starts_with("$/")
                    || (method == "session/update" && terminal_outcome(params))
            }
            Self::ClientRequest { method, .. } => matches!(
                method,
                ClientMethod::KillTerminal | ClientMethod::ReleaseTerminal
            ),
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

fn terminal_outcome(params: &Value) -> bool {
    let update = params.get("update").unwrap_or(params);
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("state_update") => {
            update.get("state").and_then(Value::as_str) == Some("idle")
                || update.get("stopReason").is_some()
        }
        Some("tool_call") | Some("tool_call_update") => matches!(
            update.get("status").and_then(Value::as_str),
            Some("completed" | "failed" | "cancelled")
        ),
        Some("terminal_update") => update.get("exitStatus").is_some(),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReserveKind {
    BusinessNotification,
    Notification,
    Request,
    Reply,
}

struct Reservation {
    bytes: usize,
    control: bool,
    kind: ReserveKind,
    claimed: bool,
    admitted: bool,
    ticket: WriteTicket,
    token: Option<u64>,
    /// JSON-RPC admit key for a prompt reply. `None` matches the next response.
    response_id: Option<String>,
}

struct ItemAccount {
    reserved_items: usize,
    reserved_bytes: usize,
    admitted_items: usize,
    reservations: VecDeque<Reservation>,
    unmatched: HashSet<u64>,
    remembered: HashMap<String, WriteTicket>,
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
        let max_items = if control {
            limits.outbound_items
        } else {
            limits
                .outbound_items
                .saturating_sub(limits.outbound_reserved_items)
        };
        items <= max_items && self.fits_bytes(control, add_bytes, limits, inner_bytes)
    }

    fn fits_bytes(
        &self,
        control: bool,
        add_bytes: usize,
        limits: &ServerLimits,
        inner_bytes: usize,
    ) -> bool {
        let max_bytes = if control {
            limits.outbound_bytes
        } else {
            limits
                .outbound_bytes
                .saturating_sub(limits.outbound_reserved_bytes)
        };
        self.reserved_bytes
            .checked_add(inner_bytes)
            .and_then(|bytes| bytes.checked_add(add_bytes))
            .is_some_and(|bytes| bytes <= max_bytes)
    }
}

struct OutboxState {
    control: SdkTransportControl,
    identity: u64,
    hook: SharedBudgetHook,
    limits: ServerLimits,
    items: Mutex<ItemAccount>,
    #[cfg(test)]
    after_notification_admission: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

enum AdmissionSource {
    Legacy,
    SdkResponse,
    AutomaticNotification,
    BusinessNotification(WriteTicket),
    RawResponse,
}

pub(crate) struct NotificationTransfer {
    outbox: std::sync::Weak<OutboxState>,
    ticket: WriteTicket,
}

impl OrderedOutbox {
    pub(crate) fn notification_transfer(&self, ticket: WriteTicket) -> NotificationTransfer {
        NotificationTransfer {
            outbox: Arc::downgrade(&self.state),
            ticket,
        }
    }
}

impl OutboxState {
    fn admit_transfer(
        &self,
        kind: AdmitKind,
        bytes: usize,
        source: AdmissionSource,
    ) -> Result<u64, agent_client_protocol::Error> {
        let control = matches!(kind, AdmitKind::Response(_));
        // Keep the outbox reservation check and the SDK byte charge atomic
        // with respect to other admissions and reservations on this outbox.
        let mut items = self.items.lock().expect("outbox items");
        let matched_ticket = {
            let index = match source {
                AdmissionSource::Legacy | AdmissionSource::SdkResponse => {
                    claim_index(&items, &kind)
                }
                AdmissionSource::AutomaticNotification | AdmissionSource::RawResponse => None,
                AdmissionSource::BusinessNotification(ticket) => Some(
                    items
                        .reservations
                        .iter()
                        .position(|r| {
                            r.ticket == ticket
                                && r.kind == ReserveKind::BusinessNotification
                                && !r.claimed
                                && !r.admitted
                        })
                        .ok_or_else(|| {
                            agent_client_protocol::Error::internal_error()
                                .data("notification reservation unavailable")
                        })?,
                ),
            };
            if let Some(index) = index {
                let reservation = &items.reservations[index];
                let extra = bytes.saturating_sub(reservation.bytes);
                if reservation.kind == ReserveKind::BusinessNotification
                    && extra > 0
                    && !items.fits_bytes(
                        reservation.control,
                        extra,
                        &self.limits,
                        self.control.internal_queued_bytes(),
                    )
                {
                    return Err(agent_client_protocol::Error::internal_error()
                        .data("outbound budget exceeded"));
                }
                let reservation = &mut items.reservations[index];
                reservation.claimed = true;
                Some(reservation.ticket)
            } else if !items.fits(
                control,
                1,
                bytes,
                &self.limits,
                self.control.internal_queued_bytes(),
            ) {
                return Err(
                    agent_client_protocol::Error::internal_error().data("outbound budget exceeded")
                );
            } else {
                items.admitted_items = items.admitted_items.saturating_add(1);
                None
            }
        };
        #[cfg(test)]
        if matched_ticket.is_none() {
            let hook = TEST_AFTER_UNMATCHED_FITS.with(|slot| slot.borrow_mut().take());
            if let Some(hook) = hook {
                hook();
            }
        } else {
            let hook = TEST_AFTER_MATCHED_CLAIM.with(|slot| slot.borrow_mut().take());
            if let Some(hook) = hook {
                hook();
            }
        }
        let (token, admitted) = match self.control.admit_with_ticket(
            kind.clone(),
            bytes,
            matched_ticket,
            match source {
                AdmissionSource::Legacy => ReceiptKind::Legacy,
                AdmissionSource::SdkResponse => ReceiptKind::SdkResponse,
                _ => ReceiptKind::Exact,
            },
            self.identity,
        ) {
            Ok(admission) => admission,
            Err(error) => {
                if let Some(ticket) = matched_ticket {
                    if let Some(reservation) = items
                        .reservations
                        .iter_mut()
                        .find(|reservation| reservation.ticket == ticket)
                    {
                        reservation.claimed = false;
                    }
                } else {
                    items.admitted_items = items.admitted_items.saturating_sub(1);
                }
                return Err(error);
            }
        };
        if let Some(ticket) = matched_ticket {
            if let Some(reservation) = items
                .reservations
                .iter_mut()
                .find(|reservation| reservation.ticket == ticket && !reservation.admitted)
            {
                let reserved_bytes = reservation.bytes;
                reservation.admitted = true;
                reservation.token = Some(token);
                items.reserved_items = items.reserved_items.saturating_sub(1);
                items.reserved_bytes = items.reserved_bytes.saturating_sub(reserved_bytes);
                items.admitted_items = items.admitted_items.saturating_add(1);
            }
        } else {
            items.unmatched.insert(token);
        }
        if let AdmitKind::Response(id) = &kind {
            if !matches!(source, AdmissionSource::RawResponse) {
                items.remembered.insert(id.clone(), admitted);
            }
        }
        drop(items);
        #[cfg(test)]
        if matches!(kind, AdmitKind::Notification) {
            let barrier = self.after_notification_admission.lock().unwrap().take();
            if let Some(barrier) = barrier {
                barrier();
            }
        }
        Ok(token)
    }
}

impl TransportBudgetHook for OutboxState {
    fn admit(&self, kind: AdmitKind, bytes: usize) -> Result<u64, agent_client_protocol::Error> {
        self.admit_transfer(kind, bytes, AdmissionSource::Legacy)
    }

    fn admit_notification(
        &self,
        bytes: usize,
        context: Option<&(dyn std::any::Any + Send + Sync)>,
    ) -> Result<u64, agent_client_protocol::Error> {
        let ticket = context
            .map(|context| {
                context
                    .downcast_ref::<NotificationTransfer>()
                    .filter(|transfer| std::ptr::eq(transfer.outbox.as_ptr(), self))
                    .map(|transfer| transfer.ticket)
                    .ok_or_else(|| {
                        agent_client_protocol::Error::internal_error()
                            .data("foreign notification reservation")
                    })
            })
            .transpose()?;
        self.admit_transfer(
            AdmitKind::Notification,
            bytes,
            ticket.map_or(
                AdmissionSource::AutomaticNotification,
                AdmissionSource::BusinessNotification,
            ),
        )
    }

    fn admit_exact_response(
        &self,
        key: String,
        bytes: usize,
    ) -> Result<u64, agent_client_protocol::Error> {
        self.admit_transfer(
            AdmitKind::Response(key),
            bytes,
            AdmissionSource::RawResponse,
        )
    }

    fn admit_sdk_response(
        &self,
        key: String,
        bytes: usize,
    ) -> Result<u64, agent_client_protocol::Error> {
        self.admit_transfer(
            AdmitKind::Response(key),
            bytes,
            AdmissionSource::SdkResponse,
        )
    }

    fn flushed_sdk_response(&self, account: &FlushAccount) {
        self.settle_frame(account, true, ReceiptKind::SdkResponse);
    }

    fn discarded_sdk_response(&self, account: &FlushAccount) {
        self.settle_frame(account, false, ReceiptKind::SdkResponse);
    }

    fn rollback(&self, token: u64) {
        // The SDK refunds its own bytes. The outbox slot stays consumed unless
        // this also drops the reservation that admit already marked.
        if !self.control.rollback_token(self.identity, token) {
            return;
        }
        let mut items = self.items.lock().expect("outbox items");
        let had_reservation = items
            .reservations
            .iter()
            .any(|reservation| reservation.token == Some(token));
        if had_reservation {
            items
                .reservations
                .retain(|reservation| reservation.token != Some(token));
            items.admitted_items = items.admitted_items.saturating_sub(1);
        } else if items.unmatched.remove(&token) {
            items.admitted_items = items.admitted_items.saturating_sub(1);
        }
    }

    fn begin_dispatch(&self) {
        self.hook.begin_dispatch();
    }

    fn end_dispatch(&self) {
        self.hook.end_dispatch();
    }

    fn exact_notifications(&self) -> bool {
        true
    }
    fn notification_written(&self, token: u64) {
        if self.control.notification_written(self.identity, token) {
            self.release_settled_tokens(&[token]);
        }
    }

    fn responses_written(&self, tokens: &[u64]) -> Result<(), agent_client_protocol::Error> {
        self.control.responses_written(self.identity, tokens)?;
        self.release_settled_tokens(tokens);
        Ok(())
    }

    fn flushed(&self, account: &FlushAccount) {
        self.settle_frame(account, true, ReceiptKind::Legacy);
    }

    fn discarded(&self, account: &FlushAccount) {
        self.settle_frame(account, false, ReceiptKind::Legacy);
    }

    fn claim_raw_responses(&self, keys: &mut [String]) -> Option<Vec<u64>> {
        Some(self.control.claim_raw_responses(self.identity, keys))
    }

    fn transport_terminated(&self, reason: agent_client_protocol::TransportTermination) {
        self.hook.transport_terminated(reason);
        let mut items = self.items.lock().expect("outbox items");
        items.reservations.clear();
        items.unmatched.clear();
        items.reserved_items = 0;
        items.reserved_bytes = 0;
        items.admitted_items = 0;
    }

    fn charge_raw(&self, bytes: usize) -> Result<u64, agent_client_protocol::Error> {
        self.control.charge_raw(bytes)
    }

    fn release_raw(&self, token: u64) {
        self.control.release_raw(token);
    }
}

#[cfg(test)]
mod concurrent_admission_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn reused_response_id_keeps_its_previous_flush_until_the_next_write() {
        let outbox = OrderedOutbox::new(ServerLimits::default());
        let hook = outbox.hook();
        let control = outbox.control();
        let id = "s:reused";
        let frame = FlushAccount {
            responses: vec![id.into()],
            ..Default::default()
        };
        hook.admit(AdmitKind::Response(id.into()), 32).unwrap();
        let first = outbox.remembered_response(id).unwrap();
        hook.flushed(&frame);
        let first_flush = control.ticket_flush(first).unwrap();

        hook.admit(AdmitKind::Response(id.into()), 32).unwrap();
        let second = outbox.remembered_response(id).unwrap();
        assert_ne!(first, second);
        assert_eq!(control.admitted_response(id), Some(second));
        assert_eq!(control.ticket_flush(second), None);
        assert_eq!(control.response_flush(id), Some(first_flush));
        hook.flushed(&frame);
        assert_eq!(control.ticket_flush(first), Some(first_flush));
        assert!(control.ticket_flush(second).unwrap() > first_flush);
        assert_eq!(control.response_flush(id), control.ticket_flush(second));
    }

    #[test]
    fn sdk_notification_admission_binds_only_its_live_reservation() {
        let outbox = OrderedOutbox::new(ServerLimits::default());
        let other = OrderedOutbox::new(ServerLimits::default());
        let first = outbox
            .reserve_business_notification("test/update", serde_json::json!({}))
            .unwrap();
        let second = outbox
            .reserve_business_notification("test/update", serde_json::json!({}))
            .unwrap();
        let foreign = other
            .reserve_business_notification("test/update", serde_json::json!({}))
            .unwrap();
        let hook = outbox.hook();
        let automatic = hook.admit_notification(12, None).unwrap();
        let transfer = outbox.notification_transfer(second);
        let admitted = hook.admit_notification(12, Some(&transfer)).unwrap();
        assert!(hook
            .admit_notification(12, Some(&other.notification_transfer(foreign)))
            .is_err());
        assert!(hook.admit_notification(12, Some(&transfer)).is_err());
        {
            let items = outbox.state.items.lock().unwrap();
            assert!(items.unmatched.contains(&automatic));
            assert!(items
                .reservations
                .iter()
                .any(|r| r.ticket == first && r.token.is_none()));
            assert!(items
                .reservations
                .iter()
                .any(|r| r.ticket == second && r.token == Some(admitted)));
        }
        hook.rollback(automatic);
        hook.rollback(admitted);
        outbox.release_unsent(first);
        other.release_unsent(foreign);
        assert_eq!(outbox.control().snapshot().internal_queued_bytes, 0);
    }

    #[test]
    fn manual_callbacks_settle_only_their_legacy_notification() {
        for discard in [false, true] {
            let outbox = OrderedOutbox::new(ServerLimits::default());
            let hook = outbox.hook();
            let reserve = || {
                outbox
                    .reserve_business_notification("test/update", serde_json::json!({}))
                    .unwrap()
            };
            let not_submitted = reserve();
            let business = reserve();
            let exact = hook
                .admit_notification(17, Some(&outbox.notification_transfer(business)))
                .unwrap();
            let manual = outbox
                .enqueue(OutboundAction::notification(
                    "test/update",
                    serde_json::json!({}),
                ))
                .unwrap();
            let token = hook.admit(AdmitKind::Notification, 11).unwrap();
            {
                let items = outbox.state.items.lock().unwrap();
                assert!(items
                    .reservations
                    .iter()
                    .any(|r| r.ticket == manual && r.token == Some(token)));
            }
            let account = FlushAccount {
                notifications: 1,
                ..Default::default()
            };
            if discard {
                hook.discarded(&account);
            } else {
                hook.flushed(&account);
            }
            assert_eq!(outbox.control().ticket_flush(manual).is_some(), !discard);
            assert!(outbox.control().ticket_flush(business).is_none());
            assert!(outbox.control().ticket_flush(not_submitted).is_none());
            assert_eq!(outbox.control().snapshot().internal_queued_bytes, 17);
            hook.notification_written(exact);
            assert!(outbox.control().ticket_flush(business).is_some());
            outbox.release_unsent(not_submitted);
            assert_eq!(outbox.queued_bytes(), 0);
        }
    }

    #[test]
    fn concurrent_unmatched_admissions_respect_existing_reserved_bytes() {
        let action = OutboundAction::notification(
            "test/update",
            serde_json::json!({"payload":"x".repeat(40)}),
        );
        let reserved = action.estimated_bytes();
        let limit = reserved + 30;
        let outbox = OrderedOutbox::new(ServerLimits {
            outbound_items: 4,
            outbound_reserved_items: 0,
            outbound_bytes: limit,
            outbound_reserved_bytes: 0,
            ..ServerLimits::default()
        });
        let reservation = outbox.enqueue(action).unwrap();
        let (checked_tx, checked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first_hook = outbox.hook();
        let first = std::thread::spawn(move || {
            TEST_AFTER_UNMATCHED_FITS.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    checked_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }));
            });
            first_hook.admit(AdmitKind::Other, 20)
        });
        checked_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (second_tx, second_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let second_hook = outbox.hook();
        let second = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            second_tx
                .send(second_hook.admit(AdmitKind::Other, 20))
                .unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let early = second_rx.recv_timeout(Duration::from_millis(250)).ok();
        release_tx.send(()).unwrap();
        let first_result = first.join().unwrap();
        let second_result = match early {
            Some(result) => result,
            None => second_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        };
        second.join().unwrap();
        let observed = outbox.queued_bytes();
        let first_admitted = first_result.is_ok();
        let second_rejected = second_result.is_err();
        if let Ok(token) = first_result {
            outbox.hook().rollback(token);
        }
        if let Ok(token) = second_result {
            outbox.hook().rollback(token);
        }
        outbox.release_unsent(reservation);
        assert!(first_admitted, "the first admission must succeed");
        assert!(
            second_rejected,
            "the conflicting second admission must fail"
        );
        assert_eq!(observed, reserved + 20);
        assert_eq!(outbox.queued_bytes(), 0);
    }

    #[test]
    fn concurrent_reservation_and_unmatched_admission_respect_byte_limit() {
        let existing = OutboundAction::notification(
            "test/update",
            serde_json::json!({"payload":"x".repeat(40)}),
        );
        let later = OutboundAction::notification("test/update", serde_json::json!({"n":1}));
        let existing_bytes = existing.estimated_bytes();
        let limit = existing_bytes + 20 + later.estimated_bytes() - 1;
        let outbox = OrderedOutbox::new(ServerLimits {
            outbound_items: 4,
            outbound_reserved_items: 0,
            outbound_bytes: limit,
            outbound_reserved_bytes: 0,
            ..ServerLimits::default()
        });
        let existing_ticket = outbox.enqueue(existing).unwrap();
        let (checked_tx, checked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let hook = outbox.hook();
        let first = std::thread::spawn(move || {
            TEST_AFTER_UNMATCHED_FITS.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    checked_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }));
            });
            hook.admit(AdmitKind::Other, 20)
        });
        checked_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (second_tx, second_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let second_outbox = outbox.clone();
        let second = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            second_tx.send(second_outbox.enqueue(later)).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let early = second_rx.recv_timeout(Duration::from_millis(250)).ok();
        release_tx.send(()).unwrap();
        let first_result = first.join().unwrap();
        let second_result = match early {
            Some(result) => result,
            None => second_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        };
        second.join().unwrap();
        let observed = outbox.queued_bytes();
        let first_admitted = first_result.is_ok();
        let second_rejected = second_result.is_err();
        if let Ok(token) = first_result {
            outbox.hook().rollback(token);
        }
        if let Ok(ticket) = second_result {
            outbox.release_unsent(ticket);
        }
        outbox.release_unsent(existing_ticket);
        assert!(first_admitted, "the first admission must succeed");
        assert!(
            second_rejected,
            "the conflicting second reservation must fail"
        );
        assert_eq!(observed, existing_bytes + 20);
        assert_eq!(outbox.queued_bytes(), 0);
    }

    #[test]
    fn release_unsent_cannot_remove_a_concurrently_admitted_reservation() {
        let outbox = OrderedOutbox::new(ServerLimits {
            outbound_items: 1,
            outbound_reserved_items: 0,
            outbound_bytes: 1024,
            outbound_reserved_bytes: 0,
            ..ServerLimits::default()
        });
        let ticket = outbox
            .enqueue(OutboundAction::notification(
                "test/update",
                serde_json::json!({}),
            ))
            .unwrap();
        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let hook = outbox.hook();
        let admitting = std::thread::spawn(move || {
            TEST_AFTER_MATCHED_CLAIM.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    claimed_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }));
            });
            hook.admit(AdmitKind::Notification, 20)
        });
        claimed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let second_outbox = outbox.clone();
        let releasing = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            second_outbox.release_unsent(ticket);
            done_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let early = done_rx.recv_timeout(Duration::from_millis(250)).is_ok();
        release_tx.send(()).unwrap();
        let token = admitting.join().unwrap().unwrap();
        if !early {
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        releasing.join().unwrap();
        let next = outbox.enqueue(OutboundAction::notification(
            "test/update",
            serde_json::json!({"unexpected":true}),
        ));
        let still_reserved = next.is_err();
        outbox.hook().rollback(token);
        if let Ok(next_ticket) = next {
            outbox.release_unsent(next_ticket);
        }
        assert!(still_reserved, "admitted work retains the only outbox slot");
        assert_eq!(outbox.queued_bytes(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn physical_write_failure_racing_admission_does_not_leave_a_late_token() {
        use agent_client_protocol::{ConnectTo, TransportFrame, TransportTermination};
        for mode in 0..3 {
            let outbox = OrderedOutbox::new(ServerLimits::default());
            let (reserved, kind) = match mode {
                0 => (None, AdmitKind::Other),
                1 => (
                    Some(
                        outbox
                            .enqueue(OutboundAction::notification(
                                "test/update",
                                serde_json::json!({}),
                            ))
                            .unwrap(),
                    ),
                    AdmitKind::Notification,
                ),
                _ => (
                    Some(outbox.enqueue_reply(RpcToken::fresh(), "s:reply").unwrap()),
                    AdmitKind::Response("s:reply".into()),
                ),
            };
            let (checked_tx, checked_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let admitting_hook = outbox.hook();
            let admitting = std::thread::spawn(move || {
                let callback = Box::new(move || {
                    checked_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                });
                if mode == 0 {
                    TEST_AFTER_UNMATCHED_FITS.with(|slot| {
                        *slot.borrow_mut() = Some(callback);
                    });
                } else {
                    TEST_AFTER_MATCHED_CLAIM.with(|slot| {
                        *slot.borrow_mut() = Some(callback);
                    });
                }
                admitting_hook.admit(kind, 20)
            });
            checked_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let outgoing = futures::sink::unfold((), |(), _line: String| async {
                Err::<(), _>(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "physical failure",
                ))
            });
            let incoming = futures::stream::pending::<std::io::Result<String>>();
            let lines = agent_client_protocol::Lines::new(outgoing, incoming)
                .with_budget_hook(outbox.hook());
            let (channel, driver) =
                ConnectTo::<agent_client_protocol::Agent>::into_channel_and_future(lines);
            let driver = tokio::spawn(driver.unwrap());
            channel
                .tx
                .unbounded_send(TransportFrame::parse_json(
                    r#"{"jsonrpc":"2.0","method":"test/update","params":{}}"#,
                ))
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while outbox.control().termination().is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the real failed writer must publish termination");
            assert_eq!(
                outbox.control().termination(),
                Some(TransportTermination::Failed)
            );
            release_tx.send(()).unwrap();
            let admission = admitting.join().unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(3), driver)
                .await
                .unwrap()
                .unwrap()
                .is_err());
            let snapshot = outbox.control().snapshot();
            let late = outbox.enqueue(OutboundAction::notification(
                "test/update",
                serde_json::json!({}),
            ));
            let late_rejected = late.is_err();
            if let Ok(ticket) = late {
                outbox.release_unsent(ticket);
            }
            if let Ok(token) = admission.as_ref() {
                outbox.hook().rollback(*token);
            }
            assert!(
                admission.is_err(),
                "a terminated physical transport cannot accept new work"
            );
            assert!(
                late_rejected,
                "a terminated physical transport cannot reserve new work"
            );
            assert_eq!(snapshot.internal_queued_items, 0);
            assert_eq!(snapshot.internal_queued_bytes, 0);
            assert_eq!(outbox.queued_bytes(), 0);
            if let Some(ticket) = reserved {
                assert_eq!(
                    outbox.control().wait_receipt(ticket).await,
                    crate::sdk_transport::WriteReceipt::TransportEnded(
                        TransportTermination::Failed
                    )
                );
            }
        }
    }

    async fn write_raw_frame(hook: SharedBudgetHook, json: &str) -> Value {
        use agent_client_protocol::{ConnectTo, TransportFrame};
        let written = Arc::new(Mutex::new(Vec::<String>::new()));
        let outgoing = futures::sink::unfold(written.clone(), |written, line: String| async move {
            written.lock().unwrap().push(line);
            Ok::<_, std::io::Error>(written)
        });
        let lines = agent_client_protocol::Lines::new(
            outgoing,
            futures::stream::pending::<std::io::Result<String>>(),
        )
        .with_budget_hook(hook);
        let (channel, driver) =
            ConnectTo::<agent_client_protocol::Agent>::into_channel_and_future(lines);
        channel
            .tx
            .unbounded_send(TransportFrame::parse_json(json))
            .unwrap();
        let mut driver = driver.unwrap();
        assert!(driver.request_finish());
        tokio::time::timeout(Duration::from_secs(3), driver)
            .await
            .unwrap()
            .unwrap();
        let actual = written.lock().unwrap();
        assert_eq!(actual.len(), 1);
        serde_json::from_str(&actual[0]).unwrap()
    }

    #[tokio::test]
    async fn raw_channel_notification_cannot_confirm_unrelated_legacy_admission() {
        let control = SdkTransportControl::new(1024);
        // Legacy admission has no method, params, or frame handle. The caller
        // intends this token for A, but sends a distinct raw B without it.
        control.hook().admit(AdmitKind::Notification, 64).unwrap();
        let a = control.notification_ticket().unwrap();
        let frame = write_raw_frame(
            control.hook(),
            r#"{"jsonrpc":"2.0","method":"test/B","params":{}}"#,
        )
        .await;
        assert_eq!(frame["method"], "test/B");
        assert!(
            control.ticket_flush(a).is_none(),
            "raw B cannot prove legacy A was written"
        );
    }

    struct Probe {
        charged: AtomicU64,
        refunds: AtomicU64,
    }
    impl TransportBudgetHook for Probe {
        fn exact_notifications(&self) -> bool {
            true
        }
        fn admit(
            &self,
            kind: AdmitKind,
            bytes: usize,
        ) -> Result<u64, agent_client_protocol::Error> {
            assert!(matches!(kind, AdmitKind::Notification));
            assert!(bytes > 0);
            assert_eq!(self.charged.swap(bytes as u64, Ordering::SeqCst), 0);
            Ok(1)
        }
        fn rollback(&self, token: u64) {
            assert_eq!(token, 1);
            assert_ne!(self.charged.swap(0, Ordering::SeqCst), 0);
            self.refunds.fetch_add(1, Ordering::SeqCst);
        }
        fn begin_dispatch(&self) {}
        fn end_dispatch(&self) {}
        fn flushed(&self, _: &FlushAccount) {
            panic!("raw endpoint must not report a physical flush");
        }
    }

    #[tokio::test]
    async fn exact_notification_crossing_raw_endpoint_rolls_back_without_forwarding() {
        use agent_client_protocol::{Agent, Channel, UntypedMessage};
        use futures::StreamExt;
        let hook = Arc::new(Probe {
            charged: 0.into(),
            refunds: 0.into(),
        });
        let (channel, mut raw) = Channel::duplex();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            Agent
                .builder()
                .with_budget_hook(hook.clone())
                .connect_with(channel, async |cx| {
                    cx.send_notification(UntypedMessage::new(
                        "test/update",
                        serde_json::json!({}),
                    )?)?;
                    Ok(())
                }),
        )
        .await
        .expect("bounded raw handoff");
        assert!(result.is_err());
        assert!(raw.rx.next().await.is_none());
        assert_eq!(hook.charged.load(Ordering::SeqCst), 0);
        assert_eq!(hook.refunds.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn typed_peer_rejects_exact_notification_before_dispatch() {
        use agent_client_protocol::{Agent, Client, UntypedMessage};
        let hook = Arc::new(Probe {
            charged: 0.into(),
            refunds: 0.into(),
        });
        let deliveries = Arc::new(AtomicU64::new(0));
        let observed = deliveries.clone();
        let peer = Client.builder().on_receive_notification(
            async move |_: UntypedMessage, _| {
                observed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            Agent
                .builder()
                .with_budget_hook(hook.clone())
                .connect_with(peer, async |cx| {
                    cx.send_notification(UntypedMessage::new(
                        "test/update",
                        serde_json::json!({}),
                    )?)?;
                    futures::future::pending::<Result<(), agent_client_protocol::Error>>().await
                }),
        )
        .await
        .expect("bounded typed handoff");
        assert!(result.is_err());
        assert_eq!(deliveries.load(Ordering::SeqCst), 0);
        assert_eq!(hook.charged.load(Ordering::SeqCst), 0);
        assert_eq!(hook.refunds.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn prompt_start_preflight_counts_queued_bytes_and_occupied_slots() {
        let rpc = RpcToken::fresh();
        let reply = OutboundAction::Reply(rpc).estimated_bytes();
        let outbox = OrderedOutbox::new(ServerLimits {
            outbound_items: 5,
            outbound_reserved_items: 1,
            outbound_bytes: 1024,
            outbound_reserved_bytes: 128,
            ..ServerLimits::default()
        });
        let held = outbox
            .enqueue(OutboundAction::Reply(RpcToken::fresh()))
            .unwrap();
        let remaining = 1024 - 128 - reply - outbox.queued_bytes();
        outbox.preflight_prompt_start(rpc, 2, remaining).unwrap();
        assert!(outbox
            .preflight_prompt_start(rpc, 2, remaining + 1)
            .is_err());
        assert!(outbox.preflight_prompt_start(rpc, 3, 1).is_err());
        assert_eq!(outbox.queued_bytes(), reply);
        outbox.release_unsent(held);
        outbox
            .preflight_prompt_start(rpc, 3, remaining + 1)
            .unwrap();
    }

    #[test]
    fn exact_reservations_protect_normal_and_control_bytes() {
        use agent_client_protocol::accounted_notification_bytes;
        let params = serde_json::json!({"message":"short"});
        let method = "test/\"update";
        let normal_bytes = accounted_notification_bytes(method, &params);
        let control_bytes = accounted_notification_bytes("session/cancel", &params);
        let legacy = OutboundAction::notification(method, params.clone());
        assert_eq!(
            legacy.estimated_bytes(),
            method.len() + params.to_string().len()
        );
        assert!(normal_bytes > legacy.estimated_bytes());

        let limits = ServerLimits {
            outbound_items: 2,
            outbound_reserved_items: 1,
            outbound_bytes: normal_bytes + control_bytes + 1,
            outbound_reserved_bytes: control_bytes + 1,
            ..ServerLimits::default()
        };
        let outbox = OrderedOutbox::new(limits);
        let normal = outbox
            .reserve_business_notification(method, params.clone())
            .unwrap();
        assert_eq!(outbox.queued_bytes(), normal_bytes);
        let hook = outbox.hook();
        let normal_transfer = outbox.notification_transfer(normal);
        assert!(hook
            .admit_notification(normal_bytes + 1, Some(&normal_transfer))
            .is_err());
        let control = outbox
            .reserve_business_notification("session/cancel", params)
            .unwrap();
        let control_transfer = outbox.notification_transfer(control);
        assert!(hook
            .admit_notification(control_bytes + 2, Some(&control_transfer))
            .is_err());
        let a = hook
            .admit_notification(normal_bytes, Some(&normal_transfer))
            .unwrap();
        let b = hook
            .admit_notification(control_bytes + 1, Some(&control_transfer))
            .unwrap();
        assert_eq!(outbox.queued_bytes(), limits.outbound_bytes);
        hook.rollback(a);
        hook.rollback(b);
        assert_eq!(outbox.queued_bytes(), 0);
    }

    #[tokio::test]
    async fn notification_dropped_in_application_queue_refunds_its_exact_admission() {
        use agent_client_protocol::{Agent, Channel, UntypedMessage};
        use futures::StreamExt as _;
        let outbox = OrderedOutbox::new(ServerLimits::default());
        let (channel, mut peer) = Channel::duplex();
        let (ready, mut ready_rx) = tokio::sync::oneshot::channel();
        let mut driver = Box::pin(
            Agent
                .builder()
                .with_budget_hook(outbox.hook())
                .connect_with(channel, async move |cx| {
                    ready.send(cx.clone()).expect("live test receiver");
                    futures::future::pending::<Result<(), agent_client_protocol::Error>>().await
                }),
        );
        let cx = tokio::select! {
            value=&mut ready_rx => value.unwrap(),
            _=&mut driver=>panic!("connection ended before producer handoff"),
        };
        // The driver is not polled between sending and dropping. Only the
        // application queue can own this admission.
        let ticket = outbox
            .reserve_business_notification("test/update", serde_json::json!({}))
            .unwrap();
        cx.send_notification_with_context(
            UntypedMessage::new("test/update", serde_json::json!({})).unwrap(),
            &outbox.notification_transfer(ticket),
        )
        .unwrap();
        assert_eq!(outbox.control().snapshot().internal_queued_items, 1);
        drop(driver);
        assert_eq!(outbox.control().snapshot().internal_queued_items, 0);
        assert_eq!(outbox.queued_bytes(), 0);
        assert!(outbox.control().ticket_flush(ticket).is_none());
        assert!(peer.rx.next().await.is_none());
    }

    #[tokio::test]
    async fn physical_sink_without_a_hook_confirms_only_the_original_owner() {
        use agent_client_protocol::{Agent, Lines, UntypedMessage};
        let outbox = OrderedOutbox::new(ServerLimits::default());
        let ticket = outbox
            .reserve_business_notification("test/update", serde_json::json!({}))
            .unwrap();
        let actual = Arc::new(Mutex::new(Vec::new()));
        let captured = actual.clone();
        let sink = futures::sink::unfold((), move |(), line: String| {
            captured.lock().unwrap().push(line);
            std::future::ready(Ok::<_, std::io::Error>(()))
        });
        let lines = Lines::new(sink, futures::stream::pending::<std::io::Result<String>>());
        tokio::time::timeout(
            Duration::from_secs(3),
            Agent
                .builder()
                .with_budget_hook(outbox.hook())
                .connect_with(lines, async |cx| {
                    cx.send_notification_with_context(
                        UntypedMessage::new("test/update", serde_json::json!({}))?,
                        &outbox.notification_transfer(ticket),
                    )?;
                    outbox.written(ticket).await.expect("physical receipt");
                    Ok(())
                }),
        )
        .await
        .expect("bounded physical write")
        .unwrap();
        let frames = actual.lock().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&frames[0]).unwrap()["method"],
            "test/update"
        );
        assert!(outbox.control().ticket_flush(ticket).is_some());
        assert_eq!(outbox.queued_bytes(), 0);
    }

    #[tokio::test]
    async fn unowned_notification_batch_does_not_settle_a_reserved_notification() {
        let control = SdkTransportControl::new(1024);
        let token = control.hook().admit(AdmitKind::Notification, 64).unwrap();
        let ticket = control.notification_ticket().unwrap();
        let frame = write_raw_frame(
            control.hook(),
            r#"[{"jsonrpc":"2.0","method":"test/update","params":{}},{"jsonrpc":"2.0","method":"test/update","params":{}}]"#,
        ).await;
        assert_eq!(frame.as_array().map(Vec::len), Some(2));
        assert!(control.ticket_flush(ticket).is_none());
        control.hook().rollback(token);
    }

    #[tokio::test]
    async fn raw_batch_same_id_cannot_confirm_another_batch_source() {
        use agent_client_protocol::{
            AdmittedResponseFrame, Agent, ConnectTo, Lines, TransportFrame,
        };
        const BATCH: &str = r#"[
            {"jsonrpc":"2.0","id":"shared","result":{"source":"B"}},
            {"jsonrpc":"2.0","id":"shared","result":{"source":"B2"}}
        ]"#;
        // The raw bytes cannot choose either of two competing admissions.
        let control = SdkTransportControl::new(1024);
        control
            .hook()
            .admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        let a = control.admitted_response("s:shared").unwrap();
        control
            .hook()
            .admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        let b = control.admitted_response("s:shared").unwrap();
        let frame = write_raw_frame(
            control.hook(),
            r#"[{"jsonrpc":"2.0","id":"shared","result":{"source":"B"}}]"#,
        )
        .await;
        assert_eq!(frame[0]["result"]["source"], "B");
        assert!(control.ticket_flush(a).is_none());
        assert!(control.ticket_flush(b).is_none());

        // Admit at the source, then carry both B tokens with the same physical
        // array. A has the same wire ID, but is not part of this array.
        let control = SdkTransportControl::new(1024);
        let hook = control.hook();
        hook.admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        let frame =
            AdmittedResponseFrame::new(TransportFrame::parse_json(BATCH), hook.clone()).unwrap();
        let tickets = control.response_tickets("s:shared");
        assert_eq!(tickets.len(), 3);
        let actual = Arc::new(Mutex::new(Vec::new()));
        let capture = actual.clone();
        let sink = futures::sink::unfold((), move |(), line: String| {
            capture.lock().unwrap().push(line);
            std::future::ready(Ok::<_, std::io::Error>(()))
        });
        let lines = Lines::new(sink, futures::stream::pending::<std::io::Result<String>>())
            .with_budget_hook(hook);
        let (channel, driver) = ConnectTo::<Agent>::into_routed_channel_and_future(lines);
        channel.send_response_frame(frame).unwrap();
        for ticket in &tickets {
            assert!(control.ticket_flush(*ticket).is_none());
        }
        let mut driver = driver.unwrap();
        assert!(driver.request_finish());
        tokio::time::timeout(Duration::from_secs(3), driver)
            .await
            .unwrap()
            .unwrap();
        let actual = actual.lock().unwrap();
        assert_eq!(actual.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&actual[0]).unwrap(),
            serde_json::from_str::<Value>(BATCH).unwrap()
        );
        assert!(control.ticket_flush(tickets[0]).is_none());
        let flush = control.ticket_flush(tickets[1]).expect("B was written");
        assert_eq!(control.ticket_flush(tickets[2]), Some(flush));
    }

    #[test]
    fn exact_response_admission_refunds_a_partially_admitted_batch() {
        use agent_client_protocol::{AdmittedResponseFrame, TransportFrame};
        let single = r#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        let measurement = SdkTransportControl::new(1024);
        let admitted =
            AdmittedResponseFrame::new(TransportFrame::parse_json(single), measurement.hook())
                .unwrap();
        let member_bytes = measurement.snapshot().internal_queued_bytes;
        assert_eq!(measurement.snapshot().internal_queued_items, 1);
        drop(admitted);
        assert_eq!(measurement.snapshot().internal_queued_items, 0);
        assert_eq!(measurement.snapshot().internal_queued_bytes, 0);
        // One member fits, but the second takes this batch over the limit.
        let control = SdkTransportControl::new(member_bytes);
        let hook = control.hook();
        let admitted =
            AdmittedResponseFrame::new(TransportFrame::parse_json(single), hook.clone()).unwrap();
        assert_eq!(control.snapshot().internal_queued_items, 1);
        drop(admitted);
        assert_eq!(control.snapshot().internal_queued_items, 0);
        let batch = format!("[{single},{single}]");
        assert!(AdmittedResponseFrame::new(TransportFrame::parse_json(&batch), hook).is_err());
        assert_eq!(control.snapshot().internal_queued_items, 0);
        assert_eq!(control.snapshot().internal_queued_bytes, 0);
    }

    #[tokio::test]
    async fn exact_response_frame_prepays_content_and_refunds_after_physical_error() {
        use agent_client_protocol::{
            AdmittedResponseFrame, Agent, ConnectTo, Lines, TransportFrame,
        };
        let control = SdkTransportControl::new(4096);
        let budget = protocol::ContentBudget::new(4, 4096);
        control.bind_content_budget(budget.clone());
        let hook = control.hook();
        let wire = r#"{"jsonrpc":"2.0","id":1,"result":{"label":"paid"}}"#;
        let full = budget.try_reserve(1, 4096).unwrap();
        assert!(
            AdmittedResponseFrame::new(TransportFrame::parse_json(wire), hook.clone()).is_err()
        );
        assert_eq!(control.snapshot().internal_queued_items, 0);
        drop(full);

        let frame =
            AdmittedResponseFrame::new(TransportFrame::parse_json(wire), hook.clone()).unwrap();
        assert!(budget.snapshot().bytes > wire.len());
        drop(frame);
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(control.snapshot().internal_queued_bytes, 0);

        let frame =
            AdmittedResponseFrame::new(TransportFrame::parse_json(wire), hook.clone()).unwrap();
        let ticket = control.response_tickets("n:1")[0];
        let still_paid = budget.clone();
        let sink = futures::sink::unfold((), move |(), _: String| {
            assert!(still_paid.snapshot().bytes > wire.len());
            std::future::ready(Err::<(), _>(std::io::Error::other("physical write failed")))
        });
        let lines = Lines::new(sink, futures::stream::pending::<std::io::Result<String>>())
            .with_budget_hook(hook);
        let (channel, driver) = ConnectTo::<Agent>::into_routed_channel_and_future(lines);
        channel.send_response_frame(frame).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), driver.unwrap())
            .await
            .unwrap();
        assert!(result.is_err());
        assert!(control.ticket_flush(ticket).is_none());
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(control.snapshot().internal_queued_bytes, 0);
    }

    #[tokio::test]
    async fn bare_raw_response_cannot_finish_a_pending_typed_response() {
        use agent_client_protocol::{
            Agent, ConnectTo, Lines, Responder, TransportFrame, UntypedMessage,
        };
        use futures::StreamExt as _;
        use std::future::Future;
        use std::task::Poll;

        let outbox = OrderedOutbox::new(ServerLimits::default());
        let control = outbox.control();
        let hook = outbox.hook();
        let typed_entered = Arc::new(tokio::sync::Notify::new());
        let typed_release = Arc::new(tokio::sync::Notify::new());
        let typed_sink = futures::sink::unfold(
            (typed_entered.clone(), typed_release.clone()),
            |(entered, release), _: String| async move {
                entered.notify_one();
                release.notified().await;
                Ok::<_, std::io::Error>((entered, release))
            },
        );
        let typed_input = futures::stream::iter([Ok(
            r#"{"jsonrpc":"2.0","id":"shared","method":"test/reply"}"#.to_string(),
        )])
        .chain(futures::stream::pending::<std::io::Result<String>>());
        let typed_lines = Lines::new(typed_sink, typed_input).with_budget_hook(hook.clone());
        let mut typed = Box::pin(
            Agent
                .builder()
                .with_budget_hook(hook.clone())
                .on_receive_request(
                    async |_: UntypedMessage, reply: Responder<Value>, _| {
                        reply.respond(serde_json::json!({"source":"typed"}))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(typed_lines, |_| async {
                    futures::future::pending::<Result<(), agent_client_protocol::Error>>().await
                }),
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                _ = typed_entered.notified() => (),
                result = &mut typed => panic!("typed driver closed early: {result:?}"),
            }
        })
        .await
        .unwrap();
        let ticket = control.admitted_response("s:shared").unwrap();
        let actual = Arc::new(Mutex::new(Vec::new()));
        let captured = actual.clone();
        let raw_sink = futures::sink::unfold((), move |(), line: String| {
            captured.lock().unwrap().push(line);
            std::future::ready(Ok::<_, std::io::Error>(()))
        });
        let raw_lines = Lines::new(
            raw_sink,
            futures::stream::pending::<std::io::Result<String>>(),
        )
        .with_budget_hook(hook);
        let (raw_channel, raw_driver) = ConnectTo::<Agent>::into_channel_and_future(raw_lines);
        raw_channel
            .tx
            .unbounded_send(TransportFrame::parse_json(
                r#"{"jsonrpc":"2.0","id":"shared","result":{"source":"raw"}}"#,
            ))
            .unwrap();
        let mut raw_driver = Box::pin(raw_driver.unwrap());
        tokio::time::timeout(
            Duration::from_secs(3),
            std::future::poll_fn(|cx| {
                assert!(raw_driver.as_mut().poll(cx).is_pending());
                if actual.lock().unwrap().is_empty() {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            }),
        )
        .await
        .unwrap();
        assert!(control.ticket_flush(ticket).is_none());
        typed_release.notify_one();
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                receipt = control.wait_receipt(ticket) => {
                    assert_eq!(receipt, crate::sdk_transport::WriteReceipt::Written);
                }
                result = &mut typed => panic!("typed driver closed early: {result:?}"),
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn raw_response_does_not_select_a_new_owner_after_the_sink_blocks() {
        use agent_client_protocol::{Agent, ConnectTo, Lines, TransportFrame};
        let control = SdkTransportControl::new(1024);
        let hook = control.hook();
        let a_token = hook
            .admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        let a = control.admitted_response("s:shared").unwrap();
        hook.admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        let b = control.admitted_response("s:shared").unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = futures::sink::unfold(
            (entered.clone(), release.clone(), written.clone()),
            |(entered, release, written), line: String| async move {
                entered.notify_one();
                release.notified().await;
                written.lock().unwrap().push(line);
                Ok::<_, std::io::Error>((entered, release, written))
            },
        );
        let lines = Lines::new(sink, futures::stream::pending::<std::io::Result<String>>())
            .with_budget_hook(hook.clone());
        let (channel, driver) = ConnectTo::<Agent>::into_channel_and_future(lines);
        channel
            .tx
            .unbounded_send(TransportFrame::parse_json(
                r#"{"jsonrpc":"2.0","id":"shared","result":null}"#,
            ))
            .unwrap();
        let mut driver = driver.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                _ = entered.notified() => (),
                result = &mut driver => panic!("driver closed early: {result:?}"),
            }
        })
        .await
        .unwrap();
        // The raw frame started with two candidates and must not acquire B
        // after A retires, even though B is now the only pending candidate.
        hook.rollback(a_token);
        assert_eq!(control.snapshot().internal_queued_items, 1);
        release.notify_one();
        assert!(driver.request_finish());
        tokio::time::timeout(Duration::from_secs(3), driver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(written.lock().unwrap().len(), 1);
        assert!(control.ticket_flush(a).is_none());
        assert!(control.ticket_flush(b).is_none());
        assert_eq!(control.snapshot().internal_queued_items, 0);
    }

    #[tokio::test]
    async fn raw_response_does_not_lose_a_pending_collision_after_rollback() {
        let control = SdkTransportControl::new(1024);
        let hook = control.hook();
        let a_token = hook
            .admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        hook.admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        let b = control.admitted_response("s:shared").unwrap();
        hook.rollback(a_token);
        let line = write_raw_frame(hook, r#"{"jsonrpc":"2.0","id":"shared","result":null}"#).await;
        assert_eq!(line["id"], "shared");
        assert!(control.ticket_flush(b).is_none());
    }

    #[tokio::test]
    async fn separate_controls_keep_same_response_ids_isolated() {
        let a = SdkTransportControl::new(1024);
        let b = SdkTransportControl::new(1024);
        a.hook()
            .admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        b.hook()
            .admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        let at = a.admitted_response("s:shared").unwrap();
        let bt = b.admitted_response("s:shared").unwrap();
        let frame =
            write_raw_frame(b.hook(), r#"{"jsonrpc":"2.0","id":"shared","result":{}}"#).await;
        assert_eq!(frame["id"], "shared");
        assert!(
            a.ticket_flush(at).is_none(),
            "another connection cannot settle A"
        );
        assert!(b.ticket_flush(bt).is_some());
        a.hook().rollback(1);
    }

    #[tokio::test]
    async fn shared_control_cannot_attribute_same_id_to_another_connection() {
        use agent_client_protocol::{Agent, ConnectTo, Lines, TransportFrame};
        let control = SdkTransportControl::new(1024);
        let a = OrderedOutbox::with_control(control.clone(), ServerLimits::default());
        let b = OrderedOutbox::with_control(control.clone(), ServerLimits::default());
        a.hook()
            .admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        let at = control.admitted_response("s:shared").unwrap();
        let bt_token = b
            .hook()
            .admit(AdmitKind::Response("s:shared".into()), 64)
            .unwrap();
        let bt = control.admitted_response("s:shared").unwrap();
        assert_eq!(a.remembered_response("s:shared"), Some(at));
        assert_eq!(b.remembered_response("s:shared"), Some(bt));
        a.hook().rollback(bt_token);
        assert_eq!(control.snapshot().internal_queued_items, 2);

        let actual = Arc::new(Mutex::new(Vec::new()));
        let capture = actual.clone();
        let sink = futures::sink::unfold((), move |(), line: String| {
            capture.lock().unwrap().push(line);
            std::future::ready(Ok::<_, std::io::Error>(()))
        });
        let lines = Lines::new(sink, futures::stream::pending::<std::io::Result<String>>())
            .with_budget_hook(b.hook());
        let (channel, driver) = ConnectTo::<Agent>::into_channel_and_future(lines);
        channel
            .tx
            .unbounded_send(TransportFrame::parse_json(
                r#"{"jsonrpc":"2.0","id":"shared","result":{"source":"B"}}"#,
            ))
            .unwrap();
        let mut driver = driver.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                receipt = control.wait_receipt(bt) => receipt,
                finished = &mut driver => panic!("driver closed early: {finished:?}"),
            }
        })
        .await;
        assert_eq!(result.unwrap(), crate::sdk_transport::WriteReceipt::Written);
        let frame: Value = serde_json::from_str(&actual.lock().unwrap()[0]).unwrap();
        assert_eq!(frame["result"]["source"], "B");
        assert!(
            control.ticket_flush(at).is_none(),
            "connection B cannot confirm connection A"
        );
        assert!(control.ticket_flush(bt).is_some());
        // B returned its own slot and bytes. The shared control still has A's
        // unresolved response while the physical writer remains open.
        assert_eq!(control.snapshot().internal_queued_items, 1);
        assert_eq!(control.snapshot().internal_queued_bytes, 64);
        let _ = driver.request_finish();
        tokio::time::timeout(Duration::from_secs(3), driver)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn physical_close_preserves_written_receipt_and_rejects_new_work() {
        use agent_client_protocol::{Agent, Lines, TransportTermination, UntypedMessage};
        let outbox = OrderedOutbox::new(ServerLimits::default());
        let params = serde_json::json!({"value":1});
        let ticket = outbox
            .reserve_business_notification("test/update", params.clone())
            .unwrap();
        let written = Arc::new(Mutex::new(Vec::<String>::new()));
        let outgoing = futures::sink::unfold(written.clone(), |written, line: String| async move {
            written.lock().unwrap().push(line);
            Ok::<_, std::io::Error>(written)
        });
        let incoming = futures::stream::pending::<std::io::Result<String>>();
        let lines = Lines::new(outgoing, incoming).with_budget_hook(outbox.hook());
        tokio::time::timeout(
            Duration::from_secs(3),
            Agent
                .builder()
                .with_budget_hook(outbox.hook())
                .connect_with(lines, async |cx| {
                    cx.send_notification_with_context(
                        UntypedMessage::new("test/update", &params)?,
                        &outbox.notification_transfer(ticket),
                    )?;
                    Ok(())
                }),
        )
        .await
        .unwrap()
        .unwrap();
        {
            let actual = written.lock().unwrap();
            assert_eq!(actual.len(), 1);
            assert_eq!(
                serde_json::from_str::<Value>(&actual[0]).unwrap()["params"]["value"],
                1
            );
        }
        assert_eq!(
            outbox.control().termination(),
            Some(TransportTermination::Closed)
        );
        assert_eq!(
            outbox.control().wait_receipt(ticket).await,
            crate::sdk_transport::WriteReceipt::Written
        );
        assert!(outbox.hook().admit(AdmitKind::Other, 1).is_err());
        assert!(outbox
            .enqueue(OutboundAction::notification(
                "test/update",
                serde_json::json!({})
            ))
            .is_err());
        assert_eq!(outbox.queued_bytes(), 0);
    }

    #[tokio::test]
    async fn physical_close_retires_an_admitted_but_unwritten_ticket() {
        use agent_client_protocol::{ConnectTo, TransportTermination};
        let outbox = OrderedOutbox::new(ServerLimits::default());
        let ticket = outbox
            .enqueue(OutboundAction::notification(
                "test/update",
                serde_json::json!({}),
            ))
            .unwrap();
        outbox.hook().admit(AdmitKind::Notification, 32).unwrap();
        let outgoing = futures::sink::unfold((), |(), _line: String| async {
            Ok::<_, std::io::Error>(())
        });
        let incoming = futures::stream::pending::<std::io::Result<String>>();
        let lines =
            agent_client_protocol::Lines::new(outgoing, incoming).with_budget_hook(outbox.hook());
        let (_channel, driver) =
            ConnectTo::<agent_client_protocol::Agent>::into_channel_and_future(lines);
        let mut driver = driver.unwrap();
        assert!(driver.request_finish());
        tokio::time::timeout(Duration::from_secs(3), driver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outbox.control().wait_receipt(ticket).await,
            crate::sdk_transport::WriteReceipt::TransportEnded(TransportTermination::Closed)
        );
        assert!(outbox.control().ticket_flush(ticket).is_none());
        assert_eq!(outbox.queued_bytes(), 0);
    }
}

impl OutboxState {
    fn settle_frame(&self, account: &FlushAccount, written: bool, response: ReceiptKind) {
        let tokens = self
            .control
            .settle_frame(self.identity, account, written, response);
        self.release_settled_tokens(&tokens);
    }

    fn release_settled_tokens(&self, tokens: &[u64]) {
        if tokens.is_empty() {
            return;
        }
        let mut items = self.items.lock().expect("outbox items");
        for &token in tokens {
            let had_reservation = items
                .reservations
                .iter()
                .any(|reservation| reservation.token == Some(token));
            let had_unmatched = items.unmatched.remove(&token);
            if had_reservation || had_unmatched {
                items.admitted_items = items.admitted_items.saturating_sub(1);
            }
            if had_reservation {
                items
                    .reservations
                    .retain(|reservation| reservation.token != Some(token));
            }
        }
    }
}

fn claim_index(items: &ItemAccount, kind: &AdmitKind) -> Option<usize> {
    if let AdmitKind::Response(id) = kind {
        if let Some(index) = items.reservations.iter().position(|reservation| {
            !reservation.admitted
                && !reservation.claimed
                && reservation.kind == ReserveKind::Reply
                && reservation.response_id.as_deref() == Some(id.as_str())
        }) {
            return Some(index);
        }
    }
    items.reservations.iter().position(|reservation| {
        !reservation.admitted && !reservation.claimed && reservation_matches(kind, reservation)
    })
}

fn reservation_matches(kind: &AdmitKind, reservation: &Reservation) -> bool {
    match kind {
        AdmitKind::Notification => reservation.kind == ReserveKind::Notification,
        AdmitKind::Request => reservation.kind == ReserveKind::Request,
        // An unbound reply still matches whichever response arrives next.
        // A bound reply is claimed only by `claim_index`'s id match above.
        AdmitKind::Response(_) => {
            reservation.kind == ReserveKind::Reply && reservation.response_id.is_none()
        }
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
        let identity = control.register_outbox();
        let hook = control.hook();
        Self {
            state: Arc::new(OutboxState {
                control,
                identity,
                hook,
                limits,
                #[cfg(test)]
                after_notification_admission: Mutex::new(None),
                items: Mutex::new(ItemAccount {
                    reserved_items: 0,
                    reserved_bytes: 0,
                    admitted_items: 0,
                    reservations: VecDeque::new(),
                    unmatched: HashSet::new(),
                    remembered: HashMap::new(),
                }),
            }),
        }
    }

    pub fn control(&self) -> SdkTransportControl {
        self.state.control.clone()
    }

    #[cfg(test)]
    pub(crate) fn after_notification_admission(&self, barrier: impl FnOnce() + Send + 'static) {
        *self.state.after_notification_admission.lock().unwrap() = Some(Box::new(barrier));
    }

    pub fn hook(&self) -> SharedBudgetHook {
        self.state.clone()
    }

    pub fn bind_content_budget(&self, budget: Arc<protocol::ContentBudget>) {
        self.state.control.bind_content_budget(budget);
    }

    /// Exact remaining data-item admission capacity, including reservations.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn notification_slots_for_test(&self) -> usize {
        let items = self.state.items.lock().expect("outbox items");
        self.state
            .limits
            .outbound_items
            .saturating_sub(self.state.limits.outbound_reserved_items)
            .saturating_sub(items.reserved_items.saturating_add(items.admitted_items))
    }

    pub fn queued_bytes(&self) -> usize {
        let items = self.state.items.lock().expect("outbox items");
        items
            .reserved_bytes
            .saturating_add(self.state.control.internal_queued_bytes())
    }

    pub fn remembered_response(&self, id: &str) -> Option<WriteTicket> {
        self.state
            .items
            .lock()
            .expect("outbox items")
            .remembered
            .get(id)
            .copied()
    }

    pub fn enqueue(&self, action: OutboundAction) -> AcpResult<WriteTicket> {
        self.enqueue_reserved(action, None, None)
    }

    /// Check the complete prompt start against one snapshot of the data lane.
    /// The acceptance reply may still be queued when the pump admits the updates.
    pub(crate) fn preflight_prompt_start(
        &self,
        rpc: RpcToken,
        updates: usize,
        bytes: usize,
    ) -> AcpResult<()> {
        let items = self.state.items.lock().expect("outbox items");
        if !items.fits(
            false,
            updates.saturating_add(1),
            bytes.saturating_add(OutboundAction::Reply(rpc).estimated_bytes()),
            &self.state.limits,
            self.state.control.internal_queued_bytes(),
        ) {
            return Err(ProtocolError::internal("outbound budget exceeded"));
        }
        Ok(())
    }

    pub(crate) fn reserve_business_notification(
        &self,
        method: &str,
        params: Value,
    ) -> AcpResult<WriteTicket> {
        let bytes = agent_client_protocol::accounted_notification_bytes(method, &params);
        self.enqueue_reserved(
            OutboundAction::notification(method, params),
            None,
            Some(bytes),
        )
    }

    /// Reserve a prompt reply that only this request's wire id can claim.
    pub fn enqueue_reply(&self, token: RpcToken, wire_id: &str) -> AcpResult<WriteTicket> {
        self.enqueue_reserved(
            OutboundAction::Reply(token),
            Some(wire_id.to_string()),
            None,
        )
    }

    fn enqueue_reserved(
        &self,
        action: OutboundAction,
        response_id: Option<String>,
        business_bytes: Option<usize>,
    ) -> AcpResult<WriteTicket> {
        let bytes = business_bytes.unwrap_or_else(|| action.estimated_bytes());
        let control = action.is_control();
        let kind = match action.kind_tag() {
            1 if business_bytes.is_some() => ReserveKind::BusinessNotification,
            1 => ReserveKind::Notification,
            2 => ReserveKind::Request,
            _ => ReserveKind::Reply,
        };
        let mut items = self.state.items.lock().expect("outbox items");
        let inner_bytes = self.state.control.internal_queued_bytes();
        if !items.fits(control, 1, bytes, &self.state.limits, inner_bytes) {
            return Err(ProtocolError::internal("outbound budget exceeded"));
        }
        let ticket = self.state.control.reserve_ticket()?;
        items.reserved_items = items.reserved_items.saturating_add(1);
        items.reserved_bytes = items.reserved_bytes.saturating_add(bytes);
        items.reservations.push_back(Reservation {
            bytes,
            control,
            kind,
            claimed: false,
            admitted: false,
            ticket,
            token: None,
            response_id,
        });
        Ok(ticket)
    }

    /// Drop a reservation that never reached the SDK. Admitted work is rolled
    /// back by the hook instead.
    pub(crate) fn release_unsent(&self, ticket: WriteTicket) {
        let mut items = self.state.items.lock().expect("outbox items");
        let Some(index) = items
            .reservations
            .iter()
            .position(|reservation| reservation.ticket == ticket && !reservation.admitted)
        else {
            return;
        };
        let reservation = items
            .reservations
            .remove(index)
            .expect("indexed reservation");
        items.reserved_items = items.reserved_items.saturating_sub(1);
        items.reserved_bytes = items.reserved_bytes.saturating_sub(reservation.bytes);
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
