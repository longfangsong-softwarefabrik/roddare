//! Installing roddare as a systemd service so the Coordinator and Keeper come
//! back after a reboot. A Machine has exactly one roddare process, so both
//! roles use the same unit name (`roddare.service`).

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNIT_NAME: &str = "roddare.service";

/// The description of one generated systemd unit. Kept separate from the file
/// and `systemctl` calls so the rendering can be tested without touching the
/// host.
#[derive(Debug, Clone)]
pub struct Unit {
    pub description: String,
    pub executable: PathBuf,
    pub args: Vec<String>,
    /// Extra environment variables for the unit (for example a non-default
    /// `RODDARE_STATE_DIR` chosen when installing).
    pub environment: BTreeMap<String, String>,
    /// File sourced as `EnvironmentFile`; it holds `RODDARE_ACCESS_KEY=...` so
    /// the key never appears on the command line or in the unit file itself.
    pub access_key_file: Option<PathBuf>,
}

impl Unit {
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("[Unit]\n");
        out.push_str(&format!(
            "Description={}\n",
            escape_description(&self.description)
        ));
        out.push_str("After=network-online.target\n");
        out.push_str("Wants=network-online.target\n\n");

        out.push_str("[Service]\n");
        out.push_str("Type=simple\n");
        out.push_str("User=root\n");
        out.push_str("ExecStart=");
        out.push_str(&escape_value(&self.executable.to_string_lossy()));
        for arg in &self.args {
            out.push(' ');
            out.push_str(&escape_arg(arg));
        }
        out.push('\n');
        if let Some(file) = &self.access_key_file {
            out.push_str(&format!(
                "EnvironmentFile={}\n",
                escape_value(&file.to_string_lossy())
            ));
        }
        for (key, value) in &self.environment {
            out.push_str(&format!(
                "Environment={}\n",
                escape_arg(&format!("{key}={value}"))
            ));
        }
        out.push_str("Restart=always\n");
        out.push_str("RestartSec=2\n");
        out.push_str("StandardOutput=journal\n");
        out.push_str("StandardError=journal\n\n");

        out.push_str("[Install]\n");
        out.push_str("WantedBy=multi-user.target\n");
        out
    }
}

/// Write the unit and access-key file, then enable the unit with systemctl.
pub fn install(unit: &Unit, access_key: Option<&str>) -> Result<PathBuf> {
    if let (Some(file), Some(key)) = (&unit.access_key_file, access_key) {
        write_access_key_file(file, key)?;
    }
    let path = unit_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating systemd unit directory {}", parent.display()))?;
    }
    std::fs::write(&path, unit.render())
        .with_context(|| format!("writing systemd unit {}", path.display()))?;
    run_systemctl(&["daemon-reload"]);
    run_systemctl(&["enable", UNIT_NAME]);
    Ok(path)
}

/// Stop/disabling is left to systemctl; remove the unit file and the access-key
/// file roddare wrote for it, then reload systemd.
pub fn uninstall() -> Result<()> {
    run_systemctl(&["disable", UNIT_NAME]);
    let path = unit_path();
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    let key_file = default_access_key_file();
    match std::fs::remove_file(&key_file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            eprintln!(
                "roddare: warning: could not remove access-key file {}: {e}",
                key_file.display()
            );
        }
    }
    if let Some(parent) = key_file.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    run_systemctl(&["daemon-reload"]);
    Ok(())
}

pub fn write_access_key_file(path: &Path, key: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating access-key directory {}", parent.display()))?;
    }
    std::fs::write(path, format!("RODDARE_ACCESS_KEY={key}\n"))
        .with_context(|| format!("writing access-key file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting permissions on {}", path.display()))?;
    }
    Ok(())
}

pub fn read_access_key_file(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading access-key file {}", path.display()))?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("RODDARE_ACCESS_KEY=") {
            return Ok(value.to_string());
        }
    }
    if !text.trim().is_empty() && !text.contains('=') {
        return Ok(text.trim().to_string());
    }
    bail!(
        "no RODDARE_ACCESS_KEY in access-key file {}",
        path.display()
    )
}

pub fn default_access_key_file() -> PathBuf {
    std::env::var_os("RODDARE_ACCESS_KEY_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/roddare/access-key"))
}

fn unit_path() -> PathBuf {
    let dir = std::env::var_os("RODDARE_SYSTEMD_DIR")
        .or_else(|| std::env::var_os("RODDARE_UNIT_DIR"))
        .or_else(|| std::env::var_os("RODDARE_SYSTEMD_UNIT_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/systemd/system"));
    dir.join(UNIT_NAME)
}

fn run_systemctl(args: &[&str]) {
    let program = std::env::var_os("RODDARE_SYSTEMCTL").unwrap_or_else(|| "systemctl".into());
    match Command::new(&program).args(args).output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let detail = String::from_utf8_lossy(&output.stderr);
            let detail = detail.trim();
            if detail.is_empty() {
                eprintln!(
                    "roddare: warning: systemctl {} exited with {}",
                    args.join(" "),
                    output.status
                );
            } else {
                eprintln!("roddare: warning: systemctl {}: {detail}", args.join(" "));
            }
        }
        Err(e) => eprintln!(
            "roddare: warning: could not run systemctl {}: {e}",
            args.join(" ")
        ),
    }
}

/// Escape one ExecStart argument according to systemd's command-line rules.
fn escape_arg(arg: &str) -> String {
    let needs_quote = arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$' | '%' | ';' | '#'));
    let mut out = String::new();
    if needs_quote {
        out.push('"');
    }
    for c in arg.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("$$"),
            '%' => out.push_str("%%"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    if needs_quote {
        out.push('"');
    }
    out
}

/// Escape a description; unlike ExecStart arguments, spaces in a unit value
/// do not need quoting.
fn escape_description(value: &str) -> String {
    value.replace('%', "%%").replace('\n', "\\n")
}

/// Escape a single unit-file value (not an ExecStart command line).
fn escape_value(value: &str) -> String {
    let needs_quote = value
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';' | '#'));
    let mut out = String::new();
    if needs_quote {
        out.push('"');
    }
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    if needs_quote {
        out.push('"');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_renders_restart_journal_and_environment_file() {
        let unit = Unit {
            description: "roddare Keeper for m2".into(),
            executable: PathBuf::from("/usr/local/bin/roddare"),
            args: vec![
                "--coordinator".into(),
                "http://10.0.0.1:7777".into(),
                "join".into(),
                "--name".into(),
                "m2".into(),
                "--label".into(),
                "gpu=two cards".into(),
            ],
            environment: BTreeMap::from([("RODDARE_STATE_DIR".into(), "/var/lib/roddare".into())]),
            access_key_file: Some(PathBuf::from("/etc/roddare/access-key")),
        };
        let text = unit.render();
        assert!(text.contains("Description=roddare Keeper for m2\n"));
        assert!(text.contains("Restart=always\n"));
        assert!(text.contains("StandardOutput=journal\n"));
        assert!(text.contains("StandardError=journal\n"));
        assert!(text.contains("EnvironmentFile=/etc/roddare/access-key\n"));
        assert!(text.contains("Environment=RODDARE_STATE_DIR=/var/lib/roddare\n"));
        assert!(text.contains(
            "ExecStart=/usr/local/bin/roddare --coordinator http://10.0.0.1:7777 join --name m2 --label \"gpu=two cards\"\n"
        ));
    }

    #[test]
    fn execstart_escapes_specifiers_and_quotes() {
        assert_eq!(escape_arg("plain"), "plain");
        assert_eq!(escape_arg("a b"), "\"a b\"");
        assert_eq!(escape_arg("100%"), "\"100%%\"");
        assert_eq!(escape_arg("a$b"), "\"a$$b\"");
        assert_eq!(escape_arg("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn access_key_file_round_trips() {
        let dir = std::env::temp_dir().join(format!("roddare-systemd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("access-key");
        write_access_key_file(&path, "secret-key").unwrap();
        assert_eq!(read_access_key_file(&path).unwrap(), "secret-key");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "RODDARE_ACCESS_KEY=secret-key\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
