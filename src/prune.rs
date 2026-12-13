use crate::store::{
    AgentExit, LISTEN_LOCK, Post, Store, boot_id, check_id, read_json, record, record_paths,
};
use crate::{Result, cutoff};
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

pub fn run(store: &Store, apply: bool, age: Duration, mail_age: Option<Duration>) -> Result<()> {
    let guard = store.lock()?;
    let agents = store.all_agents()?;
    let now = SystemTime::now();
    let note_cutoff = cutoff(Some(age)).unwrap_or(0);
    let mail_cutoff = cutoff(mail_age);
    let boot = boot_id()?;
    let mut keep = HashSet::new();
    let mut files = Vec::new();

    for path in record_paths(&store.notes)? {
        if let Some(note) = read_json::<Post>(&path)? {
            if note.at_ms < note_cutoff {
                files.push(path);
            } else {
                keep.insert(note.from);
            }
        }
    }
    for path in record_paths(&store.exits)? {
        if let Some(exit) = read_json::<AgentExit>(&path)? {
            if exit.at_ms < note_cutoff {
                files.push(path);
            } else {
                keep.insert(exit.agent_id);
            }
        }
    }
    for entry in fs::read_dir(&store.tmp)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|id| check_id(id).is_ok())
            && is_old(&path, now, Duration::from_secs(86400))?
        {
            files.push(path);
        }
    }

    for agent in agents.values() {
        let inbox = store.inbox(&agent.id)?;
        let active = agent.live(&boot) || inbox_busy(&inbox)?;
        if active || !is_old(&record(&store.agents, &agent.id), now, age)? {
            keep.insert(agent.id.clone());
        }
        for path in record_paths(&inbox)? {
            if let Some(message) = read_json::<Post>(&path)? {
                if !active && mail_cutoff.is_some_and(|cutoff| message.at_ms < cutoff) {
                    files.push(path);
                } else {
                    keep.insert(agent.id.clone());
                    keep.insert(message.from);
                    keep.extend(message.to);
                    keep.extend(message.cc);
                }
            }
        }
    }

    // Keep the ancestor chain used by tree filters for every retained agent.
    let mut ancestry: Vec<_> = keep.iter().cloned().collect();
    while let Some(id) = ancestry.pop() {
        if let Some(parent) = agents.get(&id).and_then(|agent| agent.parent.as_ref()) {
            if keep.insert(parent.clone()) {
                ancestry.push(parent.clone());
            }
        }
    }
    let registrations: Vec<_> = agents.keys().filter(|id| !keep.contains(*id)).collect();
    files.sort_unstable();

    if apply {
        for path in &files {
            remove_file(path)?;
        }
        for id in &registrations {
            let inbox = store.inbox(id)?;
            remove_file(&record(&store.status, id))?;
            remove_file(&record(&store.agents, id))?;
            remove_file(&inbox.join(LISTEN_LOCK))?;
            match fs::remove_dir(&inbox) {
                Ok(()) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    drop(guard);

    let mut stdout = io::stdout().lock();
    let action = if apply { "removed" } else { "would remove" };
    writeln!(
        stdout,
        "{action} {} expired files and {} registrations",
        files.len(),
        registrations.len()
    )?;
    for path in files {
        writeln!(stdout, "{}", path.strip_prefix(&store.root)?.display())?;
    }
    for id in registrations {
        writeln!(stdout, "agent {id}")?;
    }
    Ok(())
}

fn inbox_busy(inbox: &Path) -> Result<bool> {
    let file = match File::options().write(true).open(inbox.join(LISTEN_LOCK)) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(false),
        Err(Errno::WOULDBLOCK) => Ok(true),
        Err(err) => Err(err.into()),
    }
}

fn is_old(path: &Path, now: SystemTime, age: Duration) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()
            && now
                .duration_since(metadata.modified()?)
                .is_ok_and(|time| time > age)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("could not remove {} ({err})", path.display()).into()),
    }
}
