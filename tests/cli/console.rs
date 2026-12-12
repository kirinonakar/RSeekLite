use super::support::{CLI_EXE, MCP_INITIALIZE, fixture};
use std::{
    fs, os::windows::process::CommandExt, path::Path, process::Command, thread, time::Duration,
};

#[test]
fn cli_displays_help_without_arguments() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(CLI_EXE)
            .env("RSEEKLITE_HOME", home.path())
            .args(args)
            .output()
            .unwrap()
    };
    let default = run(&[]);
    let help = run(&["--help"]);
    assert!(default.status.success() && help.status.success());
    assert!(String::from_utf8_lossy(&default.stdout).contains("Search syntax"));
    assert_eq!(default.stdout, help.stdout);
    assert!(default.stderr.is_empty());
}

#[test]
fn cmd_and_powershell_can_pipe_search_results() {
    let (_temp, root, home) = fixture();
    let bin_dir = Path::new(CLI_EXE).parent().unwrap();
    let shell = |name| {
        let mut cmd = Command::new(name);
        cmd.current_dir(bin_dir).env("RSEEKLITE_HOME", &home);
        cmd
    };
    let cmd = shell("cmd.exe")
        .args([
            "/d",
            "/c",
            r".\rsl.exe --search ext:pdf | findstr /l Report.PDF",
        ])
        .output()
        .unwrap();
    assert!(cmd.status.success(), "{:?}", cmd);
    assert!(String::from_utf8_lossy(&cmd.stdout).contains("Report.PDF"));

    let powershell = shell("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r"[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); .\rsl.exe --search ext:pdf --json | ConvertFrom-Json | ForEach-Object { $_.path }",
        ])
        .output()
        .unwrap();
    assert!(powershell.status.success(), "{:?}", powershell);
    let expected = root.join("Projects").join("보고서 Report.PDF");
    assert_eq!(
        std::str::from_utf8(&powershell.stdout).unwrap().trim_end(),
        expected.to_str().unwrap(),
    );
}

#[test]
fn cmd_redirects_all_standard_streams() {
    let (temp, _root, home) = fixture();
    let bin_dir = Path::new(CLI_EXE).parent().unwrap();
    let dir = temp.path();
    let cmd = |line| {
        Command::new("cmd.exe")
            .current_dir(bin_dir)
            .env("RSEEKLITE_HOME", &home)
            .env("RSEEKLITE_PIPE_DIR", dir)
            .args(["/d", "/c"])
            .raw_arg(line)
            .output()
            .unwrap()
    };
    for line in [
        r#".\rsl.exe --search ext:pdf --json > "%RSEEKLITE_PIPE_DIR%\results.jsonl""#,
        r#".\rsl.exe --search ext:pdf --json >> "%RSEEKLITE_PIPE_DIR%\results.jsonl""#,
    ] {
        let output = cmd(line);
        assert!(
            output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
    }
    let results = fs::read_to_string(dir.join("results.jsonl")).unwrap();
    assert_eq!(results.lines().count(), 2);
    for line in results.lines() {
        let hits: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(hits[0]["name"], "보고서 Report.PDF");
    }

    let output = cmd(
        r#".\rsl.exe --search ext:pdf --tray > "%RSEEKLITE_PIPE_DIR%\empty.txt" 2> "%RSEEKLITE_PIPE_DIR%\stderr.txt""#,
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(fs::metadata(dir.join("empty.txt")).unwrap().len(), 0);
    assert!(
        fs::read_to_string(dir.join("stderr.txt"))
            .unwrap()
            .contains("Unknown search option")
    );
    let output = cmd(r#".\rsl.exe --search > "%RSEEKLITE_PIPE_DIR%\merged.txt" 2>&1"#);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stderr.is_empty());
    assert!(
        fs::read_to_string(dir.join("merged.txt"))
            .unwrap()
            .contains("Expected a search expression")
    );

    fs::write(dir.join("request.jsonl"), MCP_INITIALIZE).unwrap();
    let output = cmd(
        r#".\rsl.exe --mcp < "%RSEEKLITE_PIPE_DIR%\request.jsonl" > "%RSEEKLITE_PIPE_DIR%\response.jsonl""#,
    );
    assert!(output.status.success(), "{output:?}");
    let response: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("response.jsonl")).unwrap()).unwrap();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
}

#[test]
fn powershell_redirects_standard_output_and_errors() {
    let (temp, _root, home) = fixture();
    let bin_dir = Path::new(CLI_EXE).parent().unwrap();
    fs::write(temp.path().join("request.jsonl"), MCP_INITIALIZE).unwrap();
    let script = r#"
        $ErrorActionPreference = 'Stop'
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        $results = Join-Path $env:RSEEKLITE_PIPE_DIR 'ps-results.jsonl'
        $stderr = Join-Path $env:RSEEKLITE_PIPE_DIR 'ps-stderr.txt'
        $merged = Join-Path $env:RSEEKLITE_PIPE_DIR 'ps-merged.txt'
        .\rsl.exe --search ext:pdf --json > $results
        if ($LASTEXITCODE -ne 0) { throw 'Writing results failed' }
        .\rsl.exe --search ext:pdf --json >> $results
        if ($LASTEXITCODE -ne 0) { throw 'Appending results failed' }
        $ErrorActionPreference = 'Continue'
        $stdout = .\rsl.exe --search ext:pdf --tray 2> $stderr
        if ($LASTEXITCODE -ne 2 -or $stdout -or !(Select-String -Quiet -LiteralPath $stderr -Pattern 'Unknown search option')) {
            throw 'Redirecting stderr failed'
        }
        .\rsl.exe --search 2>&1 > $merged
        if ($LASTEXITCODE -ne 2 -or !(Select-String -Quiet -LiteralPath $merged -Pattern 'Expected a search expression')) {
            throw 'Merging stderr failed'
        }
        .\rsl.exe --search '[' --regex 2> $stderr
        if ($LASTEXITCODE -ne 2 -or !(Select-String -Quiet -LiteralPath $stderr -Pattern 'regex parse error')) {
            throw 'Invalid regex must report an error'
        }
        .\rsl.exe --search '^no-such-file$' --regex
        if ($LASTEXITCODE -ne 1) { throw 'Expected a clean miss' }
        $reply = Get-Content -LiteralPath (Join-Path $env:RSEEKLITE_PIPE_DIR 'request.jsonl') | .\rsl.exe --mcp | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0 -or $reply.id -ne 1 -or $reply.result.protocolVersion -ne '2025-11-25') {
            throw 'Piping stdin failed'
        }
        Get-Content -LiteralPath $results | ForEach-Object { ($_ | ConvertFrom-Json).name }
    "#;
    for shell in ["powershell.exe", "pwsh.exe"] {
        let output = Command::new(shell)
            .current_dir(bin_dir)
            .env("RSEEKLITE_HOME", &home)
            .env("RSEEKLITE_PIPE_DIR", temp.path())
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output();
        let output = match output {
            Err(err) if shell == "pwsh.exe" && err.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            result => result.unwrap(),
        };
        assert!(output.status.success(), "{shell}: {output:?}");
        let names: Vec<_> = std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .collect();
        assert_eq!(names, ["보고서 Report.PDF", "보고서 Report.PDF"], "{shell}");
    }
}

#[test]
fn stopping_cli_terminates_its_stdio_worker() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        process::Stdio,
        sync::mpsc,
    };

    let (_temp, _root, home) = fixture();
    let mut child = Command::new(CLI_EXE)
        .args(["--mcp", "--data-dir"])
        .arg(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(MCP_INITIALIZE.as_bytes()).unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let (send, receive) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        send.send(line).unwrap();
        let mut remaining = String::new();
        output.read_to_string(&mut remaining).unwrap();
        send.send(remaining).unwrap();
    });
    let initialized = receive.recv_timeout(Duration::from_secs(5));
    let _ = child.kill();
    child.wait().unwrap();
    // Keep stdin open until the read completes so EOF requires the worker to exit.
    let remaining = receive.recv_timeout(Duration::from_secs(5));
    drop(input);
    reader.join().unwrap();
    let reply: serde_json::Value = serde_json::from_str(&initialized.unwrap()).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(remaining.unwrap(), "");
}
