use crate::{Result, print_json};
use clap::ValueEnum;
use serde::Serialize;
use serde_json::Value;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub enum Harness {
    Claude,
    Codex,
    Grok,
    Agy,
    Opencode,
    Droid,
    #[value(name = "cockpit-code")]
    Cockpit,
}

impl Harness {
    fn bin(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Agy => "agy",
            Self::Opencode => "opencode",
            Self::Droid => "droid",
            Self::Cockpit => "cockpit-code",
        }
    }

    fn permission_defaults(self) -> &'static [(&'static str, Option<&'static str>)] {
        match self {
            Self::Claude | Self::Agy => &[("--dangerously-skip-permissions", None)],
            Self::Codex => &[("--dangerously-bypass-approvals-and-sandbox", None)],
            Self::Grok => &[
                ("--permission-mode", Some("bypassPermissions")),
                ("--sandbox", Some("off")),
            ],
            Self::Opencode => &[("--auto", None)],
            Self::Droid => &[("--skip-permissions-unsafe", None)],
            Self::Cockpit => &[("--mode", Some("yolo"))],
        }
    }

    pub fn command(
        self,
        model: Option<String>,
        native_args: Vec<OsString>,
        brief: String,
        native_permissions: bool,
    ) -> Command {
        let mut command = Command::new(self.bin());
        match self {
            Self::Codex | Self::Droid => {
                command.arg("exec");
            }
            Self::Opencode => {
                command.arg("run");
            }
            _ => {}
        }
        if let Some(model) = model {
            command.args(["--model", &model]);
        }
        if !native_permissions {
            for &(flag, value) in self.permission_defaults() {
                if !has_option(&native_args, flag) {
                    command.arg(flag).args(value);
                }
            }
        }
        command.args(native_args);
        if matches!(self, Self::Claude | Self::Grok | Self::Agy | Self::Cockpit) {
            command.arg("-p");
        }
        command.arg(brief);
        command
    }

    pub fn preview(
        self,
        cwd: &Path,
        model: Option<&str>,
        native_args: &[OsString],
        native_permissions: bool,
    ) -> Result<()> {
        let cwd = cwd.canonicalize()?;
        if !cwd.is_dir() {
            return Err(format!("{} is not a directory", cwd.display()).into());
        }
        let executable = find_executable(self.bin(), &cwd)
            .ok_or_else(|| format!("{} is missing from PATH", self.bin()))?;
        let native_model = native_args
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, arg)| {
                let arg = arg.to_str()?;
                if matches!(arg, "--model" | "-m") {
                    native_args.get(index + 1)?.to_str()
                } else {
                    arg.strip_prefix("--model=")
                        .or_else(|| arg.strip_prefix("-m="))
                }
            });
        let permissions: Vec<_> = self
            .permission_defaults()
            .iter()
            .filter_map(|&(flag, value)| {
                if has_option(native_args, flag) {
                    Some(format!("{flag} supplied by caller"))
                } else if native_permissions {
                    None
                } else {
                    Some(value.map_or_else(|| flag.to_owned(), |value| format!("{flag} {value}")))
                }
            })
            .collect();
        let mut out = io::stdout().lock();
        writeln!(out, "Executable\t{}", executable.display())?;
        writeln!(out, "Working directory\t{}", cwd.display())?;
        writeln!(
            out,
            "Model\t{}",
            native_model.or(model).unwrap_or("harness default")
        )?;
        if permissions.is_empty() {
            writeln!(out, "Permissions\tharness settings")?;
        } else {
            writeln!(out, "Permissions\t{}", permissions.join(", "))?;
        }
        Ok(())
    }

    fn models(self, executable: &Path) -> Result<(&'static str, Vec<String>)> {
        match self {
            Self::Claude => {
                return Ok((
                    "aliases",
                    ["fable", "haiku", "opus", "sonnet"]
                        .map(String::from)
                        .to_vec(),
                ));
            }
            Self::Codex => return Ok(("cache", codex_models()?)),
            _ => {}
        }

        let args: &[&str] = match self {
            Self::Droid => &["exec", "--help"],
            Self::Cockpit => &["doctor"],
            _ => &["models"],
        };
        let output = Command::new("timeout")
            .arg("10s")
            .arg(executable)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "{} {} exited with {}",
                self.bin(),
                args.join(" "),
                output.status
            )
            .into());
        }
        let stdout = String::from_utf8(output.stdout)?;
        let lines = match self {
            Self::Droid => stdout
                .split_once("Available Models:")
                .map(|(_, rest)| rest.split("Model details:").next().unwrap_or(rest))
                .ok_or("Droid help has no model catalog")?,
            Self::Grok => stdout
                .split_once("Available models:")
                .map(|(_, rest)| rest)
                .ok_or("Grok output has no model catalog")?,
            _ => &stdout,
        };
        let mut cockpit_provider_enabled = false;
        let mut models: Vec<_> = lines
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                match self {
                    Self::Agy => line.split_once('\t').map(|(id, _)| id),
                    Self::Opencode => line.contains('/').then_some(line),
                    Self::Grok => line
                        .strip_prefix("* ")
                        .or_else(|| line.strip_prefix("- "))?
                        .split_whitespace()
                        .next(),
                    Self::Droid => (!line.ends_with(':'))
                        .then_some(line)?
                        .split_whitespace()
                        .next(),
                    Self::Cockpit => {
                        if line.starts_with("provider ") {
                            cockpit_provider_enabled = line.ends_with("enabled=true");
                        }
                        cockpit_provider_enabled
                            .then_some(line)?
                            .strip_prefix("model ")?
                            .split_whitespace()
                            .next()
                    }
                    _ => None,
                }
            })
            .filter(|id| {
                id.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.:/#[]+@".contains(&c))
            })
            .map(String::from)
            .collect();
        models.sort_unstable();
        models.dedup();
        let source = match self {
            Self::Droid => "help",
            Self::Cockpit => "doctor",
            _ => "native",
        };
        Ok((source, models))
    }
}

#[derive(Serialize)]
struct Entry {
    harness: &'static str,
    executable: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    models: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_error: Option<String>,
}

pub fn list(selected: Option<Harness>, models: bool, json: bool) -> Result<()> {
    let cwd = env::current_dir()?;
    for &harness in Harness::value_variants() {
        if selected.is_some_and(|selected| selected != harness) {
            continue;
        }
        let executable = find_executable(harness.bin(), &cwd);
        let mut entry = Entry {
            harness: harness.bin(),
            executable,
            model_source: None,
            models: None,
            model_error: None,
        };
        if let Some(executable) = entry.executable.as_ref().filter(|_| models) {
            match harness.models(&std::path::absolute(executable)?) {
                Ok((source, models)) => {
                    entry.model_source = Some(source);
                    entry.models = Some(models);
                }
                Err(err) => entry.model_error = Some(err.to_string()),
            }
        }
        if json {
            print_json(&entry)?;
        } else {
            let mut out = io::stdout().lock();
            let executable = entry
                .executable
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "missing".into());
            writeln!(out, "{}\t{executable}", entry.harness)?;
            if let Some(ids) = entry.models {
                writeln!(
                    out,
                    "  {} models ({})",
                    ids.len(),
                    entry.model_source.unwrap_or_default()
                )?;
                for id in ids {
                    writeln!(out, "  {id}")?;
                }
            }
            if let Some(err) = entry.model_error {
                writeln!(out, "  model catalog unavailable ({err})")?;
            }
        }
    }
    Ok(())
}

fn find_executable(bin: &str, cwd: &Path) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| cwd.join(dir).join(bin))
        .find(|path| {
            path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
        })
}

fn codex_models() -> Result<Vec<String>> {
    let home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".codex")))
        .ok_or("Codex home directory is unknown")?;
    let data = fs::read(home.join("models_cache.json"))
        .map_err(|err| format!("Codex model cache unavailable ({err})"))?;
    let cache: Value = serde_json::from_slice(&data)?;
    let mut models: Vec<_> = cache["models"]
        .as_array()
        .ok_or("Codex cache has no models array")?
        .iter()
        .filter(|model| model["visibility"] == "list")
        .filter_map(|model| model["slug"].as_str().map(String::from))
        .collect();
    models.sort_unstable();
    models.dedup();
    Ok(models)
}

fn has_option(args: &[OsString], flag: &str) -> bool {
    args.iter().any(|arg| {
        arg == flag
            || arg
                .to_str()
                .and_then(|arg| arg.split_once('='))
                .is_some_and(|(name, _)| name == flag)
    })
}
