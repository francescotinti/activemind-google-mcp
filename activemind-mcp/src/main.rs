//! activemind-mcp — MCP server over stdio. See `--help`.

use std::sync::Arc;

use activemind_mcp::config::{resolve, Command, HELP};
use activemind_mcp::context::{Context, StandaloneHost};
use activemind_mcp::protocol::{serve, ServerInfo};

const NAME: &str = env!("CARGO_PKG_NAME");
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn fail(message: &str) -> ! {
    eprintln!("{NAME}: {message}");
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = |key: &str| std::env::var(key).ok();
    let read_file = |path: &str| {
        std::fs::read_to_string(path).map_err(|e| {
            activemind_utils::Error::new(
                activemind_utils::ErrorCode::IoError,
                format!("cannot read the configuration file {path}: {e}"),
            )
        })
    };
    let settings = match resolve(&args, &env, &read_file) {
        Ok(Command::Help) => {
            print!("{HELP}");
            return;
        }
        Ok(Command::Version) => {
            println!("{NAME} {VERSION}");
            return;
        }
        Ok(Command::Serve(settings)) => settings,
        Err(e) => fail(&e.message),
    };
    // A local server for one user: no confinement of the written files.
    activemind_utils::persist::allow_any_path();
    let ctx = Context::from_settings(&settings).unwrap_or_else(|e| fail(&e.message));
    let registry = ctx.registry();
    // stdout carries the protocol: everything else goes to stderr.
    if registry.is_empty() {
        eprintln!("{NAME}: no service is configured, the tool list is empty (see --help)");
    } else {
        eprintln!(
            "{NAME}: {} tools for {}",
            registry.len(),
            ctx.services().join(", ")
        );
    }
    serve(
        Arc::new(registry),
        Arc::new(ctx),
        Arc::new(StandaloneHost::from_settings(&settings)),
        ServerInfo {
            name: NAME,
            version: VERSION,
        },
    );
}
