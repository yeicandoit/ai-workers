//! Local Unix adapter for routing an authorized ticket through Codex workers.

pub mod agents;

use serde::{Deserialize, Serialize};

/// Ticket data sent to the supervisor and its selected worker. Do not include secrets.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Issue {
    pub key: String,
    pub issue_type: String,
    pub summary: String,
    pub description: String,
    pub request: String,
}
