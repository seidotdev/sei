//! Finding and installing vendor CLIs on Windows, with programs made here in place of `curl` and
//! the CLIs: nothing reaches the network or what is installed on this machine.
#![cfg(windows)]
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Machine {
    dir: tempfile::TempDir,
}

fn powershell(command: &str) {
    let mut shell = Command::new("powershell");
    let out = shell.args(["-NoProfile", "-Command", command]).output();
    let out = out.unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// A program that does `body`, in C#.
fn program(at: &Path, body: &str) {
    fs::create_dir_all(at.parent().unwrap()).unwrap();
    let source = format!(
        "using System; using System.IO; class P {{ static void Main(string[] args) {{ {body} }} }}"
    );
    powershell(&format!(
        "Add-Type -OutputType ConsoleApplication -OutputAssembly '{}' -TypeDefinition '{source}'",
        at.display()
    ));
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        program(
            &machine.at("made/codex.exe"),
            r#"Console.WriteLine("codex-cli 0.200.0");"#,
        );
        let install = format!(
            r#"$ErrorActionPreference = "Stop"
if ($env:OS -ne "Windows_NT") {{ exit 1 }}
Get-ChildItem env: | Out-File "$env:USERPROFILE\installer.env"
$bin = "$env:LOCALAPPDATA\Programs\OpenAI\Codex\bin"
New-Item -ItemType Directory -Force $bin | Out-Null
Copy-Item "{}" $bin
"#,
            machine.at("made/codex.exe").display()
        );
        fs::write(machine.at("install.ps1"), install).unwrap();
        program(
            &machine.at("bin/curl.exe"),
            &format!(
                r#"string url = args[args.Length - 1]; string home = @"{}";
                File.AppendAllText(Path.Combine(home, "curl.log"), url + "\n");
                Console.Write(url.Contains("claude") ? "<html>not found</html>"
                    : File.ReadAllText(Path.Combine(home, "install.ps1")));"#,
                machine.dir.path().display()
            ),
        );
        machine
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    fn sei(&self, args: &[&str]) -> Output {
        let system = std::env::var("SYSTEMROOT").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_sei"));
        command.arg("--home").arg(self.at("space")).args(args);
        command.env_clear().env("SYSTEMROOT", &system);
        let path = format!("{};{system}\\System32", self.at("bin").display());
        command.env("PATH", path).env("SYNTH_TOKEN", "synthetic");
        command.env("USERPROFILE", self.dir.path());
        command.env("LOCALAPPDATA", self.at("local"));
        let temp = self.at("temp");
        fs::create_dir_all(&temp).unwrap();
        command.env("TEMP", &temp).env("TMP", &temp);
        command.output().unwrap()
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let out = self.sei(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn fetched(&self) -> String {
        fs::read_to_string(self.at("curl.log")).unwrap_or_default()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.sei(&["daemon", "stop"]);
    }
}

#[test]
fn vendor_programs_are_found_and_installed_and_what_is_there_stays() {
    let m = Machine::new();
    program(
        &m.at("bin/codex.exe"),
        r#"Console.WriteLine("codex-cli 0.180.0");"#,
    );
    let ran = m.at("ran");
    let script = format!("@echo 9.9.9\r\n@echo ran>\"{}\"\r\n", ran.display());
    fs::write(m.at("bin/claude.cmd"), script).unwrap();
    let kept = m.json(&["provider", "install", "codex"]);
    assert_eq!(kept["changed"], false);
    assert_eq!(kept["installed_version"], "0.180.0");
    // npm's script starts the CLI through a shell that would read a prompt as its own language.
    let script = m.json(&["provider", "install", "claude"]);
    assert_eq!(script["changed"], false);
    assert!(
        script["unusable"].as_str().unwrap().contains("script"),
        "{script}"
    );
    assert!(!ran.exists());
    let pi = m.sei(&["provider", "install", "pi"]);
    assert!(!pi.status.success());
    assert_eq!(m.fetched(), "");

    fs::remove_file(m.at("bin/codex.exe")).unwrap();
    let made = m.json(&["provider", "install", "codex"]);
    assert_eq!(made["changed"], true, "{made}");
    assert_eq!(made["installed_by"], "sei");
    assert_eq!(made["installed_version"], "0.200.0");
    assert_eq!(m.fetched(), "https://chatgpt.com/codex/install.ps1\n");
    let given = fs::read(m.at("installer.env")).unwrap();
    let given: String = given
        .iter()
        .filter(|b| **b != 0)
        .map(|b| char::from(*b))
        .collect();
    assert!(
        given.contains("SYSTEMROOT") || given.contains("SystemRoot"),
        "{given}"
    );
    assert!(!given.contains("SYNTH_TOKEN"));

    fs::remove_file(m.at("bin/claude.cmd")).unwrap();
    let failed = m.sei(&["provider", "install", "claude"]);
    let said = String::from_utf8_lossy(&failed.stderr);
    assert!(said.contains("did not return an installer"), "{said}");
}

#[tokio::test]
async fn version_checks_never_run_a_command_script() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("codex.CmD");
    let ran = dir.path().join("ran");
    fs::write(
        &script,
        format!("@echo ran>\"{}\"\r\n@echo 9.9.9\r\n", ran.display()),
    )
    .unwrap();
    let result = sei_worker::harness::installer::version(&script).await;
    assert!(!ran.exists(), "the version check ran the script");
    assert!(result.unwrap_err().contains(".exe"));
}
