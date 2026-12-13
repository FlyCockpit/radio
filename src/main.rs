mod harness;
mod prune;
mod store;
mod wake;

use clap::{Args, Parser, Subcommand};
use harness::Harness;
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;
use store::{
    Agent, AgentExit, Launcher, Post, Store, boot_id, check_id, git_paths, new_id, now_ms,
    process_start, read_json, read_records, record, record_paths,
};
use wake::Wake;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Register and run any command.
    Run {
        #[command(flatten)]
        options: LaunchOptions,
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<OsString>,
    },
    /// Register and launch an installed harness in headless mode.
    Invoke {
        harness: Harness,
        #[command(flatten)]
        options: LaunchOptions,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, conflicts_with = "prompt_file")]
        prompt: Option<String>,
        #[arg(long, value_name = "PATH")]
        prompt_file: Option<PathBuf>,
        /// Use the harness's normal permissions and sandbox settings.
        #[arg(long)]
        native_permissions: bool,
        /// Show the invocation settings without starting the harness.
        #[arg(long)]
        dry_run: bool,
        #[arg(last = true, value_name = "NATIVE_ARG")]
        native_args: Vec<OsString>,
    },
    /// Show the harnesses on PATH and optionally their model catalogs.
    Harnesses {
        harness: Option<Harness>,
        #[arg(long)]
        models: bool,
        #[arg(long)]
        json: bool,
    },
    /// Check Radio storage, local delivery, and harness executables.
    Doctor,
    /// Preview or remove expired local Radio state.
    Prune {
        /// Apply the removals. The default is to preview them.
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
        #[arg(long)]
        dry_run: bool,
        /// Age for shared notes and unused registrations.
        #[arg(long, default_value = "30d", value_parser = parse_duration)]
        older_than: Duration,
        /// Also expire inbox messages this old for inactive agents.
        #[arg(long, value_parser = parse_duration)]
        mail_older_than: Option<Duration>,
    },
    /// List active agents.
    List {
        #[command(flatten)]
        scope: Scope,
        /// Include agents whose processes have exited.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Queue a direct message. If TEXT is omitted, read stdin.
    Send {
        recipient: String,
        /// Send a copy to this agent ID or @name. Repeat for multiple agents.
        #[arg(long, value_name = "AGENT")]
        cc: Vec<String>,
        /// Resolve @names in this group. Defaults to the sender's group.
        #[arg(long)]
        group: Option<String>,
        #[arg(long)]
        reply_to: Option<String>,
        text: Option<String>,
    },
    /// Wait for messages, print the pending batch, then exit.
    Listen {
        agent: Option<String>,
        /// Wait only for replies to this message ID.
        #[arg(long, value_name = "MESSAGE_ID")]
        reply_to: Option<String>,
        /// Maximum wait, such as 30s. A timeout exits with status 3.
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<Duration>,
        #[arg(long)]
        json: bool,
    },
    /// Acknowledge a message in the caller's inbox.
    Ack {
        id: String,
        #[arg(long)]
        agent: Option<String>,
    },
    /// Replace the caller's current status. If TEXT is omitted, read stdin.
    Status {
        #[arg(long, default_value = "working")]
        state: String,
        text: Option<String>,
    },
    /// Publish a shared note. If TEXT is omitted, read stdin.
    Publish {
        #[arg(long)]
        reply_to: Option<String>,
        text: Option<String>,
    },
    /// Read published notes, including notes from finished agents.
    Notes {
        #[command(flatten)]
        scope: Scope,
        /// Show notes newer than a duration such as 1h or 7d.
        #[arg(long, value_parser = parse_duration)]
        since: Option<Duration>,
        #[arg(long)]
        json: bool,
    },
    /// Follow matching statuses, notes, and exits.
    Watch {
        #[command(flatten)]
        scope: Scope,
        /// Include earlier notes and exits from this duration.
        #[arg(long, value_parser = parse_duration)]
        since: Option<Duration>,
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<Duration>,
        #[arg(long)]
        json: bool,
    },
    /// Wait for the current run and return its recorded exit code.
    Wait {
        agent: String,
        /// Maximum wait, such as 5m. A timeout exits with status 124.
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<Duration>,
    },
}

#[derive(Args)]
struct LaunchOptions {
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long)]
    group: Option<String>,
    /// Reuse a stopped Radio identity and its existing inbox.
    #[arg(long, value_name = "AGENT", conflicts_with_all = ["name", "cwd", "group"])]
    resume: Option<String>,
}

#[derive(Args)]
struct Scope {
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long)]
    repo: Option<PathBuf>,
    #[arg(long)]
    worktree: Option<PathBuf>,
    #[arg(long)]
    group: Option<String>,
    #[arg(long)]
    agent: Option<String>,
    #[arg(long)]
    tree: Option<String>,
    #[arg(long, requires = "tree", value_parser = clap::value_parser!(u32).range(1..))]
    depth: Option<u32>,
}

impl Scope {
    fn resolve(mut self) -> Result<Self> {
        self.cwd = self.cwd.map(|path| path.canonicalize()).transpose()?;
        if let Some(path) = &self.repo {
            self.repo = Some(
                git_paths(path)
                    .ok_or_else(|| format!("no Git worktree at {}", path.display()))?
                    .0,
            );
        }
        if let Some(path) = &self.worktree {
            self.worktree = Some(
                git_paths(path)
                    .ok_or_else(|| format!("no Git worktree at {}", path.display()))?
                    .1,
            );
        }
        Ok(self)
    }

    fn matches(&self, agent: &Agent, agents: &BTreeMap<String, Agent>) -> bool {
        self.cwd.as_ref().is_none_or(|cwd| &agent.cwd == cwd)
            && self
                .repo
                .as_ref()
                .is_none_or(|repo| agent.repo.as_ref() == Some(repo))
            && self
                .worktree
                .as_ref()
                .is_none_or(|tree| agent.worktree.as_ref() == Some(tree))
            && self
                .group
                .as_ref()
                .is_none_or(|group| agent.group.as_ref() == Some(group))
            && self.agent.as_ref().is_none_or(|id| &agent.id == id)
            && self.tree.as_ref().is_none_or(|root| {
                let mut parent = agent.parent.as_deref();
                let depth = self
                    .depth
                    .map_or(agents.len(), |depth| agents.len().min(depth as usize));
                for _ in 0..depth {
                    let Some(id) = parent else { break };
                    if id == root {
                        return true;
                    }
                    parent = agents.get(id).and_then(|agent| agent.parent.as_deref());
                }
                false
            })
    }
}

fn main() -> ExitCode {
    match execute(Cli::parse().command) {
        Ok(code) => ExitCode::from(code),
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("radio: {err}");
            ExitCode::FAILURE
        }
    }
}

fn state_dir() -> Result<PathBuf> {
    env::var_os("RADIO_STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join("radio"))
        })
        .or_else(|| env::home_dir().map(|path| path.join(".local/state/radio")))
        .ok_or_else(|| "set RADIO_STATE_DIR or HOME".into())
}

fn execute(action: Action) -> Result<u8> {
    match &action {
        Action::Harnesses {
            harness,
            models,
            json,
        } => {
            harness::list(*harness, *models, *json)?;
            return Ok(0);
        }
        Action::Invoke {
            harness,
            options,
            model,
            native_permissions,
            dry_run: true,
            native_args,
            ..
        } => {
            let cwd = if let Some(id) = &options.resume {
                check_id(id)?;
                read_json::<Agent>(&record(&state_dir()?.join("agents"), id))?
                    .ok_or_else(|| format!("unknown agent {id}"))?
                    .cwd
            } else {
                options.cwd.clone().unwrap_or_else(|| PathBuf::from("."))
            };
            harness.preview(&cwd, model.as_deref(), native_args, *native_permissions)?;
            return Ok(0);
        }
        _ => {}
    }
    let store = Store::open(state_dir()?)?;
    match action {
        Action::Harnesses { .. } => unreachable!(),
        Action::Doctor => doctor(&store)?,
        Action::Prune {
            apply,
            older_than,
            mail_older_than,
            ..
        } => {
            prune::run(&store, apply, older_than, mail_older_than)?;
        }
        Action::Run { options, command } => {
            let mut child = Command::new(&command[0]);
            child.args(&command[1..]);
            return launch(&store, options, child);
        }
        Action::Invoke {
            harness,
            options,
            model,
            prompt,
            prompt_file,
            native_permissions,
            native_args,
            ..
        } => {
            let prompt = match prompt_file {
                Some(path) => fs::read_to_string(path)?,
                None => text_or_stdin(prompt)?,
            };
            let brief = format!(
                "You are registered with Radio. The shell variables RADIO_BIN and RADIO_ID identify the Radio executable and your address. If a parent launched you, RADIO_PARENT_ID is its address. Use \"$RADIO_BIN\" status TEXT for your current status, publish TEXT for a shared note, send AGENT_ID TEXT for direct mail, or listen --json --timeout 5s and ack MESSAGE_ID to receive and acknowledge mail.\n\n{prompt}"
            );
            return launch(
                &store,
                options,
                harness.command(model, native_args, brief, native_permissions),
            );
        }
        Action::List { scope, all, json } => list(&store, scope.resolve()?, all, json)?,
        Action::Send {
            mut recipient,
            mut cc,
            group,
            reply_to,
            text,
        } => {
            let text = text_or_stdin(text)?;
            let guard = store.lock()?;
            let sender = env::var("RADIO_ID")
                .ok()
                .map(|id| store.agent(&id))
                .transpose()?;
            if std::iter::once(&recipient)
                .chain(&cc)
                .any(|address| address.starts_with('@'))
            {
                let group = group
                    .as_deref()
                    .or_else(|| sender.as_ref().and_then(|agent| agent.group.as_deref()))
                    .ok_or("@names require --group or a sender with a group")?;
                let agents = store.all_agents()?;
                let boot = boot_id()?;
                recipient = resolve_address(recipient, group, &agents, &boot)?;
                for address in &mut cc {
                    *address = resolve_address(std::mem::take(address), group, &agents, &boot)?;
                }
            }
            let mut seen = HashSet::from([recipient.clone()]);
            cc.retain(|id| seen.insert(id.clone()));
            let mut destinations = Vec::new();
            for id in std::iter::once(&recipient).chain(&cc) {
                store.agent(id)?;
                let inbox = store.inbox(id)?;
                if !inbox.is_dir() {
                    return Err(format!("inbox unavailable for {id}").into());
                }
                destinations.push((id, inbox));
            }
            let from = sender.map_or_else(|| "local".to_owned(), |agent| agent.id);
            let mut post = Post::new(from, text, None, reply_to)?;
            if !cc.is_empty() {
                post.to = Some(recipient.clone());
                post.cc.clone_from(&cc);
            }
            let mut failed = Vec::new();
            for (id, inbox) in &destinations {
                if let Err(err) = store.write(inbox, &post.id, &post) {
                    failed.push(format!("delivery to {id} failed ({err})"));
                }
            }
            drop(guard);
            if !failed.is_empty() {
                let delivered = destinations.len() - failed.len();
                return Err(format!(
                    "message {} reached {delivered} of {} inboxes. {}",
                    post.id,
                    destinations.len(),
                    failed.join(", ")
                )
                .into());
            }
            writeln!(io::stdout(), "{}", post.id)?;
        }
        Action::Listen {
            agent,
            reply_to,
            timeout,
            json,
        } => {
            return listen(
                &store,
                &agent_id(agent)?,
                reply_to.as_deref(),
                timeout,
                json,
            );
        }
        Action::Ack { id, agent } => {
            check_id(&id)?;
            let _guard = store.lock()?;
            let agent = store.agent(&agent_id(agent)?)?;
            if let Err(err) = fs::remove_file(record(&store.inbox(&agent.id)?, &id)) {
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(err.into());
                }
            }
        }
        Action::Status { state, text } => {
            let text = text_or_stdin(text)?;
            let _guard = store.lock()?;
            let agent = store.agent(&agent_id(None)?)?;
            let post = Post::new(agent.id, text, Some(state), None)?;
            store.write(&store.status, &post.from, &post)?;
        }
        Action::Publish { reply_to, text } => {
            let text = text_or_stdin(text)?;
            let _guard = store.lock()?;
            let agent = store.agent(&agent_id(None)?)?;
            let post = Post::new(agent.id, text, None, reply_to)?;
            store.write(&store.notes, &post.id, &post)?;
            writeln!(io::stdout(), "{}", post.id)?;
        }
        Action::Notes { scope, since, json } => {
            let scope = scope.resolve()?;
            let agents = store.all_agents()?;
            for note in notes(&store, &scope, &agents, cutoff(since).unwrap_or(0))? {
                print_post(&note, "note", json)?;
            }
        }
        Action::Watch {
            scope,
            since,
            timeout,
            json,
        } => watch(&store, scope.resolve()?, since, timeout, json)?,
        Action::Wait { agent, timeout } => return wait_for_exit(&store, &agent, timeout),
    }
    Ok(0)
}

fn launch(store: &Store, options: LaunchOptions, mut command: Command) -> Result<u8> {
    let guard = store.lock()?;
    let pid = std::process::id();
    let start = process_start(pid).ok_or("cannot read launcher process identity")?;
    let boot = boot_id()?;
    let mut agent = if let Some(id) = options.resume {
        let mut agent = store.agent(&id)?;
        if agent.live(&boot) {
            return Err(format!("agent {id} is already running").into());
        }
        agent.pid = pid;
        agent.start = start;
        agent.boot = boot;
        agent.exit = None;
        agent
    } else {
        let cwd = options
            .cwd
            .unwrap_or_else(|| PathBuf::from("."))
            .canonicalize()?;
        let parent = env::var("RADIO_ID")
            .ok()
            .map(|id| store.agent(&id))
            .transpose()?;
        let paths = git_paths(&cwd);
        Agent {
            id: new_id()?,
            name: options
                .name
                .unwrap_or_else(|| command.get_program().to_string_lossy().into_owned()),
            parent: parent.as_ref().map(|agent| agent.id.clone()),
            group: options
                .group
                .or_else(|| parent.and_then(|agent| agent.group)),
            cwd,
            repo: paths.as_ref().map(|paths| paths.0.clone()),
            worktree: paths.map(|paths| paths.1),
            pid,
            start,
            boot,
            exit: None,
            run_id: None,
            launcher: None,
        }
    };
    // Keep ownership through the gap between reaping the subprocess and recording its exit.
    agent.launcher = Some(Launcher { pid, start });
    agent.run_id = Some(new_id()?);
    fs::create_dir_all(store.inbox(&agent.id)?)?;
    store.write(&store.agents, &agent.id, &agent)?;
    command
        .current_dir(&agent.cwd)
        .env("RADIO_ID", &agent.id)
        .env("RADIO_STATE_DIR", &store.root)
        .env("RADIO_BIN", env::current_exe()?)
        .env_remove("RADIO_PARENT_ID")
        .env_remove("RADIO_GROUP");
    if let Some(parent) = &agent.parent {
        command.env("RADIO_PARENT_ID", parent);
    }
    if let Some(group) = &agent.group {
        command.env("RADIO_GROUP", group);
    }
    eprintln!("radio: starting {} ({})", agent.id, agent.name);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            record_exit(store, agent, 127)?;
            return Err(format!("cannot start {:?}: {err}", command.get_program()).into());
        }
    };
    if let Some(start) = process_start(child.id()) {
        agent.pid = child.id();
        agent.start = start;
        if let Err(err) = store.write(&store.agents, &agent.id, &agent) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    }
    drop(guard);
    let status = child.wait()?;
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)) as u8;
    let _guard = store.lock()?;
    record_exit(store, agent, code)?;
    Ok(code)
}

fn record_exit(store: &Store, mut agent: Agent, code: u8) -> Result<()> {
    agent.exit = Some(code);
    agent.launcher = None;
    store.write(&store.agents, &agent.id, &agent)?;
    let exit = AgentExit {
        id: agent.run_id.ok_or("missing run ID when recording exit")?,
        agent_id: agent.id,
        at_ms: now_ms(),
        exit_code: code,
    };
    store.write(&store.exits, &exit.id, &exit)
}

fn wait_for_exit(store: &Store, id: &str, timeout: Option<Duration>) -> Result<u8> {
    let wake = Wake::new(&[&store.agents, &store.exits], timeout)?;
    let initial = {
        let _guard = store.lock()?;
        store.agent(id)?
    };
    let boot = boot_id()?;
    let mut code = initial.exit;
    loop {
        if let Some(code) = code {
            writeln!(io::stdout(), "{code}")?;
            return Ok(code);
        }
        let guard = store.lock()?;
        if let Some(run_id) = &initial.run_id {
            check_id(run_id)?;
            code =
                read_json::<AgentExit>(&record(&store.exits, run_id))?.map(|exit| exit.exit_code);
        }
        if code.is_none() {
            let current = store.agent(id)?;
            let same_run = current.run_id == initial.run_id
                && (initial.run_id.is_some()
                    || (current.pid, current.start, &current.boot)
                        == (initial.pid, initial.start, &initial.boot));
            if same_run {
                code = current.exit;
            }
            if code.is_none() && (!same_run || !current.live(&boot)) {
                return Err(format!(
                    "agent {id} stopped without a recorded exit code for this run"
                )
                .into());
            }
        }
        drop(guard);
        if code.is_none() && !wake.wait()? {
            eprintln!("radio: timed out waiting for agent {id}");
            return Ok(124);
        }
    }
}

fn resolve_address(
    address: String,
    group: &str,
    agents: &BTreeMap<String, Agent>,
    boot: &str,
) -> Result<String> {
    let Some(name) = address.strip_prefix('@') else {
        return Ok(address);
    };
    if name.is_empty() {
        return Err("give an agent name after @".into());
    }
    let matches: Vec<_> = agents
        .values()
        .filter(|agent| {
            agent.name == name && agent.group.as_deref() == Some(group) && agent.live(boot)
        })
        .map(|agent| agent.id.as_str())
        .collect();
    match matches.as_slice() {
        [id] => Ok((*id).to_owned()),
        [] => Err(format!("no live agent named {name:?} in group {group:?}").into()),
        _ => Err(format!(
            "multiple live agents named {name:?} in group {group:?}. Use an exact ID from {}",
            matches.join(", ")
        )
        .into()),
    }
}

fn doctor(store: &Store) -> Result<()> {
    let post = Post::new(
        "doctor".to_owned(),
        "local delivery probe".to_owned(),
        None,
        None,
    )?;
    let inbox = store.tmp.join(&post.id);
    let path = record(&inbox, &post.id);
    fs::create_dir(&inbox)?;
    let result = (|| -> Result<()> {
        let wake = Wake::new(&[&inbox], Some(Duration::from_secs(1)))?;
        store.write(&inbox, &post.id, &post)?;
        if !wake.wait()? {
            return Err("local delivery did not wake the listener".into());
        }
        let received = read_json::<Post>(&path)?.ok_or("local delivery did not reach the inbox")?;
        if received.id != post.id || received.text != post.text {
            return Err("local delivery returned the wrong message".into());
        }
        Ok(())
    })();
    let removed = match fs::remove_file(&path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    };
    let cleaned = fs::remove_dir(&inbox);
    result?;
    removed?;
    cleaned?;
    writeln!(io::stdout(), "State\t{}", store.root.display())?;
    writeln!(io::stdout(), "Local delivery\tpassed")?;
    harness::list(None, false, false)
}

fn list(store: &Store, scope: Scope, all: bool, json_output: bool) -> Result<()> {
    let boot = boot_id()?;
    let agents = store.all_agents()?;
    for agent in agents
        .values()
        .filter(|agent| scope.matches(agent, &agents))
    {
        let live = agent.live(&boot);
        if !live && !all {
            continue;
        }
        let status = read_json::<Post>(&record(&store.status, &agent.id))?;
        let pending = record_paths(&store.inbox(&agent.id)?)?.len();
        if json_output {
            print_json(
                &json!({"agent": agent, "live": live, "status": status, "pending": pending}),
            )?;
        } else {
            writeln!(
                io::stdout(),
                "{}\t{}\t{}\t{}\t{}\t{} pending\t{}",
                agent.id,
                agent.name,
                if live { "live" } else { "exited" },
                agent.cwd.display(),
                agent.parent.as_deref().unwrap_or("-"),
                pending,
                status.as_ref().map_or("", |status| status.text.as_str())
            )?;
        }
    }
    Ok(())
}

fn listen(
    store: &Store,
    id: &str,
    reply_to: Option<&str>,
    timeout: Option<Duration>,
    json: bool,
) -> Result<u8> {
    if let Some(reply_to) = reply_to {
        check_id(reply_to)?;
    }
    let guard = store.lock()?;
    store.agent(id)?;
    let inbox = store.inbox(id)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(inbox.join(store::LISTEN_LOCK))?;
    match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {}
        Err(rustix::io::Errno::WOULDBLOCK) => {
            return Err(format!("a listener is already waiting for {id}").into());
        }
        Err(err) => return Err(err.into()),
    }
    drop(guard);
    let wake = Wake::new(&[&inbox], timeout)?;
    loop {
        let mut posts = read_records::<Post>(&inbox)?;
        if let Some(reply_to) = reply_to {
            posts.retain(|post| post.reply_to.as_deref() == Some(reply_to));
        }
        if !posts.is_empty() {
            posts.sort_unstable_by(|a, b| (a.at_ms, &a.id).cmp(&(b.at_ms, &b.id)));
            for post in posts {
                print_post(&post, "message", json)?;
            }
            return Ok(0);
        }
        if !wake.wait()? {
            return Ok(3);
        }
    }
}

fn notes(
    store: &Store,
    scope: &Scope,
    agents: &BTreeMap<String, Agent>,
    since: u64,
) -> Result<Vec<Post>> {
    let mut posts = read_records::<Post>(&store.notes)?;
    posts.retain(|post| {
        post.at_ms >= since
            && agents
                .get(&post.from)
                .is_some_and(|agent| scope.matches(agent, agents))
    });
    posts.sort_unstable_by(|a, b| (a.at_ms, &a.id).cmp(&(b.at_ms, &b.id)));
    Ok(posts)
}

fn watch(
    store: &Store,
    scope: Scope,
    since: Option<Duration>,
    timeout: Option<Duration>,
    json: bool,
) -> Result<()> {
    let since = cutoff(since).unwrap_or_else(now_ms);
    let wake = Wake::new(
        &[&store.status, &store.notes, &store.agents, &store.exits],
        timeout,
    )?;
    let boot = boot_id()?;
    let mut statuses = HashMap::new();
    let mut seen = HashSet::new();
    loop {
        let agents = store.all_agents()?;
        for agent in agents
            .values()
            .filter(|agent| agent.live(&boot) && scope.matches(agent, &agents))
        {
            if let Some(post) = read_json::<Post>(&record(&store.status, &agent.id))? {
                if statuses.get(&agent.id) != Some(&post.id) {
                    print_post(&post, "status", json)?;
                    statuses.insert(agent.id.clone(), post.id);
                }
            }
        }
        for post in notes(store, &scope, &agents, since)? {
            if seen.insert(post.id.clone()) {
                print_post(&post, "note", json)?;
            }
        }
        let mut exits = read_records::<AgentExit>(&store.exits)?;
        exits.retain(|exit| exit.at_ms >= since && !seen.contains(&exit.id));
        exits.sort_unstable_by(|a, b| (a.at_ms, &a.id).cmp(&(b.at_ms, &b.id)));
        for exit in exits {
            if let Some(agent) = agents
                .get(&exit.agent_id)
                .filter(|agent| scope.matches(agent, &agents))
            {
                if json {
                    print_json(&json!({"kind": "exit", "exit": exit, "name": agent.name}))?;
                } else {
                    writeln!(
                        io::stdout(),
                        "{}\t{}\t{}\texit\t{}",
                        exit.id,
                        exit.at_ms,
                        agent.id,
                        exit.exit_code
                    )?;
                }
                seen.insert(exit.id);
            }
        }
        if !wake.wait()? {
            return Ok(());
        }
    }
}

fn print_post(post: &Post, kind: &str, json_output: bool) -> Result<()> {
    if json_output {
        print_json(&json!({"kind": kind, "post": post}))
    } else {
        writeln!(
            io::stdout(),
            "{}\t{}\t{}\t{}\t{}",
            post.id,
            post.at_ms,
            post.from,
            post.state.as_deref().unwrap_or(kind),
            post.text
        )?;
        Ok(())
    }
}

fn print_json(value: &impl Serialize) -> Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}", serde_json::to_string(value)?)?;
    Ok(())
}

fn agent_id(id: Option<String>) -> Result<String> {
    id.or_else(|| env::var("RADIO_ID").ok())
        .ok_or_else(|| "no agent ID; launch with radio run or supply an ID".into())
}

fn text_or_stdin(text: Option<String>) -> Result<String> {
    if let Some(text) = text {
        return Ok(text);
    }
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

fn cutoff(since: Option<Duration>) -> Option<u64> {
    since.map(|since| now_ms().saturating_sub(since.as_millis().try_into().unwrap_or(u64::MAX)))
}

fn parse_duration(value: &str) -> std::result::Result<Duration, String> {
    let (number, unit) = value.split_at(value.bytes().take_while(u8::is_ascii_digit).count());
    let scale = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err("expected seconds or a duration such as 30s, 5m, 1h or 7d".to_owned()),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(scale))
        .map(Duration::from_secs)
        .ok_or_else(|| "invalid duration".to_owned())
}
