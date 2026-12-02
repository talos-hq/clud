//! Authenticated loopback transport for the daemon's HTTP API.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::http_client::{Agent, AgentBuilder, Error, Request, Response};

use super::http::ApiEndpoint;

pub(crate) struct ApiClient {
    base_url: String,
    authorization: String,
    agent: Agent,
}

impl ApiClient {
    pub fn new(endpoint: ApiEndpoint<'_>) -> Self {
        Self::with_timeout(endpoint, None, Duration::from_secs(30))
    }

    pub(crate) fn with_timeout(
        endpoint: ApiEndpoint<'_>,
        connect_timeout: Option<Duration>,
        overall_timeout: Duration,
    ) -> Self {
        let mut builder = AgentBuilder::new().timeout(overall_timeout);
        if let Some(connect) = connect_timeout {
            builder = builder.timeout_connect(connect);
        }
        Self {
            base_url: endpoint.base_url(),
            authorization: format!("Bearer {}", endpoint.token),
            agent: builder.build(),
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
