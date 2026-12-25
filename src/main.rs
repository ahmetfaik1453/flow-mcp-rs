mod assemble;
mod captions;
mod cdp;
mod chain;
mod chrome;
mod core;
mod flow;
mod gemini;
mod http;
mod mcp;
mod music;
mod platform;
mod playbook;
mod queue;
mod techniques;
mod util;

use std::env;
use std::process;
use std::sync::Arc;

use crate::chrome::get_flow_page;
use crate::core::LocalCore;
use crate::http::{start_server, CoreBackend, RemoteCore, ServerRole};
use crate::mcp::McpServer;
use crate::platform::{open_url, profile_dir, server_port};

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("");

    match cmd {
        "-v" | "--version" => {
            println!("flow-mcp 0.2.0 (rust)");
            return;
        }
        "-h" | "--help" => {
            println!("flow-mcp 0.2.0 — High-performance Rust MCP server for Google Flow");
            println!();
            println!("Usage:");
            println!("  flow-mcp           Start MCP JSON-RPC 2.0 server over stdio (+ localhost Studio)");
            println!("  flow-mcp login     Open dedicated Chrome profile on Google Flow to sign in");
            println!("  flow-mcp studio    Run standalone Studio web panel without an MCP client");
            println!("  flow-mcp --version Print version");
            return;
        }
        "login" => {
            match get_flow_page().await {
                Ok(page) => {
                    let _ = page.bring_to_front().await;
                    let url = page.url().await;
                    println!("Chrome is open on {}", url);
                    println!("Profile: {}", profile_dir().display());
                    println!("Sign in to Google in that window, then open or create a Flow project. The session is kept for next time.");
                }
                Err(e) => {
                    eprintln!("Login error: {}", e);
                    process::exit(1);
                }
            }
            return;
        }
        "studio" => {
            let local = Arc::new(LocalCore::new());
            let role = start_server(local).await;
            let port = server_port();
            let url = format!("http://127.0.0.1:{}", port);
            if role == ServerRole::None {
                eprintln!(
                    "Port {} is used by another program. Set FLOW_MCP_PORT to a free port.",
                    port
                );
                process::exit(1);
            }
            if role == ServerRole::Owner {
                println!("Flow Studio running at {} (Ctrl+C to stop)", url);
                open_url(&url);
                let _ = tokio::signal::ctrl_c().await;
            } else {
                println!("Flow Studio is already served by Claude's flow-mcp at {}", url);
                open_url(&url);
            }
            return;
        }
        _ => {}
    }

    // Default: MCP stdio server + localhost Studio HTTP server (owner or client forwarding).
    let local = Arc::new(LocalCore::new());
    let role = start_server(local.clone()).await;
    let port = server_port();
    let backend = if role == ServerRole::Client {
        CoreBackend::Remote(RemoteCore::new())
    } else {
        CoreBackend::Local(local)
    };
    let studio_url = if role == ServerRole::None {
        None
    } else {
        Some(format!("http://127.0.0.1:{}", port))
    };

    let server = McpServer::new(backend, studio_url);
    server.run_stdio().await;
}
