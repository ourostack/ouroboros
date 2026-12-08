//! Building transports from config and connecting with a bounded restart budget.

use super::{
    Client, ClientHandler, ClientOptions, HttpTransport, HttpTransportOptions, McpServerConfig,
    RestartBudget, SecretResolver, StdioTransport, Transport, TransportConfig,
};
use crate::error::Result;
use crate::oauth::BearerSource;
use std::sync::Arc;

impl McpServerConfig {
    /// Resolves secrets and opens the transport (spawning the child for stdio).
    pub fn open_transport(
        &self,
        secrets: &dyn SecretResolver,
        auth: Option<Arc<dyn BearerSource>>,
    ) -> Result<Box<dyn Transport>> {
        Ok(match self.resolved(secrets)? {
            TransportConfig::Stdio {
                command,
                args,
                env,
                cwd,
            } => Box::new(StdioTransport::spawn(
                &command,
                &args,
                &env,
                cwd.as_deref(),
            )?),
            TransportConfig::Http { url, headers } => Box::new(HttpTransport::new(
                &url,
                HttpTransportOptions {
                    headers,
                    auth,
                    ..HttpTransportOptions::default()
                },
            )),
        })
    }

    pub fn connect(
        &self,
        secrets: &dyn SecretResolver,
        handler: Arc<dyn ClientHandler>,
        options: ClientOptions,
        auth: Option<Arc<dyn BearerSource>>,
    ) -> Result<Client> {
        Client::connect(self.open_transport(secrets, auth)?, handler, options)
    }
}

/// Connects, and on failure starts the server again until the budget runs out.
pub fn connect_with_restarts(
    config: &McpServerConfig,
    secrets: &dyn SecretResolver,
    handler: &Arc<dyn ClientHandler>,
    options: &ClientOptions,
    auth: Option<Arc<dyn BearerSource>>,
    budget: &mut RestartBudget,
) -> Result<Client> {
    loop {
        match config.connect(secrets, Arc::clone(handler), options.clone(), auth.clone()) {
            Ok(client) => return Ok(client),
            Err(e) if !budget.try_restart() => return Err(e),
            Err(_) => {}
        }
    }
}
