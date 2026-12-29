use crate::domain::errors::WorkspaceError;
use crate::domain::models::McpConnectionInfo;

fn clean_executable_path(raw: String) -> String {
    // Strip any Windows extended-length UNC prefix (`\\?\C:\...`) so CLI tools
    // (`claude mcp add`, `codex mcp add`) and Electron/Node `spawn` accept it.
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

fn current_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

/// Returns the running executable's path and `--mcp` argument so the UI can
/// render ready-to-copy MCP snippets for local agent hosts.
#[tauri::command]
pub fn get_mcp_connection_info() -> Result<McpConnectionInfo, WorkspaceError> {
    let exe = std::env::current_exe()
        .map_err(|e| WorkspaceError::NotFound(format!("current executable: {e}")))?;
    let command = clean_executable_path(exe.to_string_lossy().into_owned());
    Ok(McpConnectionInfo {
        command,
        args: vec!["--mcp".to_string()],
        platform: current_platform().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_verbatim_unc_prefix_when_present() {
        assert_eq!(
            clean_executable_path(r"\\?\C:\Users\me\AppData\Local\myspace\myspace.exe".into()),
            r"C:\Users\me\AppData\Local\myspace\myspace.exe"
        );
        assert_eq!(
            clean_executable_path("/Applications/myspace.app/Contents/MacOS/myspace".into()),
            "/Applications/myspace.app/Contents/MacOS/myspace"
        );
    }

    #[test]
    fn connection_info_resolves_non_empty_current_exe_and_mcp_flag() {
        let info = get_mcp_connection_info().expect("current_exe resolves");
        assert!(!info.command.is_empty());
        assert!(!info.command.starts_with(r"\\?\"));
        assert_eq!(info.args, vec!["--mcp".to_string()]);
        assert!(["macos", "windows", "linux"].contains(&info.platform.as_str()));
    }
}
