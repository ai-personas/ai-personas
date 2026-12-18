//! What an operation's local ID can acknowledge in a decision. This classifies
//! a proposal, not the outcome of a dispatched tool or the quality of an asset.
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq, Serialize)]
pub(in crate::neural) enum Channel {
    #[serde(rename = "maintenance.character")]
    PersonaMaintenance,
    #[serde(rename = "maintenance.archive")]
    AssetMaintenance,
}

fn channel_for(tool: &str) -> Option<Channel> {
    use Channel::{AssetMaintenance, PersonaMaintenance};
    Some(match tool {
        "persona.initialize"
        | "persona.patch"
        | "persona.assess"
        | "development.update"
        | "development.close" => PersonaMaintenance,
        "asset.save"
        | "asset.register"
        | "asset.import"
        | "asset.organize"
        | "asset.feedback"
        | "relationship.record"
        | "relationship.retire"
        | "geometry.install"
        | "command.install" => AssetMaintenance,
        _ => return None,
    })
}

impl Channel {
    pub(in crate::neural) fn required(self, tool: &str) -> bool {
        channel_for(tool) == Some(self)
    }
}

pub(super) fn descriptor(tool: &str) -> Option<Value> {
    channel_for(tool).map(|slot| json!({"slot": slot, "kind": "change"}))
}
