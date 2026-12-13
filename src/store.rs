use crate::Result;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const LISTEN_LOCK: &str = ".listen.lock";

#[derive(Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub group: Option<String>,
    pub cwd: PathBuf,
    pub repo: Option<PathBuf>,
    pub worktree: Option<PathBuf>,
    pub pid: u32,
    pub start: u64,
    pub boot: String,
    pub exit: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<Launcher>,
}

#[derive(Serialize, Deserialize)]
pub struct Launcher {
    pub pid: u32,
    pub start: u64,
}

impl Agent {
    pub fn live(&self, boot: &str) -> bool {
        self.exit.is_none()
            && self.boot == boot
            && (process_start(self.pid) == Some(self.start)
                || self
                    .launcher
                    .as_ref()
                    .is_some_and(|launcher| process_start(launcher.pid) == Some(launcher.start)))
    }
}

#[derive(Serialize, Deserialize)]
pub struct AgentExit {
    pub id: String,
    pub agent_id: String,
    pub at_ms: u64,
    pub exit_code: u8,
}

#[derive(Serialize, Deserialize)]
pub struct Post {
    pub id: String,
    pub from: String,
    pub at_ms: u64,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<String>,
}

impl Post {
    pub fn new(
        from: String,
        text: String,
        state: Option<String>,
        reply_to: Option<String>,
    ) -> Result<Self> {
        if text.trim().is_empty() {
            return Err("message is empty".into());
        }
        if let Some(id) = &reply_to {
            check_id(id)?;
        }
        Ok(Self {
            id: new_id()?,
            from,
            at_ms: now_ms(),
            text,
            state,
            reply_to,
            to: None,
            cc: Vec::new(),
        })
    }
}

pub struct Store {
    pub root: PathBuf,
    pub agents: PathBuf,
    pub status: PathBuf,
    pub notes: PathBuf,
    pub exits: PathBuf,
    pub tmp: PathBuf,
}

impl Store {
    pub fn open(root: PathBuf) -> Result<Self> {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&root)?;
        let metadata = fs::symlink_metadata(&root)?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(
                format!("{} must be a private directory (mode 0700)", root.display()).into(),
            );
        }
        let root = root.canonicalize()?;
        let store = Self {
            agents: root.join("agents"),
            status: root.join("status"),
            notes: root.join("notes"),
            exits: root.join("exits"),
            tmp: root.join("tmp"),
            root,
        };
        for path in [
            &store.agents,
            &store.status,
            &store.notes,
            &store.exits,
            &store.tmp,
        ] {
            fs::create_dir_all(path)?;
        }
        Ok(store)
    }

    pub fn inbox(&self, id: &str) -> Result<PathBuf> {
        check_id(id)?;
        Ok(self.root.join("inboxes").join(id))
    }

    pub fn lock(&self) -> Result<File> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join(".state.lock"))?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)?;
        Ok(file)
    }

    pub fn agent(&self, id: &str) -> Result<Agent> {
        check_id(id)?;
        read_json(&record(&self.agents, id))?.ok_or_else(|| format!("unknown agent {id}").into())
    }

    pub fn all_agents(&self) -> Result<BTreeMap<String, Agent>> {
        Ok(read_records::<Agent>(&self.agents)?
            .into_iter()
            .map(|agent| (agent.id.clone(), agent))
            .collect())
    }

    pub fn write(&self, dir: &Path, id: &str, value: &impl Serialize) -> Result<()> {
        let tmp = self.tmp.join(new_id()?);
        let mut file = File::create_new(&tmp)?;
        let result = (|| -> Result<()> {
            serde_json::to_writer(&mut file, value)?;
            file.flush()?;
            fs::rename(&tmp, record(dir, id))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}

pub fn record(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(
            serde_json::from_slice(&data).map_err(|err| format!("{}: {err}", path.display()))?,
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub fn record_paths(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(paths),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        }
    }
    Ok(paths)
}

pub fn read_records<T: DeserializeOwned>(dir: &Path) -> Result<Vec<T>> {
    let mut records = Vec::new();
    for path in record_paths(dir)? {
        if let Some(value) = read_json(&path)? {
            records.push(value);
        }
    }
    Ok(records)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn new_id() -> Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

pub fn check_id(id: &str) -> Result<()> {
    if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("invalid Radio ID {id:?}").into());
    }
    Ok(())
}

pub fn boot_id() -> Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

pub fn process_start(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(") ")?;
    let mut fields = fields.split_whitespace();
    if fields.next()? == "Z" {
        return None;
    }
    // The state is field 3 and the process start time is field 22.
    fields.nth(18)?.parse().ok()
}

pub fn git_paths(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let result = Command::new("git")
        .current_dir(cwd)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-toplevel",
        ])
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    let output = String::from_utf8(result.stdout).ok()?;
    let mut lines = output.lines();
    Some((
        Path::new(lines.next()?).canonicalize().ok()?,
        Path::new(lines.next()?).canonicalize().ok()?,
    ))
}
