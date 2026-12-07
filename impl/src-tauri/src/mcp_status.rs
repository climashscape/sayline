//! Read-only facts about the `sayline-mcp` companion binary.
//!
//! The app must not touch `~/.zcode`: the MCP registration lives in the ZCode
//! config, which belongs to ZCode. This module only inspects the local state so
//! the settings page can tell the user what is installed and hand them a
//! registration snippet to paste themselves.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, serde::Serialize)]
pub struct McpStatus {
    /// Configured binary path, as stored in `settings.json`.
    pub binary_path: String,
    /// The path exists and is a regular file.
    pub binary_found: bool,
    /// The file has an executable bit for the current user.
    pub binary_executable: bool,
    /// `sayline` is present in the ZCode MCP config. Only the key list is read;
    /// no values, tokens or unrelated servers are exposed.
    pub registered_in_zcode: bool,
    /// Path of the config that was inspected, for the user to open themselves.
    pub zcode_config_path: String,
    /// Why the registration state is unknown, when it could not be read.
    pub config_note: Option<String>,
    /// Ready-to-paste snippet for `~/.zcode/cli/config.json`.
    pub registration_snippet: String,
}

pub fn status(binary_path: &str) -> McpStatus {
    let path = Path::new(binary_path);
    let binary_found = path.is_file();
    let binary_executable = binary_found && is_executable(path);
    let config = zcode_config_path();
    let (registered_in_zcode, config_note) = inspect_zcode_registration(&config);

    McpStatus {
        binary_path: binary_path.to_string(),
        binary_found,
        binary_executable,
        registered_in_zcode,
        zcode_config_path: config.display().to_string(),
        config_note,
        registration_snippet: snippet(binary_path),
    }
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|meta| meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn zcode_config_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".zcode").join("cli").join("config.json")
}

/// Reads only the key list under `mcp.servers`. A parse failure is reported as
/// "unknown" instead of being turned into a false negative.
fn inspect_zcode_registration(config: &Path) -> (bool, Option<String>) {
    let raw = match std::fs::read_to_string(config) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (false, Some("ZCode 配置文件不存在".to_string()))
        }
        Err(error) => return (false, Some(format!("无法读取 ZCode 配置: {error}"))),
    };
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(error) => return (false, Some(format!("ZCode 配置不是合法 JSON: {error}"))),
    };
    let registered = value
        .get("mcp")
        .and_then(|mcp| mcp.get("servers"))
        .and_then(|servers| servers.get("sayline"))
        .is_some();
    (registered, None)
}

fn snippet(binary_path: &str) -> String {
    let body = serde_json::json!({
        "type": "stdio",
        "command": binary_path,
        "args": [],
        "enabled": true,
        "timeoutMs": 3_600_000
    });
    serde_json::to_string_pretty(&body).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_snippet_points_at_the_configured_binary() {
        let snippet = snippet("/opt/custom/sayline-mcp");
        assert!(snippet.contains("/opt/custom/sayline-mcp"));
        assert!(snippet.contains("stdio"));
    }

    #[test]
    fn missing_config_is_not_an_error() {
        let (registered, note) = inspect_zcode_registration(Path::new("/nonexistent/config.json"));
        assert!(!registered);
        assert!(note.is_some());
    }
}
