use std::path::PathBuf;

use anyhow::{Context, Result};
use tracing_subscriber::EnvFilter;
use webstudio_relay::{DEFAULT_PORT, Relay};

const USAGE: &str = "Usage: webstudio-relay [--data-dir <folder>] [--port <port>]";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "webstudio_relay=info".into()),
        )
        .init();
    let mut data_dir = PathBuf::from("webstudio-relay-data");
    let mut port = DEFAULT_PORT;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let value = arguments.next().context(USAGE)?;
        match argument.as_str() {
            "--data-dir" => data_dir = value.into(),
            "--port" => port = value.parse().context(USAGE)?,
            _ => anyhow::bail!(USAGE),
        }
    }
    let relay = Relay::start(&data_dir, port).await?;
    tracing::info!("open {}", relay.start_url());
    tokio::signal::ctrl_c().await?;
    Ok(())
}
