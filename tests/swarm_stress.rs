//! Swarm concurrency stress test suite and single-binary CLI smoke tests.

use std::process::Command;

#[test]
fn workbee_cli_binary_reports_version_and_help() {
    assert_eq!(workbee_broker::DEFAULT_MAX_IO_CONCURRENCY, 20);
    assert_eq!(workbee_broker::DEFAULT_MAX_EXEC_CONCURRENCY, 3);

    let bin = env!("CARGO_BIN_EXE_workbee");

    let version_out = Command::new(bin)
        .arg("--version")
        .output()
        .expect("run workbee --version");
    assert!(version_out.status.success());
    let stdout = String::from_utf8_lossy(&version_out.stdout);
    assert!(stdout.contains("workbee"), "unexpected stdout: {stdout}");

    let help_out = Command::new(bin)
        .arg("--help")
        .output()
        .expect("run workbee --help");
    assert!(help_out.status.success());
    let help_stdout = String::from_utf8_lossy(&help_out.stdout);
    assert!(help_stdout.contains("--broker"));
    assert!(help_stdout.contains("mcp"));
    assert!(help_stdout.contains("init"));
    assert!(help_stdout.contains("doctor"));
    assert!(help_stdout.contains("gc"));
}
