//! Character-vault maintenance channel classification for decision validation
//! and tool descriptors (`maintenance.character`).
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub(in crate::neural) enum Channel {
    #[serde(rename = "maintenance.character")]
    PersonaMaintenance,
}

fn channel_for(tool: &str) -> Option<Channel> {
    matches!(
        tool,
        "persona.initialize"
            | "persona.patch"
            | "persona.assess"
            | "development.update"
            | "development.close"
    )
    .then_some(Channel::PersonaMaintenance)
}

impl Channel {
    pub(in crate::neural) fn required(self, tool: &str) -> bool {
        channel_for(tool) == Some(self)
    }
}

pub(super) fn descriptor(tool: &str) -> Option<Value> {
    channel_for(tool).map(|slot| {
        json!({
            "slot": slot,
            "required": {"kind": "detailed", "character": {"kind": "change"}}
        })
    })
}
