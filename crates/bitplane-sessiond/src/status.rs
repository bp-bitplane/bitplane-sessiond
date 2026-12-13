//! `status`: what the instance's running daemon holds, for the gateway's
//! idle check.

use bitplane_protocol::agent::{AgentListResult, AgentState};
use bitplane_protocol::method;
use bitplane_protocol::session::SessionListResult;
use bitplane_protocol::subcommand::StatusLine;

use crate::client::Client;
use crate::paths::Dirs;
use crate::stdio::{self, StdioError};

/// Sessions and busy agents of the newest running version that accepts
/// this binary's `hello`.
pub async fn query(dirs: &Dirs) -> Result<StatusLine, Box<dyn std::error::Error>> {
    let running = stdio::running(dirs).await?;
    let client = Client::connect(&running.socket())
        .await
        .map_err(StdioError::Io)?;
    let hello = client.hello("bitplane-sessiond status").await?;
    let available = |namespace: &str| {
        hello
            .capabilities
            .iter()
            .any(|c| c.module == namespace && c.available)
    };
    let sessions = if available("session") {
        let list: SessionListResult =
            serde_json::from_value(client.call(method::SESSION_LIST, None).await?)?;
        list.sessions.len()
    } else {
        0
    };
    let busy_agents = if available("agent") {
        let list: AgentListResult =
            serde_json::from_value(client.call(method::AGENT_LIST, None).await?)?;
        list.agents
            .iter()
            .filter(|agent| agent.state == AgentState::Busy)
            .count()
    } else {
        0
    };
    Ok(StatusLine {
        sessions: sessions.try_into().unwrap_or(u32::MAX),
        busy_agents: busy_agents.try_into().unwrap_or(u32::MAX),
    })
}
