//! Frames observed on one ACP connection.

use serde_json::Value;

#[derive(Debug, Default, Clone)]
pub struct Trace {
    pub frames: Vec<Value>,
    pub closed: bool,
}

impl Trace {
    #[allow(dead_code)]
    pub fn codes_for(&self, id: &str) -> Vec<i64> {
        self.matching(id)
            .filter_map(|frame| frame["error"]["code"].as_i64())
            .collect()
    }

    #[allow(dead_code)]
    pub fn matching<'a>(&'a self, id: &str) -> impl Iterator<Item = &'a Value> + 'a {
        let id = id.to_string();
        self.frames.iter().flat_map(move |frame| {
            let mut found = Vec::new();
            push_matching(frame, &id, &mut found);
            found
        })
    }

    pub fn contains_text(&self, needle: &str) -> bool {
        self.frames.iter().any(|frame| {
            serde_json::to_string(frame)
                .unwrap_or_default()
                .contains(needle)
        })
    }

    pub fn last_update_position(&self) -> usize {
        self.frames
            .iter()
            .rposition(|frame| frame["method"] == "session/update")
            .unwrap_or(usize::MAX)
    }

    pub fn prompt_response_position(&self) -> usize {
        self.frames
            .iter()
            .position(|frame| frame["result"]["stopReason"].is_string())
            .unwrap_or(0)
    }

    pub fn agent_text(&self) -> String {
        let mut text = String::new();
        for frame in &self.frames {
            if frame["method"] != "session/update" {
                continue;
            }
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] != "agent_message_chunk" {
                continue;
            }
            if let Some(chunk) = update["content"]["text"].as_str() {
                text.push_str(chunk);
            }
        }
        text
    }
}

#[allow(dead_code)]
fn push_matching<'a>(frame: &'a Value, id: &str, found: &mut Vec<&'a Value>) {
    if let Some(entries) = frame.as_array() {
        for entry in entries {
            push_matching(entry, id, found);
        }
        return;
    }
    if frame["id"].as_str() == Some(id)
        || serde_json::to_vec(&frame["id"]).is_ok_and(|encoded| encoded == id.as_bytes())
    {
        found.push(frame);
    }
}
