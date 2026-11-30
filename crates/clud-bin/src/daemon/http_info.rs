use super::*;

pub struct ApiInfo {
    pub pid: u32,
    pub port: Option<u16>,
    pub token: Option<String>,
    pub version: Option<String>,
}

#[derive(serde::Serialize)]
pub(crate) struct ApiDiscovery<'a> {
    pub base_url: String,
    pub token: &'a str,
    pub pid: u32,
    pub version: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub struct ApiEndpoint<'a> {
    pub port: u16,
    pub token: &'a str,
}

impl ApiEndpoint<'_> {
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl ApiInfo {
    pub fn endpoint(&self) -> Option<ApiEndpoint<'_>> {
        Some(ApiEndpoint {
            port: self.port?,
            token: self.token.as_deref()?,
        })
    }

    pub(crate) fn discovery(&self) -> Option<ApiDiscovery<'_>> {
        let endpoint = self.endpoint()?;
        Some(ApiDiscovery {
            base_url: endpoint.base_url(),
            token: endpoint.token,
            pid: self.pid,
            version: self.version.as_deref(),
        })
    }
}

pub fn read_dashboard_port(state_dir: &Path) -> io::Result<Option<u16>> {
    let info = read_json_file::<DaemonInfo>(&daemon_info_path(state_dir))?;
    Ok(info.dashboard_port)
}

/// Re-export the typed info read by the `clud ui` CLI. Kept narrow so the
/// CLI layer doesn't depend on the (internal) `DaemonInfo` struct.
pub fn read_dashboard_info(state_dir: &Path) -> io::Result<DashboardInfo> {
    let info = read_json_file::<DaemonInfo>(&daemon_info_path(state_dir))?;
    Ok(DashboardInfo {
        pid: info.pid,
        ipc_port: info.port,
        dashboard_port: info.dashboard_port,
        dashboard_token: info.dashboard_token,
    })
}

pub fn read_api_info(state_dir: &Path) -> io::Result<ApiInfo> {
    let info = read_json_file::<DaemonInfo>(&daemon_info_path(state_dir))?;
    Ok(ApiInfo {
        pid: info.pid,
        port: info.dashboard_port,
        token: info.api_token,
        version: info.version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_the_discovery_wire_shape_and_requires_credentials() {
        let mut info = ApiInfo {
            pid: 42,
            port: Some(8080),
            token: None,
            version: None,
        };
        assert!(info.discovery().is_none());
        info.token = Some("test-token".into());
        assert_eq!(
            serde_json::to_value(info.discovery()).unwrap(),
            serde_json::json!({
                "base_url": "http://127.0.0.1:8080",
                "token": "test-token",
                "pid": 42,
                "version": null,
            })
        );
    }
}
