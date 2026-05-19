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
use std::os::fd::OwnedFd;

use crate::types::PortalHandle;

/// Hand back a usable PipeWire connection + node id for the chosen monitor.
/// The portal dialog appears here on first use.
pub async fn open() -> Result<PortalHandle> {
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
                .set_restore_token(None)
                .set_persist_mode(PersistMode::DoNot),
        )
        .await
        .context("portal select_sources")?;

    let response = proxy
        .start(&session, None, Default::default())
        .await
        .context("portal start")?
        .response()
        .context("portal start response")?;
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
