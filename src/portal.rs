//! XDG Desktop Portal Screencast handshake.
//!
//! Opens a session, asks the user to pick a monitor, and returns the
//! PipeWire fd + node id that downstream code uses to attach a video
//! stream. Always restricts the source picker to monitors so the Elgato
//! capture card never appears in the GNOME selection dialog.

use anyhow::{Context as _, Result};
use ashpd::desktop::{
    PersistMode,
    screencast::{
        CursorMode, Screencast, SelectSourcesOptions, SourceType, Stream as ScreencastStream,
    },
};
use enumflags2::BitFlags;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::Path;

use crate::types::PortalHandle;

/// Hand back a usable PipeWire connection + node id for the chosen monitor.
///
/// If `token_path` is provided and the file exists, the saved restore token
/// is replayed — the portal then reuses the previously-chosen monitor
/// without prompting. After a successful start, the token returned by the
/// portal (which may be the same one or a refreshed value) is written back
/// to `token_path`. First-time runs still show the picker dialog.
pub async fn open(token_path: Option<&Path>) -> Result<PortalHandle> {
    let stored_token = token_path
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if stored_token.is_some() {
        tracing::info!("portal: reusing stored screencast token");
    }

    let proxy = Screencast::new().await.context("creating Screencast proxy")?;
    let session = proxy
        .create_session(Default::default())
        .await
        .context("portal create_session")?;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::Embedded)
                .set_sources(BitFlags::from(SourceType::Monitor))
                .set_multiple(false)
                .set_restore_token(stored_token.as_deref())
                .set_persist_mode(PersistMode::ExplicitlyRevoked),
        )
        .await
        .context("portal select_sources")?;

    let response = proxy
        .start(&session, None, Default::default())
        .await
        .context("portal start")?
        .response()
        .context("portal start response")?;

    // Persist whatever token the portal handed back (may be the same one,
    // may be a refreshed value). Failures are non-fatal — next run just
    // shows the picker again.
    if let (Some(path), Some(token)) = (token_path, response.restore_token()) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        match fs::write(path, token) {
            Ok(()) => tracing::info!(path = %path.display(), "portal: token saved"),
            Err(e) => tracing::warn!("portal: failed to save token to {}: {e}", path.display()),
        }
    }

    let stream: ScreencastStream = response
        .streams()
        .first()
        .ok_or_else(|| anyhow::anyhow!("portal returned no streams"))?
        .to_owned();
    let node_id = stream.pipe_wire_node_id();

    let pw_fd: OwnedFd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .context("portal open_pipe_wire_remote")?;

    Ok(PortalHandle { pw_fd, node_id })
}
