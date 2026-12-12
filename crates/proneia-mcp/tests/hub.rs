use std::path::{Path, PathBuf};

use proneia_mcp::McpHub;
use proneia_protocol::extension::Extension;
use proneia_protocol::side_effect::SideEffect;
use serde_json::{Map, Value, json};

fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|p| {
        std::process::Command::new(p)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("mcp_server.py")
}

fn read_json(p: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[tokio::test]
async fn connects_lists_and_calls_tools() {
    let Some(py) = python() else {
        eprintln!("SKIP: python not found");
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    let file = json!({"mcpServers": {
        "fix": {"command": py, "args": [fixture().to_string_lossy()]},
        "off": {"command": "nope", "disabled": true},
        "broken": {"command": "definitely-not-a-real-mcp-server"}
    }});
    std::fs::write(ws.path().join(".mcp.json"), file.to_string()).unwrap();
    let hub = McpHub::connect(None, ws.path()).await;

    let problems = hub.problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("`broken`"), "{problems:?}");
    assert_eq!(hub.connected(), vec!["fix"]);

    let tools = hub.tools();
    let names: Vec<_> = tools
        .iter()
        .map(|t| (t.name.as_str(), t.side_effect))
        .collect();
    assert_eq!(
        names,
        vec![
            ("fix.echo", SideEffect::ReadOnly),
            ("fix.fail", SideEffect::Irreversible)
        ]
    );
    let prompt = hub.system_prompt().unwrap();
    assert!(
        prompt.contains("Fixture server.") && prompt.contains("fix.echo"),
        "{prompt}"
    );

    let mut args = Map::new();
    args.insert("arguments".into(), json!({"text": "hi"}));
    let out = hub.run_tool("fix.echo", &args, ws.path()).await.unwrap();
    assert_eq!(out.output, "echo: hi");
    assert_eq!(out.exit_code, Some(0));
    let out = hub
        .run_tool("fix.fail", &Map::new(), ws.path())
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(1));
    assert_eq!(out.output, "error: boom");
    assert!(
        hub.run_tool("fix.nope", &Map::new(), ws.path())
            .await
            .is_err()
    );

    let panel = hub.run_command("mcp", "").await.unwrap();
    assert!(
        panel.contains("fix") && panel.contains("connected · 2 tools"),
        "{panel}"
    );
    assert!(
        panel.contains("disabled") && panel.contains("failed:"),
        "{panel}"
    );
    let tools_panel = hub.run_command("mcp", "tools fix").await.unwrap();
    assert!(
        tools_panel.contains("fix.echo  [read-only]"),
        "{tools_panel}"
    );

    // Adding checks the connection right away.
    let add = format!("add chk {py} {}", fixture().display());
    let out = hub.command(&add).await.unwrap();
    assert!(out.contains("It connects and offers 2 tools."), "{out}");

    hub.shutdown().await;
}

#[tokio::test]
async fn add_disable_enable_remove_edit_the_files() {
    let ws = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let hub = McpHub::offline(Some(home.path().to_path_buf()), ws.path());
    assert!(
        hub.command("")
            .await
            .unwrap()
            .contains("No MCP connectors yet")
    );

    let out = hub
        .command("add --no-check fs some-server -y pkg .")
        .await
        .unwrap();
    assert!(out.contains("Added `fs`"), "{out}");
    let out = hub
        .command(r#"add -g --no-check docs --url https://example.com/mcp -H "Authorization: Bearer ${TOKEN}""#)
        .await
        .unwrap();
    assert!(out.contains("Added `docs`"), "{out}");
    let project = ws.path().join(".mcp.json");
    let user = home.path().join("mcp.json");
    assert_eq!(
        read_json(&project)["mcpServers"]["fs"],
        json!({"command": "some-server", "args": ["-y", "pkg", "."]})
    );
    assert_eq!(
        read_json(&user)["mcpServers"]["docs"],
        json!({"type": "http", "url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${TOKEN}"}})
    );
    let err = hub.command("add --no-check fs other").await.unwrap_err();
    assert!(err.to_string().contains("already"), "{err}");

    hub.command("disable fs").await.unwrap();
    assert_eq!(
        read_json(&project)["mcpServers"]["fs"]["disabled"],
        json!(true)
    );
    hub.command("enable fs").await.unwrap();
    assert!(
        read_json(&project)["mcpServers"]["fs"]
            .get("disabled")
            .is_none()
    );
    hub.command("remove docs").await.unwrap();
    assert!(read_json(&user)["mcpServers"].get("docs").is_none());
    assert!(hub.command("remove nope").await.is_err());

    let panel = McpHub::offline(Some(home.path().to_path_buf()), ws.path())
        .command("")
        .await
        .unwrap();
    assert!(
        panel.contains("fs") && panel.contains("not connected"),
        "{panel}"
    );
}
