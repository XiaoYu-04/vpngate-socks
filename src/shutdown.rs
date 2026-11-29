//! Shared SIGINT/SIGTERM handling.

use anyhow::{Context, Result};

pub async fn wait() -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("install SIGTERM handler")?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result.context("wait for Ctrl-C")?;
        }
        _ = terminate.recv() => {}
    }
    Ok(())
}
