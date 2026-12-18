use super::{expected_projected_form_schema, AcpTestRig, ACCEPTED};
use crate::method_executor::{Direction, RpcLedger};
use serde_json::{json, Value};

pub(super) struct ClientFormReply {
    connection: acp::ConnectionId,
    reply_ordinal: usize,
}

impl ClientFormReply {
    pub(super) fn ordinal_on(&self, rig: &AcpTestRig) -> Option<usize> {
        (self.connection == rig.gateway().connection_id()).then_some(self.reply_ordinal)
    }
}

fn unique<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn selected_request<'a>(frames: &'a [Value], method: &str) -> Option<(usize, &'a Value)> {
    let request = unique(
        frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f["method"] == method),
    )?;
    let id = request.1.get("id")?;
    if !id.is_i64() && !id.is_string() {
        return None;
    }
    let _ = unique(
        frames
            .iter()
            .filter(|f| f.get("method").is_some() && f.get("id") == Some(id)),
    )?;
    Some(request)
}

fn reply<'a>(frames: &'a [Value], request: &Value) -> Option<(usize, &'a Value)> {
    let id = request.get("id")?;
    unique(
        frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.get("method").is_none() && f.get("id") == Some(id)),
    )
}

fn select(version: u32, sent: &[Value], received: &[Value], dispatched: &[usize]) -> Option<usize> {
    if received.len() != dispatched.len()
        || sent
            .iter()
            .chain(received)
            .any(|f| !f.is_object() || f["jsonrpc"] != "2.0")
    {
        return None;
    }
    let (init_tx, init) = selected_request(sent, "initialize")?;
    let (init_rx, initialized) = reply(received, init)?;
    let (new_tx, new) = selected_request(sent, "session/new")?;
    let (new_rx, opened) = reply(received, new)?;
    let (form_rx, form) = selected_request(received, "elicitation/create")?;
    let (reply_tx, actual) = reply(sent, form)?;
    // Zero-based indices refer to one direction. Counts are completed client
    // writes observed at the moment each incoming frame was dispatched.
    if !(init_tx < dispatched[init_rx]
        && dispatched[init_rx] <= new_tx
        && new_tx < dispatched[new_rx]
        && new_rx < form_rx
        && dispatched[form_rx] <= reply_tx)
    {
        return None;
    }
    let caps = match version {
        1 => "clientCapabilities",
        2 => "capabilities",
        _ => return None,
    };
    if init["params"]["protocolVersion"] != version
        || initialized["result"]["protocolVersion"] != version
        || !init["params"][caps]["elicitation"]["form"].is_object()
        || initialized.get("error").is_some()
        || opened.get("error").is_some()
    {
        return None;
    }
    let session = opened["result"]["sessionId"].as_str()?;
    if session.trim().is_empty()
        || form["params"]["sessionId"].as_str() != Some(session)
        || form["params"]["mode"] != "form"
        || form["params"]["requestedSchema"] != expected_projected_form_schema()
        || form["params"].get("url").is_some()
        || form["params"].get("elicitationId").is_some()
    {
        return None;
    }
    let expected = json!({"jsonrpc":"2.0","id":form["id"],"result":{"action":"accept","content":{"q1":ACCEPTED}}});
    (actual == &expected).then_some(reply_tx + 1)
}

// Private constructor: the caller supplies only a live rig. The selected
// exchange and its causal watermark come from the same sealed peer.
pub(super) fn observe(rig: &AcpTestRig) -> Option<ClientFormReply> {
    if !crate::method_executor::has_locked_schema(include_str!("../../../../Cargo.lock")) {
        return None;
    }
    let sent = rig.strict_sent_frames()?;
    let received = &rig.trace().frames;
    let dispatched = rig.sealed_dispatch_counts()?;
    let reply_ordinal = validate(rig.protocol_flavor().version(), &sent, received, dispatched)?;
    Some(ClientFormReply {
        connection: rig.gateway().connection_id(),
        reply_ordinal,
    })
}

fn validate(
    version: u32,
    sent: &[Value],
    received: &[Value],
    dispatched: &[usize],
) -> Option<usize> {
    let mut ledger = RpcLedger::default();
    let mut previous = 0;
    for (count, frame) in dispatched.iter().zip(received) {
        for written in sent.get(previous..*count)? {
            ledger.observe(Direction::ClientToAgent, written.clone());
        }
        ledger.observe(Direction::AgentToClient, frame.clone());
        previous = *count;
    }
    for written in sent.get(previous..)? {
        ledger.observe(Direction::ClientToAgent, written.clone());
    }
    ledger.validate().ok()?;
    select(version, sent, received, dispatched)
}

pub(super) fn check_rejections(rig: &AcpTestRig) {
    let sent = rig.strict_sent_frames().unwrap();
    let recv = &rig.trace().frames;
    let times = rig.sealed_dispatch_counts().unwrap();
    let v = rig.protocol_flavor().version();
    let (idx, form) = selected_request(recv, "elicitation/create").unwrap();
    let (pos, _) = reply(&sent, form).unwrap();
    let mut early = times.to_vec();
    early[idx] = pos + 1;
    assert!(validate(v, &sent, recv, &early).is_none());
    let mut other = recv.clone();
    other[idx]["params"]["sessionId"] = json!("unrelated");
    assert!(validate(v, &sent, &other, times).is_none());
    let mut other = recv.clone();
    other[idx]["params"]["mode"] = json!("url");
    assert!(validate(v, &sent, &other, times).is_none());
    let mut other = recv.clone();
    other[idx]["id"] = json!(7);
    let mut input = sent.clone();
    input[pos]["id"] = json!("7");
    assert!(validate(v, &input, &other, times).is_none());
    let mut input = sent.clone();
    input[pos]["result"]["action"] = json!("decline");
    assert!(validate(v, &input, recv, times).is_none());
    let mut duplicate = recv.clone();
    let mut duplicate_times = times.to_vec();
    duplicate.push(form.clone());
    duplicate_times.push(sent.len());
    assert!(validate(v, &sent, &duplicate, &duplicate_times).is_none());
    duplicate.last_mut().unwrap()["method"] = json!("other/method");
    assert!(validate(v, &sent, &duplicate, &duplicate_times).is_none());
    let mut opposite_received = recv.clone();
    let mut opposite_sent = sent.clone();
    opposite_received.push(sent[pos].clone());
    duplicate_times = times.to_vec();
    duplicate_times.push(sent.len() + 1);
    opposite_sent
        .push(json!({"jsonrpc":"2.0","id":form["id"],"method":"session/list","params":{}}));
    assert_eq!(
        validate(v, &opposite_sent, &opposite_received, &duplicate_times),
        Some(pos + 1)
    );
    opposite_sent.remove(pos);
    for count in &mut duplicate_times {
        if *count > pos {
            *count -= 1;
        }
    }
    assert!(validate(v, &opposite_sent, &opposite_received, &duplicate_times).is_none());
    assert!(validate(if v == 1 { 2 } else { 1 }, &sent, recv, times).is_none());
}
