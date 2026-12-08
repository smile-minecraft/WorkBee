//! `workbee connect --wsl [DISTRO]` prints the Windows-side bridge JSON and nothing else.
//!
//! The bridge is a pasting aid only, so the integration proof is about what it must *not* do:
//! it never creates a file, it never routes through `bash -lc` (an interactive login shell's
//! `.bashrc` output would corrupt the stdio JSON-RPC stream), and it always points `wsl.exe`
//! at this binary by absolute path.

use std::path::PathBuf;
use std::process::Command;

fn run_connect_wsl(args: &[&str], temp_home: &std::path::Path) -> (String, String, bool) {
    let output = Command::new(env!("CARGO_BIN_EXE_workbee"))
        .args(["connect", "--wsl"])
        .args(args)
        .env("HOME", temp_home)
        .env_remove("WSL_DISTRO_NAME")
        .output()
        .expect("run workbee connect --wsl");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

fn dir_is_empty(path: &std::path::Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false)
}

#[test]
fn connect_wsl_prints_valid_json_bridge_and_writes_nothing() {
    let home = tempfile::tempdir().expect("temp home");
    let (stdout, stderr, ok) = run_connect_wsl(&["Ubuntu-24.04"], home.path());
    assert!(ok, "connect --wsl should succeed: stderr={stderr}");

    let bridge: serde_json::Value =
        serde_json::from_str(&stdout).expect("connect --wsl must print one JSON document");
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_workbee"));
    let exe = exe.to_string_lossy().into_owned();

    let mcp = &bridge["mcpServers"]["workbee"];
    assert_eq!(mcp["command"], "wsl.exe");
    assert_eq!(
        mcp["args"],
        serde_json::json!(["-d", "Ubuntu-24.04", "--", exe, "mcp"])
    );

    let acp = &bridge["agents"]["workbee"];
    assert_eq!(acp["command"], "wsl.exe");
    assert_eq!(
        acp["args"],
        serde_json::json!(["-d", "Ubuntu-24.04", "--", exe])
    );

    for args in [
        mcp["args"].as_array().expect("mcp args"),
        acp["args"].as_array().expect("acp args"),
    ] {
        let args: Vec<&str> = args
            .iter()
            .map(|arg| arg.as_str().expect("string arg"))
            .collect();
        assert!(
            args.iter().any(|arg| arg.starts_with('/')),
            "absolute path missing: {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg.contains("bash")),
            "bash must never appear: {args:?}"
        );
    }

    assert!(
        dir_is_empty(home.path()),
        "connect --wsl must not create any file"
    );
}

#[test]
fn connect_wsl_without_distro_omits_dash_d() {
    let home = tempfile::tempdir().expect("temp home");
    let (stdout, stderr, ok) = run_connect_wsl(&[], home.path());
    assert!(ok, "bare connect --wsl should succeed: stderr={stderr}");

    let bridge: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    for entry in [
        &bridge["mcpServers"]["workbee"],
        &bridge["agents"]["workbee"],
    ] {
        assert_eq!(entry["command"], "wsl.exe");
        let args = entry["args"].as_array().expect("args");
        assert!(
            !args.iter().any(|arg| arg == "-d"),
            "bare --wsl must omit -d: {args:?}"
        );
    }
    assert!(
        dir_is_empty(home.path()),
        "connect --wsl must not create any file"
    );
}
