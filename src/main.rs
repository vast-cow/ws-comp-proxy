use clap::Parser;
use codex_ws_proxy::{Config, serve};
use std::process::ExitCode;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> ExitCode {
    let config = Config::parse();
    let Ok(listener) = TcpListener::bind(config.listen).await else {
        eprintln!("could not bind the listening socket");
        return ExitCode::FAILURE;
    };
    serve(listener, config).await;
    ExitCode::SUCCESS
}
