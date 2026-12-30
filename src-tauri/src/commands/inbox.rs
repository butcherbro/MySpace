//! Remote Network Inbox Tauri commands (`ADR-0014`).

use std::sync::Arc;

use tauri::{AppHandle, Emitter, State};

use crate::commands::sync::SYNC_APPLIED_EVENT;
use crate::domain::errors::WorkspaceError;
use crate::inbox::{
    InboxEvents, InboxPullReport, InboxState, RelayStatusDto, RemoteInboxService,
    SaveInboxSettingsInput, TestInboxConnectionInput,
};
use crate::telemetry::instrument_async;

/// Tauri event emitted whenever [`InboxState`] changes.
pub const INBOX_STATE_EVENT: &str = "inbox-state";

/// Managed state for the Remote Inbox service (`None` only in recovery mode).
pub struct RemoteInboxManagedState {
    pub service: Option<Arc<RemoteInboxService>>,
    pub error: Option<String>,
}

impl RemoteInboxManagedState {
    fn get(&self) -> Result<Arc<RemoteInboxService>, WorkspaceError> {
        self.service.clone().ok_or_else(|| {
            WorkspaceError::Sync(
                self.error
                    .clone()
                    .unwrap_or_else(|| "Remote Inbox is not running".into()),
            )
        })
    }
}

/// Emits `inbox-state` and `sync-applied` events to the Tauri webview.
pub struct TauriInboxEvents(pub AppHandle);

impl InboxEvents for TauriInboxEvents {
    fn state(&self, state: &InboxState) {
        let _ = self.0.emit(INBOX_STATE_EVENT, state);
    }

    fn applied(&self, boards: &[String]) {
        let _ = self.0.emit(SYNC_APPLIED_EVENT, boards);
    }
}

#[tauri::command]
pub async fn get_inbox_state(
    inbox: State<'_, RemoteInboxManagedState>,
) -> Result<InboxState, WorkspaceError> {
    let svc = inbox.get()?;
    instrument_async("get_inbox_state", async move { svc.state().await }).await
}

#[tauri::command]
pub async fn save_inbox_settings(
    inbox: State<'_, RemoteInboxManagedState>,
    input: SaveInboxSettingsInput,
) -> Result<InboxState, WorkspaceError> {
    let svc = inbox.get()?;
    instrument_async("save_inbox_settings", async move {
        svc.save_settings(input).await
    })
    .await
}

#[tauri::command]
pub async fn test_inbox_connection(
    inbox: State<'_, RemoteInboxManagedState>,
    input: TestInboxConnectionInput,
) -> Result<RelayStatusDto, WorkspaceError> {
    let svc = inbox.get()?;
    instrument_async("test_inbox_connection", async move {
        svc.test_connection(input).await
    })
    .await
}

#[tauri::command]
pub async fn pull_inbox_now(
    inbox: State<'_, RemoteInboxManagedState>,
) -> Result<InboxPullReport, WorkspaceError> {
    let svc = inbox.get()?;
    instrument_async("pull_inbox_now", async move { svc.pull_once().await }).await
}
