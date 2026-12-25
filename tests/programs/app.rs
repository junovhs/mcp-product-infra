// One app in two versions, for tests/live_upgrade.rs. Each version has a file that sets VERSION and includes this one.
use mcp_product_infra::{McpServer, Program, ServerConfig, ToolSpec, Upgrade};
use serde_json::json;

fn main() {
    if std::env::args().any(|a| a == "--version") {
        return;
    }
    let schema = || json!({ "type": "object", "properties": {} });
    let version = |_: &_, args: &serde_json::Value| {
        std::thread::sleep(std::time::Duration::from_millis(args["ms"].as_u64().unwrap_or(0)));
        Ok(json!({ "version": VERSION, "program": Program::current().path(), "libs": std::env::var("LIBS").ok(), "size": args["text"].as_str().map(str::len) }))
    };
    let mut config = ServerConfig::new("app", VERSION, ".")
        .tool(ToolSpec::read("version", "Which version answers.", schema(), version))
        .follow_upgrades(Upgrade::new(["--version"]).before(|| eprintln!("closing {VERSION}")));
    if VERSION == "2" {
        config = config.tool(ToolSpec::read("new_tool", "Only in version 2.", schema(), version));
    }
    std::process::exit(McpServer::new(config).run_stdio());
}
