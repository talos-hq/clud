//! Authenticated loopback transport for the daemon's HTTP API.

use serde::Serialize;
use serde_json::Value;

use crate::http_client::{Agent, AgentBuilder, Error, Request, Response};

use super::http::ApiEndpoint;

pub(super) struct ApiClient {
    base_url: String,
    authorization: String,
    agent: Agent,
}

impl ApiClient {
    pub fn new(endpoint: ApiEndpoint<'_>) -> Self {
        Self {
            base_url: endpoint.base_url(),
            authorization: format!("Bearer {}", endpoint.token),
            agent: AgentBuilder::new()
                .timeout(std::time::Duration::from_secs(30))
                .build(),
        }
    }

    pub fn get(&self, path: &str) -> Result<(u16, Value), String> {
        let request = self.agent.get(&format!("{}{path}", self.base_url));
        decode(self.authorize(request).call())
    }

    pub fn post(&self, path: &str, body: impl Serialize) -> Result<(u16, Value), String> {
        let request = self.agent.post(&format!("{}{path}", self.base_url));
        decode(self.authorize(request).send_json(body))
    }

    fn authorize(&self, request: Request) -> Request {
        request.set("Authorization", &self.authorization)
    }
}

fn decode(response: Result<Response, Error>) -> Result<(u16, Value), String> {
    let response = match response {
        Ok(response) | Err(Error::Status(_, response)) => response,
        Err(error) => return Err(format!("daemon API unreachable: {error}")),
    };
    let status = response.status();
    let value = response
        .into_string()
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    Ok((status, value))
}
