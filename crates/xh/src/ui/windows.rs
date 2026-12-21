//! Windows terminal integration for the shared TUI.
//!
//! Keys, mouse movement, resize, and paste arrive through crossterm's
//! `EventStream`. This module only adds the Windows console control signals
//! from tokio and tolerates consoles that cannot enable bracketed paste.

use anyhow::{Context, Result};
use crossterm::event::EnableBracketedPaste;
use std::io::{self, Stdout};
use tokio::signal::windows::{
    CtrlBreak, CtrlC, CtrlClose, CtrlShutdown, ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown,
};

/// Console control events that should detach the TUI cleanly.
pub(super) struct Signals {
    ctrl_c: CtrlC,
    ctrl_break: CtrlBreak,
    ctrl_close: CtrlClose,
    ctrl_shutdown: CtrlShutdown,
}

impl Signals {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            ctrl_c: ctrl_c().context("watch terminal input")?,
            ctrl_break: ctrl_break().context("watch terminal interrupt")?,
            ctrl_close: ctrl_close().context("watch terminal close")?,
            ctrl_shutdown: ctrl_shutdown().context("watch terminal shutdown")?,
        })
    }

    pub(super) async fn recv(&mut self) {
        tokio::select! {
            _ = self.ctrl_c.recv() => {}
            _ = self.ctrl_break.recv() => {}
            _ = self.ctrl_close.recv() => {}
            _ = self.ctrl_shutdown.recv() => {}
        }
    }
}

/// Bracketed paste requires virtual terminal sequences. Legacy Windows
/// consoles report `Unsupported`; pasted keys and clipboard paste still work.
pub(super) fn enable_bracketed_paste(stdout: &mut Stdout) -> Result<()> {
    match crossterm::execute!(stdout, EnableBracketedPaste) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(()),
        Err(error) => Err(error).context("enable bracketed paste"),
    }
}
