use std::collections::HashMap;
use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

mod cluster;
mod jobcmd;
mod projects;
mod remote;

const REFRESH_SECS: u64 = 20;
const TARGET_COLS: usize = 50; // sidebar width used by the `open` subcommand
const SQUEUE_FMT: &str = "%.18i|%j|%T|%M|%D|%a|%R|%N";
const MAX_PBS_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_SCHEDULER_STDOUT_BYTES: usize = MAX_PBS_JSON_BYTES;
const MAX_SCHEDULER_STDERR_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Scheduler {
    Slurm,
    Pbs,
}

#[derive(Clone, Debug)]
struct Machine {
    name: String,
    host: String,
    scheduler: Scheduler,
    scheduler_user: String,
    scheduler_command: String,
    ssh_user: Option<String>,
    session: String, // herdr session on the cluster to report to; "" = default
    storage: Vec<String>, // remote paths for disk-usage bars; [] = defaults
    slurm_conf: Option<String>, // exported as SLURM_CONF before every remote script
}

impl Machine {
    fn ssh_target(&self) -> String {
        match &self.ssh_user {
            Some(user) if !user.is_empty() => format!("{user}@{}", self.host),
            _ => self.host.clone(),
        }
    }
}

#[derive(Clone)]
struct Job {
    id: String,
    name: String,
    state: String,
    elapsed: String,
    nodes: String,
    account: String,
    reason: String,
    where_: String,
}

type QueryResult = Result<Vec<Job>, String>;

// ------------------------------------------------------------------ config --

fn config_dir() -> PathBuf {
    if let Ok(d) = env::var("HERDR_PLUGIN_CONFIG_DIR") {
        return PathBuf::from(d);
    }
    // Ask herdr for the canonical plugin config dir (works when run from a
    // pane, an action, or manually with herdr on PATH).
    let args = vec![
        herdr_bin(),
        "plugin".into(),
        "config-dir".into(),
        "ivan.herdr-slurm".into(),
    ];
    if let Some(out) = run_capture(&args) {
        let t = out.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    // Platform fallback: herdr's default plugin config layout.
    let base = if cfg!(windows) {
        env::var("APPDATA").map(PathBuf::from).unwrap_or_default()
    } else if cfg!(target_os = "macos") {
        env::var("HOME")
            .map(|h| PathBuf::from(h).join("Library/Application Support"))
            .unwrap_or_default()
    } else {
        env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|_| env::var("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_default()
    };
    base.join("herdr")
        .join("plugins")
        .join("config")
        .join("ivan.herdr-slurm")
}

const TEMPLATE: &str = r#"# herdr scheduler machines. One [[machine]] block per cluster.
# `scheduler` is "slurm" (default) or "pbs".
# `scheduler_user` is the account whose jobs should be shown.
# `scheduler_command` optionally sets the remote scheduler executable.
# SSH uses Host/User from ~/.ssh/config unless `ssh_user` is set.
# Legacy `user` remains an alias for `scheduler_user`.
# `name` is display-only: the pane heading.
# The sidebar token is reported to the herdr server ON the cluster itself
# (over ssh to `host`), so no herdr machine label has to match.
# `session` (optional) is the herdr session on the cluster whose workspaces
# get the sidebar token; omit it for the default session.
# `storage` (optional) lists remote paths whose disk usage is shown, e.g.
# storage = ["$HOME", "/mnt/scratch"]; `$HOME`/`$USER` expand on the cluster.
# `slurm_conf` (optional) is exported as SLURM_CONF before every remote command,
# e.g. slurm_conf = "~/slurm-custom/slurm/custom_slurm.conf".

[[machine]]
name = "MyCluster"
host = "login.example.org"
scheduler = "slurm"
scheduler_user = "your-cluster-login"
# scheduler_command = "/path/to/squeue"
# session = "agents"
"#;

fn load_machines() -> Option<Vec<Machine>> {
    let path = config_dir().join("machines.toml");
    if !path.exists() {
        let _ = std::fs::create_dir_all(config_dir());
        let _ = std::fs::write(&path, TEMPLATE);
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            println!("herdr-slurm: cannot read {}: {}", path.display(), e);
            return None;
        }
    };
    let parsed = match parse_machines(&raw) {
        Ok(v) => v,
        Err(ParseMachinesError::InvalidToml(e)) => {
            println!("herdr-slurm: invalid TOML in {}: {}", path.display(), e);
            return None;
        }
        Err(ParseMachinesError::NoValidMachines(e)) => {
            println!("herdr-slurm: invalid config in {}: {}", path.display(), e);
            return None;
        }
    };
    for warning in parsed.warnings {
        println!("herdr-slurm: {warning}");
    }
    Some(parsed.machines)
}

#[derive(Debug)]
enum ParseMachinesError {
    InvalidToml(String),
    NoValidMachines(String),
}

impl std::fmt::Display for ParseMachinesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidToml(error) | Self::NoValidMachines(error) => f.write_str(error),
        }
    }
}

#[derive(Debug)]
struct ParsedMachines {
    machines: Vec<Machine>,
    warnings: Vec<String>,
}

fn parse_machines(raw: &str) -> Result<ParsedMachines, ParseMachinesError> {
    let value: toml::Value =
        toml::from_str(raw).map_err(|e| ParseMachinesError::InvalidToml(e.to_string()))?;
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    if let Some(list) = value.get("machine").and_then(|v| v.as_array()) {
        for m in list {
            match parse_machine_entry(m) {
                Ok(machine) => out.push(machine),
                Err(error) => {
                    warnings.push(format!("skipping machine '{}': {error}", machine_label(m)))
                }
            }
        }
    }
    if out.is_empty() {
        let details = if warnings.is_empty() {
            "no [[machine]] entries".to_string()
        } else {
            format!("no valid machines; {}", warnings.join("; "))
        };
        return Err(ParseMachinesError::NoValidMachines(details));
    }
    Ok(ParsedMachines {
        machines: out,
        warnings,
    })
}

/// Best-effort identifier for a `[[machine]]` entry, used in skip warnings.
fn machine_label(entry: &toml::Value) -> String {
    for key in ["name", "host"] {
        if let Some(value) = entry.get(key).and_then(|v| v.as_str()) {
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    "<unnamed>".to_string()
}

/// Validate one `[[machine]]` entry. Errors describe the offending field and
/// only ever reject that entry, never the rest of the config.
fn parse_machine_entry(entry: &toml::Value) -> Result<Machine, String> {
    let g = |k: &str| {
        entry
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let legacy_user = g("user");
    let scheduler = match g("scheduler").to_ascii_lowercase().as_str() {
        "" | "slurm" => Scheduler::Slurm,
        "pbs" | "openpbs" => Scheduler::Pbs,
        other => return Err(format!("unsupported scheduler '{other}'")),
    };
    let scheduler_command = match g("scheduler_command") {
        value if value.is_empty() => match scheduler {
            Scheduler::Slurm => "squeue".into(),
            Scheduler::Pbs => "qstat".into(),
        },
        value => value,
    };
    if scheduler_command.starts_with('-')
        || !scheduler_command
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '\\' | '_' | '-' | '.'))
    {
        return Err(format!("invalid scheduler_command '{scheduler_command}'"));
    }
    let scheduler_user = match g("scheduler_user") {
        value if value.is_empty() => legacy_user,
        value => value,
    };
    if scheduler_user.is_empty()
        || !scheduler_user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(format!("invalid scheduler_user '{scheduler_user}'"));
    }
    let ssh_user = match g("ssh_user") {
        value if value.is_empty() => None,
        value => Some(value),
    };
    let host = g("host");
    if host.is_empty()
        || host.starts_with('-')
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '[' | ']'))
    {
        return Err(format!("invalid host '{host}'"));
    }
    if let Some(user) = &ssh_user {
        if user.starts_with('-')
            || !user
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Err(format!("invalid ssh_user '{user}'"));
        }
    }
    // `session` lands inside a double-quoted remote shell argument
    // (`herdr --session "..."`), so reject anything that could escape it.
    let session = g("session");
    if !session.is_empty()
        && !session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(format!("invalid session '{session}'"));
    }
    let storage = match entry.get("storage") {
        None => Vec::new(),
        Some(value) => parse_storage(value)?,
    };
    let slurm_conf = match entry.get("slurm_conf") {
        None => None,
        Some(value) => match value.as_str() {
            Some(p) if valid_remote_path(p) => Some(p.to_string()),
            _ => {
                let shown = value.as_str().map_or_else(|| value.to_string(), str::to_string);
                return Err(format!("invalid slurm_conf '{shown}'"));
            }
        },
    };
    Ok(Machine {
        name: g("name"),
        host,
        scheduler,
        scheduler_user,
        scheduler_command,
        ssh_user,
        session,
        storage,
        slurm_conf,
    })
}

/// Remote paths land in a remote shell command: non-empty, only
/// `[A-Za-z0-9_./~$-]`, without `..` components (`$HOME`/`$USER` expand remotely).
fn valid_remote_path(p: &str) -> bool {
    !p.is_empty()
        && p.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.' | '~' | '$')
        })
        && !p.split('/').any(|seg| seg == "..")
}

/// `storage` paths: each must pass `valid_remote_path`.
fn parse_storage(value: &toml::Value) -> Result<Vec<String>, String> {
    let invalid = |p: &str| format!("invalid storage path '{p}'");
    let list = value.as_array().ok_or_else(|| invalid(&value.to_string()))?;
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let p = item.as_str().ok_or_else(|| invalid(&item.to_string()))?;
        if !valid_remote_path(p) {
            return Err(invalid(p));
        }
        out.push(p.to_string());
    }
    Ok(out)
}

// -------------------------------------------------------------------- data --

fn remote_command(machine: &Machine) -> String {
    let prelude = remote::prelude(machine);
    match machine.scheduler {
        Scheduler::Slurm => format!(
            "{prelude}{} -u {} -h -o '{SQUEUE_FMT}'",
            machine.scheduler_command, machine.scheduler_user
        ),
        Scheduler::Pbs => format!("{prelude}{} -f -F json", machine.scheduler_command),
    }
}

// argv for running a command on the cluster over ssh. The local CLI's
// remote path (`herdr --machine <label> ...`) is NOT used on purpose: on
// Windows it allocates a visible console window whenever the caller has no
// console (the detached daemon), flashing a window every poll cycle.
fn ssh_argv(target: &str, remote: &str) -> Vec<String> {
    let mut v: Vec<String> = [
        "ssh",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "LogLevel=ERROR",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    v.push(target.to_string());
    v.push(remote.to_string());
    v
}

fn query_machine(machine: &Machine) -> QueryResult {
    let args = ssh_argv(&machine.ssh_target(), &remote_command(machine));
    let mut command = new_command(&args[0]);
    command.args(&args[1..]).stderr(Stdio::piped());
    let out = run_command_with_timeout(&mut command, Duration::from_secs(15))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err.lines().last().unwrap_or("scheduler query failed");
        return Err(truncate(last, 100));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if machine.scheduler == Scheduler::Pbs {
        return parse_pbs_jobs(&text, &machine.scheduler_user);
    }
    Ok(parse_slurm_jobs(&text))
}

fn run_command_with_timeout(command: &mut Command, timeout: Duration) -> Result<Output, String> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| "ssh not found in PATH".to_string())?;
    let mut stdout = child.stdout.take().ok_or("failed to capture stdout")?;
    let mut stderr = child.stderr.take().ok_or("failed to capture stderr")?;
    let stdout_reader =
        std::thread::spawn(move || read_bounded(&mut stdout, MAX_SCHEDULER_STDOUT_BYTES));
    let stderr_reader =
        std::thread::spawn(move || read_bounded(&mut stderr, MAX_SCHEDULER_STDERR_BYTES));
    let started = Instant::now();
    let mut status = None;
    loop {
        match child.try_wait() {
            Ok(Some(exit_status)) => status = Some(exit_status),
            Ok(None) => {}
            Err(error) => {
                terminate_command(&mut child);
                let _ = child.wait();
                return Err(error.to_string());
            }
        }
        if status.is_some() && stdout_reader.is_finished() && stderr_reader.is_finished() {
            break;
        }
        if started.elapsed() >= timeout {
            terminate_command(&mut child);
            if status.is_none() {
                let _ = child.wait();
            }
            return Err(format!(
                "scheduler query timed out after {}s",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let (stdout, stdout_exceeded) = stdout_reader
        .join()
        .map_err(|_| "stdout reader panicked".to_string())?
        .map_err(|error| error.to_string())?;
    let (stderr, stderr_exceeded) = stderr_reader
        .join()
        .map_err(|_| "stderr reader panicked".to_string())?
        .map_err(|error| error.to_string())?;

    let status = status.ok_or("scheduler command exited without a status")?;
    if stdout_exceeded {
        return Err(format!(
            "scheduler stdout exceeded {MAX_SCHEDULER_STDOUT_BYTES} bytes"
        ));
    }
    if stderr_exceeded {
        return Err(format!(
            "scheduler stderr exceeded {MAX_SCHEDULER_STDERR_BYTES} bytes"
        ));
    }

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn read_bounded(reader: &mut impl Read, limit: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::with_capacity(limit.min(64 * 1024));
    let mut buffer = [0_u8; 64 * 1024];
    let mut exceeded = false;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let remaining = limit.saturating_sub(bytes.len());
        bytes.extend_from_slice(&buffer[..count.min(remaining)]);
        exceeded |= count > remaining;
    }
    Ok((bytes, exceeded))
}

fn terminate_command(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = child.kill();
}

fn parse_slurm_jobs(text: &str) -> Vec<Job> {
    let mut jobs = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('|').map(str::trim).collect();
        if parts.len() != 8 {
            continue;
        }
        jobs.push(Job {
            id: parts[0].into(),
            name: parts[1].into(),
            state: parts[2].into(),
            elapsed: parts[3].into(),
            nodes: parts[4].into(),
            account: parts[5].into(),
            reason: parts[6].into(),
            where_: parts[7].into(),
        });
    }
    jobs
}

fn parse_pbs_jobs(text: &str, scheduler_user: &str) -> QueryResult {
    let repaired = repair_pbs_json(text)?;
    let root: serde_json::Value = serde_json::from_str(&repaired).map_err(|e| e.to_string())?;
    let jobs = root
        .get("Jobs")
        .and_then(|value| value.as_object())
        .ok_or("qstat JSON has no Jobs object")?;
    let mut parsed = Vec::new();
    for (id, value) in jobs {
        let Some(job) = value.as_object() else {
            continue;
        };
        let owner = job
            .get("Job_Owner")
            .and_then(|value| value.as_str())
            .or_else(|| job.get("euser").and_then(|value| value.as_str()))
            .or_else(|| {
                job.get("Variable_List")
                    .and_then(|value| value.as_object())
                    .and_then(|variables| variables.get("PBS_O_LOGNAME"))
                    .and_then(|value| value.as_str())
            });
        if owner.and_then(|owner| owner.split('@').next()) != Some(scheduler_user) {
            continue;
        }
        let string = |key: &str| {
            job.get(key)
                .and_then(|value| value.as_str())
                .map(sanitize_display_text)
                .unwrap_or_default()
        };
        let resources = job.get("Resource_List").and_then(|value| value.as_object());
        let nodes = resources
            .and_then(|resources| resources.get("nodect"))
            .and_then(json_scalar)
            .or_else(|| {
                resources
                    .and_then(|resources| resources.get("select"))
                    .and_then(|value| value.as_str())
                    .map(nodes_from_select)
            })
            .unwrap_or_default();
        let account = ["Account_Name", "project"]
            .iter()
            .find_map(|key| job.get(*key).and_then(json_scalar))
            .unwrap_or_default();
        let elapsed = job
            .get("resources_used")
            .and_then(|value| value.as_object())
            .and_then(|resources| resources.get("walltime"))
            .and_then(json_scalar)
            .unwrap_or_default();
        let state = normalize_pbs_state(&string("job_state"));
        parsed.push(Job {
            id: sanitize_display_text(id),
            name: string("Job_Name"),
            state,
            elapsed,
            nodes,
            account,
            reason: string("comment"),
            where_: string("exec_host"),
        });
    }
    Ok(parsed)
}

fn sanitize_display_text(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn repair_pbs_json(text: &str) -> Result<String, String> {
    if text.len() > MAX_PBS_JSON_BYTES {
        return Err(format!(
            "qstat JSON is too large ({} bytes; limit is {MAX_PBS_JSON_BYTES})",
            text.len()
        ));
    }

    let chars: Vec<char> = text.chars().collect();
    let mut repaired = String::with_capacity(text.len());
    let mut in_string = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if in_string {
            match ch {
                '"' => {
                    in_string = false;
                    repaired.push(ch);
                }
                '\\' if index + 1 < chars.len() => {
                    let escaped = chars[index + 1];
                    let valid_unicode = escaped == 'u'
                        && index + 5 < chars.len()
                        && chars[index + 2..=index + 5]
                            .iter()
                            .all(|digit| digit.is_ascii_hexdigit());
                    if matches!(escaped, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't')
                        || valid_unicode
                    {
                        repaired.push(ch);
                        repaired.push(escaped);
                        index += 2;
                        continue;
                    }
                    repaired.push_str("\\\\");
                }
                c if c.is_control() => repaired.push(' '),
                _ => repaired.push(ch),
            }
            index += 1;
            continue;
        }

        if ch == '"' {
            in_string = true;
            repaired.push(ch);
            index += 1;
            continue;
        }
        if ch.is_control() {
            repaired.push(' ');
            index += 1;
            continue;
        }

        let token_len = [
            "-infinity",
            "+infinity",
            "infinity",
            "-inf",
            "+inf",
            "nan",
            "inf",
        ]
        .iter()
        .find(|token| {
            let token_len = token.len();
            index + token_len <= chars.len()
                && chars[index..index + token_len]
                    .iter()
                    .zip(token.chars())
                    .all(|(actual, expected)| actual.eq_ignore_ascii_case(&expected))
        })
        .map(|token| token.len());
        if let Some(len) = token_len {
            let before_ok = index == 0 || !chars[index - 1].is_ascii_alphanumeric();
            let after = index + len;
            let after_ok = after >= chars.len() || !chars[after].is_ascii_alphanumeric();
            if before_ok && after_ok {
                repaired.push_str("null");
                index += len;
                continue;
            }
        }
        repaired.push(ch);
        index += 1;
    }
    Ok(repaired)
}

fn json_scalar(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(value) => Some(value.clone()),
        serde_json::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn nodes_from_select(select: &str) -> String {
    select
        .split('+')
        .map(|chunk| {
            chunk
                .split(':')
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(1)
        })
        .sum::<u64>()
        .to_string()
}

fn normalize_pbs_state(state: &str) -> String {
    match state {
        "R" | "B" => "RUNNING".into(),
        "Q" | "W" => "PENDING".into(),
        "H" | "S" | "U" => "SUSPENDED".into(),
        "E" => "COMPLETING".into(),
        "C" | "F" | "X" => "COMPLETED".into(),
        "T" => "TRANSIT".into(),
        "M" => "MOVED".into(),
        other => format!("UNKNOWN({other})"),
    }
}

fn truncate(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

fn state_col(s: &str) -> &'static str {
    match s {
        "RUNNING" => "\x1b[32m",
        "PENDING" => "\x1b[33m",
        "COMPLETING" => "\x1b[36m",
        "SUSPENDED" => "\x1b[35m",
        "FAILED" | "CANCELLED" | "TIMEOUT" | "OUT_OF_MEMORY" => "\x1b[31m",
        _ => "\x1b[90m",
    }
}

fn pad(s: &str, width: usize) -> String {
    let mut out = s.to_string();
    while out.chars().count() < width {
        out.push(' ');
    }
    out
}

fn pad_left(s: &str, width: usize) -> String {
    let mut out = String::new();
    while out.chars().count() + s.chars().count() < width {
        out.push(' ');
    }
    out.push_str(s);
    out
}

// ------------------------------------------------------------------ render --

fn terminal_width() -> usize {
    crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(100)
}

fn render(
    machines: &[Machine],
    results: &HashMap<String, QueryResult>,
    updated: SystemTime,
) -> String {
    let w = terminal_width().max(20);
    let mut out = String::from("\x1b[2J\x1b[H");
    let title = " Scheduler Jobs ";
    let pad_l = (w.saturating_sub(title.len())) / 2;
    out.push_str(&format!(
        "\x1b[1;7m{}{}\x1b[0m\r\n",
        " ".repeat(pad_l),
        title
    ));
    let stamp = local_timestamp(&updated);
    out.push_str(&format!(
        "updated {} · {}s poll · \x1b[1mr\x1b[0m refresh · \x1b[1mq\x1b[0m quit\r\n",
        stamp, REFRESH_SECS
    ));
    for m in machines {
        out.push_str("\r\n");
        out.push_str(&format!(
            "\x1b[1m▸ {}\x1b[0m  ({} on {})\r\n",
            m.name,
            m.scheduler_user,
            m.ssh_target()
        ));
        let jobs = match results.get(&m.name) {
            Some(Ok(j)) => j,
            Some(Err(e)) => {
                out.push_str(&format!("  \x1b[31m✗ {}\x1b[0m\r\n", e));
                continue;
            }
            None => continue,
        };
        if jobs.is_empty() {
            out.push_str("  \x1b[90m(no jobs in queue)\x1b[0m\r\n");
            continue;
        }
        let mut counts: Vec<(String, usize)> = Vec::new();
        for j in jobs {
            if let Some(c) = counts.iter_mut().find(|(s, _)| *s == j.state) {
                c.1 += 1;
            } else {
                counts.push((j.state.clone(), 1));
            }
        }
        counts.sort();
        let summary: Vec<String> = counts
            .iter()
            .map(|(s, n)| format!("{}{}:{}\x1b[0m", state_col(s), s, n))
            .collect();
        out.push_str(&format!("  {}\r\n", summary.join("  ")));
        render_jobs(&mut out, jobs, w);
    }
    out.push_str("\r\n");
    out
}

fn render_jobs(out: &mut String, jobs: &[Job], w: usize) {
    if w >= 96 {
        out.push_str(&format!(
            "\x1b[90m  {} {} {} {} {}  {}  REASON/NODELIST\x1b[0m\r\n",
            pad("JOBID", 16),
            pad("NAME", 20),
            pad("ACCOUNT", 12),
            pad("STATE", 11),
            pad_left("ELAPSED", 10),
            pad_left("NODES", 5)
        ));
        for j in jobs {
            let tail = if j.state == "PENDING" && !j.reason.is_empty() {
                &j.reason
            } else {
                &j.where_
            };
            out.push_str(&format!(
                "  {} {} {} {}{}\x1b[0m {}  {}  {}\r\n",
                pad(&truncate(&j.id, 16), 16),
                pad(&truncate(&j.name, 20), 20),
                pad(&truncate(&j.account, 12), 12),
                state_col(&j.state),
                pad(&truncate(&j.state, 11), 11),
                pad_left(&j.elapsed, 10),
                pad_left(&j.nodes, 5),
                truncate(tail, 60)
            ));
        }
    } else if w >= 64 {
        out.push_str(&format!(
            "\x1b[90m  {} {} {} {} {}  {}\x1b[0m\r\n",
            pad("JOBID", 14),
            pad("NAME", 14),
            pad("ACCOUNT", 12),
            pad("STATE", 8),
            pad_left("ELAPSED", 8),
            pad_left("NODES", 4)
        ));
        for j in jobs {
            out.push_str(&format!(
                "  {} {} {} {}{}\x1b[0m {}  {}\r\n",
                pad(&truncate(&j.id, 14), 14),
                pad(&truncate(&j.name, 14), 14),
                pad(&truncate(&j.account, 12), 12),
                state_col(&j.state),
                pad(&truncate(&j.state, 8), 8),
                pad_left(&j.elapsed, 8),
                pad_left(&j.nodes, 4)
            ));
        }
    } else {
        out.push_str(&format!(
            "\x1b[90m  {} {} {}  TAIL\x1b[0m\r\n",
            pad("JOBID", 12),
            pad("STATE", 7),
            pad_left("ELAPSED", 8)
        ));
        let room = w.saturating_sub(2 + 12 + 1 + 7 + 1 + 8 + 2);
        for j in jobs {
            let tail = if j.state == "PENDING" && !j.reason.is_empty() {
                &j.reason
            } else {
                &j.where_
            };
            out.push_str(&format!(
                "  {} {}{}\x1b[0m {}  {}\r\n",
                pad(&truncate(&j.id, 12), 12),
                state_col(&j.state),
                pad(&truncate(&j.state, 7), 7),
                pad_left(&j.elapsed, 8),
                truncate(tail, room)
            ));
        }
    }
}

fn local_timestamp(t: &SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = (*t).into();
    dt.format("%Y-%m-%d %H:%M:%S").to_string()
}

// ----------------------------------------------------------- token reporting --

fn herdr_bin() -> String {
    env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".into())
}

// Every child this program spawns is capture-only (stdout/stderr piped or
// null). On Windows, console-subsystem children (ssh, herdr) launched from
// the console-less daemon would each allocate a fresh, visible console
// window; CREATE_NO_WINDOW prevents that. It is harmless when a console
// already exists (pane, action), so apply it unconditionally.
fn new_command<S: AsRef<std::ffi::OsStr>>(prog: S) -> Command {
    let mut cmd = Command::new(prog);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn run_capture(args: &[String]) -> Option<String> {
    let out = new_command(&args[0]).args(&args[1..]).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

// A herdr CLI invocation for the herdr server on the cluster, pinned to the
// machine's configured session (tokens must land in the session the user's
// sidebar actually shows). `session` is validated at config load, so the
// double-quoted interpolation is safe.
fn remote_herdr(m: &Machine, sub: &str) -> String {
    if m.session.is_empty() {
        format!("herdr {sub}")
    } else {
        format!("herdr --session \"{}\" {sub}", m.session)
    }
}

fn workspace_ids(m: &Machine, cache: &mut HashMap<String, (Instant, Vec<String>)>) -> Vec<String> {
    if let Some((ts, ids)) = cache.get(&m.name) {
        if ts.elapsed() < Duration::from_secs(300) && !ids.is_empty() {
            return ids.clone();
        }
    }
    let args = ssh_argv(&m.ssh_target(), &remote_herdr(m, "workspace list"));
    let mut ids = Vec::new();
    if let Some(stdout) = run_capture(&args) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&stdout) {
            if let Some(list) = v.pointer("/result/workspaces").and_then(|w| w.as_array()) {
                for w in list {
                    if let Some(id) = w.get("workspace_id").and_then(|i| i.as_str()) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }
    if !ids.is_empty() {
        cache.insert(m.name.clone(), (Instant::now(), ids.clone()));
    }
    ids
}

fn summarize(jobs: &QueryResult) -> String {
    match jobs {
        Err(e) => format!("✗ {e}"),
        Ok(js) => {
            let run = js.iter().filter(|j| j.state == "RUNNING").count();
            let pend = js.iter().filter(|j| j.state == "PENDING").count();
            let mut bits = vec![format!("{run} run")];
            if pend > 0 {
                bits.push(format!("{pend} pend"));
            }
            if run + pend < js.len() {
                bits.push(format!("{} other", js.len() - run - pend));
            }
            bits.join(", ")
        }
    }
}

fn report_sidebar_token(machines: &[Machine], results: &HashMap<String, QueryResult>) {
    let mut cache: HashMap<String, (Instant, Vec<String>)> = HashMap::new();
    let ttl_ms = (REFRESH_SECS + 70) * 1000;
    for m in machines {
        let machine_ids = workspace_ids(m, &mut cache);
        if machine_ids.is_empty() {
            // No reachable herdr server on the cluster: nowhere to report.
            // Tokens only ever land on the cluster's own workspaces, never
            // on local ones.
            continue;
        }
        let value = summarize(&results[&m.name]);
        for wid in &machine_ids {
            let remote = remote_herdr(
                m,
                &format!(
                    "workspace report-metadata {wid} --source ivan.herdr-slurm \
                     --token \"scheduler={value}\" --token \"slurm={value}\" \
                     --ttl-ms {ttl_ms}"
                ),
            );
            let args = ssh_argv(&m.ssh_target(), &remote);
            let _ = new_command(&args[0]).args(&args[1..]).output();
        }
    }
}

// ------------------------------------------------------------------ actions --

/// JSON document for one machine's query result (consumed by the herdr-app mod).
fn machine_snapshot(m: &Machine, result: &QueryResult, fetched_at: i64) -> serde_json::Value {
    let (error, jobs) = match result {
        Ok(jobs) => (serde_json::Value::Null, jobs.as_slice()),
        Err(e) => (serde_json::Value::String(e.clone()), &[][..]),
    };
    serde_json::json!({
        "name": m.name,
        "host": m.host,
        "ssh_target": m.ssh_target(),
        "scheduler": match m.scheduler { Scheduler::Slurm => "slurm", Scheduler::Pbs => "pbs" },
        "user": m.scheduler_user,
        "error": error,
        "fetched_at": fetched_at,
        "jobs": jobs.iter().map(|j| serde_json::json!({
            "id": j.id, "name": j.name, "state": j.state, "elapsed": j.elapsed,
            "nodes": j.nodes, "account": j.account, "reason": j.reason, "where": j.where_,
        })).collect::<Vec<_>>(),
    })
}

/// `snapshot`: poll every machine once, in parallel, and print one JSON document.
/// Config problems are reported as `{"error": ...}` so the mod can show them.
fn cmd_snapshot() {
    let parsed = match remote::load_parsed() {
        Ok(p) => p,
        Err(e) => {
            return remote::print_json(serde_json::json!({ "error": e, "machines": [] }))
        }
    };
    let now = chrono::Utc::now().timestamp();
    let results: Vec<QueryResult> = std::thread::scope(|s| {
        let handles: Vec<_> = parsed
            .machines
            .iter()
            .map(|m| s.spawn(move || query_machine(m)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("query panicked".into())))
            .collect()
    });
    let machines: Vec<_> = parsed
        .machines
        .iter()
        .zip(&results)
        .map(|(m, r)| machine_snapshot(m, r, now))
        .collect();
    println!(
        "{}",
        serde_json::json!({ "error": null, "warnings": parsed.warnings, "machines": machines })
    );
}

fn cmd_refresh() {
    let machines = match load_machines() {
        Some(m) => m,
        None => return,
    };
    for m in &machines {
        println!("▸ {} ({} on {})", m.name, m.scheduler_user, m.ssh_target());
        match query_machine(m) {
            Err(e) => println!("  ✗ {e}"),
            Ok(jobs) if jobs.is_empty() => println!("  (no jobs in queue)"),
            Ok(jobs) => {
                for j in &jobs {
                    println!(
                        "  {} {} {} {} {}  {}",
                        pad(&truncate(&j.id, 16), 16),
                        pad(&truncate(&j.name, 20), 20),
                        pad(&truncate(&j.account, 12), 12),
                        pad(&truncate(&j.state, 11), 11),
                        pad_left(&j.elapsed, 10),
                        j.where_
                    );
                }
            }
        }
    }
}

fn cmd_open() {
    let herdr = herdr_bin();
    let entrypoint = if cfg!(windows) {
        "jobs-windows"
    } else {
        "jobs"
    };
    let plugin = env::var("HERDR_PLUGIN_ID").unwrap_or_else(|_| "ivan.herdr-slurm".into());
    let out = new_command(&herdr)
        .args([
            "plugin",
            "pane",
            "open",
            "--plugin",
            &plugin,
            "--entrypoint",
            entrypoint,
        ])
        .output()
        .expect("failed to run herdr");
    if !out.status.success() {
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
        std::process::exit(out.status.code().unwrap_or(1));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let pane_id = serde_json::from_str::<serde_json::Value>(&stdout)
        .ok()
        .and_then(|v| {
            v.pointer("/result/plugin_pane/pane/pane_id")
                .and_then(|p| p.as_str())
                .map(str::to_string)
        });
    let pane_id = match pane_id {
        Some(p) => p,
        None => return, // already open
    };
    // The split layout can take a moment to settle after `pane open`.
    let mut last_err = String::new();
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(200));
        match resize_sidebar(&herdr, &pane_id) {
            Ok(()) => return,
            Err(e) => last_err = e,
        }
    }
    eprintln!("herdr-slurm: could not resize pane to sidebar width: {last_err}");
}

fn resize_sidebar(herdr: &str, pane_id: &str) -> Result<(), String> {
    let stdout = run_capture(&[herdr.to_string(), "pane".into(), "edges".into()])
        .ok_or("pane edges failed")?;
    let v: serde_json::Value = serde_json::from_str(&stdout).map_err(|e| e.to_string())?;
    let layout = v.pointer("/result/edges/layout").ok_or("no layout")?;
    let area_w = layout
        .pointer("/area/width")
        .and_then(|w| w.as_u64())
        .ok_or("no area")? as i64;
    let (x, width) = layout
        .pointer("/panes")
        .and_then(|p| p.as_array())
        .and_then(|panes| {
            panes
                .iter()
                .find(|p| p.get("pane_id").and_then(|i| i.as_str()) == Some(pane_id))
        })
        .and_then(|p| {
            Some((
                p.pointer("/rect/x").and_then(|v| v.as_i64())?,
                p.pointer("/rect/width").and_then(|v| v.as_i64())?,
            ))
        })
        .ok_or("pane not found in layout")?;
    if (width - TARGET_COLS as i64).abs() < 3 {
        return Ok(());
    }
    let target_x = (area_w - TARGET_COLS as i64).max(0);
    let delta = target_x - x;
    if delta.abs() < 2 {
        return Ok(());
    }
    let direction = if delta > 0 { "right" } else { "left" };
    let amount = (delta.abs() as f64 / area_w as f64).min(0.45);
    let out = new_command(herdr)
        .args([
            "pane",
            "resize",
            "--pane",
            pane_id,
            "--direction",
            direction,
            "--amount",
        ])
        .arg(format!("{amount:.4}"))
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err("resize failed".into())
    }
}

// --------------------------------------------------------------- daemon --

// The Machines sidebar `$slurm`/`$scheduler` token must outlive the jobs
// pane, so polling and token reporting happen in a detached background
// process. A heartbeat file in the plugin state dir is the liveness signal;
// deleting it asks the daemon to stop.

const DAEMON_ALIVE_SECS: u64 = 40; // heartbeat younger than this = daemon running
const HERDR_DEAD_CYCLE_LIMIT: u32 = 90; // ~30 min at 20 s polling

fn state_dir() -> PathBuf {
    if let Ok(d) = env::var("HERDR_PLUGIN_STATE_DIR") {
        return PathBuf::from(d);
    }
    config_dir()
}

fn heartbeat_path() -> PathBuf {
    state_dir().join("daemon.heartbeat")
}

fn heartbeat_age() -> Option<Duration> {
    std::fs::metadata(heartbeat_path())
        .and_then(|md| md.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
}

fn cmd_start() {
    if let Some(age) = heartbeat_age() {
        if age < Duration::from_secs(DAEMON_ALIVE_SECS) {
            return; // daemon already running
        }
    }
    let exe = match env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("herdr-slurm: cannot locate own executable: {e}");
            return;
        }
    };
    let mut cmd = new_command(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        // Detach from the caller's console so closing a herdr pane does not
        // take the daemon down with it.
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    if let Err(e) = cmd.spawn() {
        eprintln!("herdr-slurm: failed to spawn daemon: {e}");
    }
}

fn cmd_stop() {
    let _ = std::fs::remove_file(heartbeat_path());
}

fn cmd_daemon() {
    let _ = std::fs::create_dir_all(state_dir());
    let hb = heartbeat_path();
    let mut beat_once = false;
    let mut herdr_dead: u32 = 0;
    loop {
        if beat_once && !hb.exists() {
            break; // stop requested
        }
        let _ = std::fs::write(&hb, std::process::id().to_string());
        beat_once = true;
        // If herdr is gone there is nobody to show tokens to; give up after
        // ~30 minutes so the process does not linger forever.
        let probe = vec![herdr_bin(), "workspace".into(), "list".into()];
        if run_capture(&probe).is_some() {
            herdr_dead = 0;
        } else {
            herdr_dead += 1;
            if herdr_dead >= HERDR_DEAD_CYCLE_LIMIT {
                break;
            }
        }
        if let Some(machines) = load_machines() {
            let mut results: HashMap<String, QueryResult> = HashMap::new();
            for m in &machines {
                results.insert(m.name.clone(), query_machine(m));
            }
            report_sidebar_token(&machines, &results);
        }
        std::thread::sleep(Duration::from_secs(REFRESH_SECS));
    }
    let _ = std::fs::remove_file(&hb);
}

// -------------------------------------------------------------------- main --

fn cmd_sidebar() {
    use crossterm::event::{Event, KeyCode, KeyEventKind};
    // Make sure the background token reporter is running so the Machines
    // sidebar keeps job counts even after this pane is closed.
    cmd_start();
    let _ = crossterm::terminal::enable_raw_mode();
    let mut stdout = std::io::stdout();
    let _ = crossterm::execute!(stdout, crossterm::terminal::LeaveAlternateScreen);
    loop {
        let machines = match load_machines() {
            Some(m) => m,
            None => {
                std::thread::sleep(Duration::from_secs(REFRESH_SECS));
                continue;
            }
        };
        let mut results: HashMap<String, QueryResult> = HashMap::new();
        for m in &machines {
            results.insert(m.name.clone(), query_machine(m));
        }
        print!("{}", render(&machines, &results, SystemTime::now()));
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let deadline = Instant::now() + Duration::from_secs(REFRESH_SECS);
        let mut quit = false;
        while Instant::now() < deadline {
            if crossterm::event::poll(Duration::from_millis(200)).unwrap_or(false) {
                if let Ok(Event::Key(k)) = crossterm::event::read() {
                    if k.kind != KeyEventKind::Press {
                        continue;
                    }
                    match k.code {
                        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => quit = true,
                        KeyCode::Char('r') | KeyCode::Char('R') => break,
                        _ => {}
                    }
                }
            }
            if quit {
                break;
            }
        }
        if quit {
            break;
        }
    }
    let _ = crossterm::terminal::disable_raw_mode();
}

#[allow(dead_code)]
fn cmd_keytest() {
    use crossterm::event::{KeyCode, KeyEventKind};
    match crossterm::terminal::enable_raw_mode() {
        Ok(()) => println!("raw mode: OK"),
        Err(e) => println!("raw mode FAILED: {e}"),
    }
    println!("waiting for keys... (10s)");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if crossterm::event::poll(Duration::from_millis(200)).unwrap_or(false) {
            match crossterm::event::read() {
                Ok(ev) => println!("event: {ev:?}"),
                Err(e) => println!("read err: {e}"),
            }
        }
    }
    let _ = crossterm::terminal::disable_raw_mode();
    let _ = KeyCode::Null;
    let _ = KeyEventKind::Press;
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("open") => cmd_open(),
        Some("refresh") => cmd_refresh(),
        Some("snapshot") => cmd_snapshot(),
        Some("job") => jobcmd::cmd_job(),
        Some("action") => jobcmd::cmd_action(),
        Some("final") => jobcmd::cmd_final(),
        Some("resubmit") => jobcmd::cmd_resubmit(),
        Some("cluster") => cluster::cmd_cluster(),
        Some("projects") => projects::cmd_projects(),
        Some("start") => cmd_start(),
        Some("stop") => cmd_stop(),
        Some("daemon") => cmd_daemon(),
        Some("keytest") => cmd_keytest(),
        _ => cmd_sidebar(),
    }
}

// Keep Path import used even if config paths change.
#[allow(dead_code)]
fn _unused(_p: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_key_parses_and_rejects_dotdot() {
        let parsed = parse_machines(
            r#"
[[machine]]
name = "Ok"
host = "ok"
user = "sam"
storage = ["$HOME", "/mnt/scratch"]

[[machine]]
name = "X"
host = "x"
user = "sam"
storage = ["/a/../b"]

[[machine]]
name = "Bare"
host = "bare"
user = "sam"
"#,
        )
        .unwrap();
        assert_eq!(parsed.machines.len(), 2);
        assert_eq!(parsed.machines[0].storage, ["$HOME", "/mnt/scratch"]);
        assert!(parsed.machines[1].storage.is_empty());
        assert_eq!(
            parsed.warnings,
            ["skipping machine 'X': invalid storage path '/a/../b'"]
        );
        for bad in [r#"storage = "/a""#, "storage = [1]", r#"storage = ["/a;rm"]"#, r#"storage = [""]"#] {
            let entry: toml::Value =
                toml::from_str(&format!("host = \"h\"\nuser = \"u\"\n{bad}")).unwrap();
            assert!(parse_machine_entry(&entry).is_err(), "{bad}");
        }
        for good in ["/scratch/$USER", "~/x", "$HOMEx"] {
            let entry: toml::Value = toml::from_str(&format!(
                "host = \"h\"\nuser = \"u\"\nstorage = [\"{good}\"]"
            ))
            .unwrap();
            assert_eq!(parse_machine_entry(&entry).unwrap().storage, [good], "{good}");
        }
    }

    fn conf_machine(extra: &str) -> Machine {
        let entry: toml::Value =
            toml::from_str(&format!("name = \"P\"\nhost = \"h\"\nscheduler_user = \"u\"\n{extra}"))
                .unwrap();
        parse_machine_entry(&entry).unwrap()
    }

    const CONF: &str = "slurm_conf = \"~/slurm-custom/slurm/custom_slurm.conf\"";
    const PRELUDE: &str = "export SLURM_CONF=\"$HOME/slurm-custom/slurm/custom_slurm.conf\"; ";

    #[test]
    fn slurm_conf_parses_and_validates() {
        let m = conf_machine(CONF);
        assert_eq!(
            m.slurm_conf.as_deref(),
            Some("~/slurm-custom/slurm/custom_slurm.conf")
        );
        assert_eq!(conf_machine("").slurm_conf, None);
        for bad in ["/a/../b", "x;y"] {
            let parsed = parse_machines(&format!(
                "[[machine]]\nname = \"X\"\nhost = \"x\"\nuser = \"sam\"\nslurm_conf = \"{bad}\"\n\
                 [[machine]]\nname = \"Ok\"\nhost = \"ok\"\nuser = \"sam\"\n"
            ))
            .unwrap();
            assert_eq!(parsed.machines.len(), 1);
            assert_eq!(
                parsed.warnings,
                [format!("skipping machine 'X': invalid slurm_conf '{bad}'")]
            );
        }
    }

    #[test]
    fn prelude_rewrites_tilde() {
        assert_eq!(remote::prelude(&conf_machine(CONF)), PRELUDE);
        assert_eq!(remote::prelude(&conf_machine("")), "");
    }

    fn all_scripts(m: &Machine) -> Vec<String> {
        vec![
            remote_command(m),
            jobcmd::build_job_script(m, "123", 50, true),
            jobcmd::action_command(m, "123", "hold").unwrap(),
            jobcmd::build_final_script(m, &["123".to_string()]),
            cluster::build_cluster_script(m),
        ]
    }

    #[test]
    fn scripts_start_with_prelude() {
        for s in all_scripts(&conf_machine(CONF)) {
            assert!(s.starts_with(PRELUDE), "{s}");
        }
    }

    #[test]
    fn scripts_unchanged_without_slurm_conf() {
        let m = conf_machine("");
        for s in all_scripts(&m) {
            assert!(!s.starts_with("export SLURM_CONF"), "{s}");
        }
        assert_eq!(remote_command(&m), format!("squeue -u u -h -o '{SQUEUE_FMT}'"));
        assert_eq!(jobcmd::action_command(&m, "123", "hold").as_deref(), Some("scontrol hold 123"));
        assert_eq!(
            jobcmd::build_final_script(&m, &["123".to_string()]),
            "echo '@@herdr:sc:123@@'\nscontrol show job -o 123 2>/dev/null\n\
             echo '@@herdr:sacct@@'\nsacct -n -X -P -j 123 -o JobID,State,ExitCode 2>/dev/null\n\
             echo '@@herdr:submit@@'\nsacct -n -X -P -j 123 -o JobID,SubmitLine 2>/dev/null\n"
        );
    }

    #[test]
    fn snapshot_includes_ssh_target() {
        let entry: toml::Value =
            toml::from_str("host = \"h\"\nuser = \"u\"\nssh_user = \"me\"").unwrap();
        let m = parse_machine_entry(&entry).unwrap();
        assert_eq!(machine_snapshot(&m, &Ok(vec![]), 0)["ssh_target"], "me@h");
    }

    #[test]
    fn mixed_valid_and_invalid_machines_preserve_valid_entries_and_name_warning() {
        let parsed = parse_machines(
            r#"
[[machine]]
name = "Broken"
host = "cluster;id"
user = "sam"

[[machine]]
name = "Polaris"
host = "polaris"
user = "sam"
"#,
        )
        .unwrap();

        assert_eq!(parsed.machines.len(), 1);
        assert_eq!(parsed.machines[0].name, "Polaris");
        assert_eq!(
            parsed.warnings,
            ["skipping machine 'Broken': invalid host 'cluster;id'"]
        );
    }

    #[test]
    fn legacy_machine_missing_user_skips_only_that_entry() {
        let parsed = parse_machines(
            r#"
[[machine]]
name = "Legacy"
host = "legacy"

[[machine]]
name = "Polaris"
host = "polaris"
user = "sam"
"#,
        )
        .unwrap();

        assert_eq!(parsed.machines.len(), 1);
        assert_eq!(parsed.machines[0].name, "Polaris");
        assert_eq!(
            parsed.warnings,
            ["skipping machine 'Legacy': invalid scheduler_user ''"]
        );
    }

    #[test]
    fn config_with_no_valid_machines_reports_no_valid_machines_error() {
        let error = parse_machines(
            r#"
[[machine]]
name = "Broken"
host = "cluster;id"
user = "sam"
"#,
        )
        .unwrap_err();

        assert!(matches!(error, ParseMachinesError::NoValidMachines(_)));
        assert_eq!(
            error.to_string(),
            "no valid machines; skipping machine 'Broken': invalid host 'cluster;id'"
        );
    }

    #[test]
    fn empty_config_reports_no_machine_entries_error() {
        let error = parse_machines("").unwrap_err();

        assert!(matches!(error, ParseMachinesError::NoValidMachines(_)));
        assert_eq!(error.to_string(), "no [[machine]] entries");
    }

    #[test]
    fn malformed_toml_is_distinguished_from_invalid_machine_entries() {
        let toml_error = parse_machines("this is not = = toml").unwrap_err();
        assert!(matches!(toml_error, ParseMachinesError::InvalidToml(_)));

        let semantic_error = parse_machines(
            r#"
[[machine]]
name = "Cluster"
host = "cluster"
user = "sam"
scheduler = "lsf"
"#,
        )
        .unwrap_err();
        assert!(matches!(
            semantic_error,
            ParseMachinesError::NoValidMachines(_)
        ));
        assert!(semantic_error
            .to_string()
            .contains("unsupported scheduler 'lsf'"));
    }

    #[test]
    fn legacy_machine_config_defaults_to_slurm_and_ssh_config_identity() {
        let machines = parse_machines(
            r#"
[[machine]]
name = "Polaris"
host = "polaris.alcf.anl.gov"
user = "sam"
"#,
        )
        .unwrap();

        let machines = machines.machines;
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].scheduler, Scheduler::Slurm);
        assert_eq!(machines[0].scheduler_user, "sam");
        assert_eq!(machines[0].ssh_target(), "polaris.alcf.anl.gov");
    }

    #[test]
    fn pbs_machine_config_separates_scheduler_and_ssh_users() {
        let machines = parse_machines(
            r#"
[[machine]]
name = "Aurora"
host = "aurora"
scheduler = "pbs"
scheduler_user = "queue-user"
ssh_user = "login-user"
"#,
        )
        .unwrap();

        let machines = machines.machines;
        assert_eq!(machines[0].scheduler, Scheduler::Pbs);
        assert_eq!(machines[0].scheduler_user, "queue-user");
        assert_eq!(machines[0].ssh_target(), "login-user@aurora");
    }

    #[test]
    fn pbs_machine_config_uses_configured_scheduler_executable() {
        let machines = parse_machines(
            r#"
[[machine]]
name = "Polaris"
host = "polaris"
scheduler = "pbs"
scheduler_user = "sam"
scheduler_command = "/opt/pbs/bin/qstat"
"#,
        )
        .unwrap();

        assert_eq!(
            remote_command(&machines.machines[0]),
            "/opt/pbs/bin/qstat -f -F json"
        );
    }

    #[test]
    fn config_rejects_unknown_scheduler() {
        let error = parse_machines(
            r#"
[[machine]]
name = "Cluster"
host = "cluster"
user = "sam"
scheduler = "lsf"
"#,
        )
        .unwrap_err();

        assert!(error.to_string().contains("unsupported scheduler 'lsf'"));
    }

    #[test]
    fn config_rejects_unsafe_scheduler_user() {
        let error = parse_machines(
            r#"
[[machine]]
name = "Cluster"
host = "cluster"
scheduler_user = "sam; id"
"#,
        )
        .unwrap_err();

        assert!(error.to_string().contains("invalid scheduler_user"));
    }

    #[test]
    fn config_rejects_ssh_option_and_command_injection() {
        for (field, value) in [
            ("host", "-oProxyCommand=id"),
            ("host", "cluster;id"),
            ("host", "user@cluster"),
            ("ssh_user", "-oProxyCommand=id"),
            ("ssh_user", "sam@evil"),
            ("ssh_user", "sam;id"),
        ] {
            let host = if field == "host" { value } else { "cluster" };
            let extra = if field == "ssh_user" {
                format!("ssh_user = \"{value}\"")
            } else {
                String::new()
            };
            let raw = format!(
                r#"
[[machine]]
name = "Cluster"
host = "{host}"
scheduler_user = "sam"
{extra}
"#
            );

            let error = parse_machines(&raw).unwrap_err().to_string();
            assert!(
                error.contains(&format!("invalid {field}")),
                "{field}={value}: {error}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn command_timeout_terminates_descendants_holding_capture_pipes() {
        let pid_path = env::temp_dir().join(format!(
            "herdr-slurm-descendant-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!("sleep 30 & echo $! > '{}'", pid_path.display());
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let started = Instant::now();
        let error = run_command_with_timeout(&mut command, Duration::from_millis(100)).unwrap_err();
        assert!(error.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(1));

        let descendant_pid: i32 = std::fs::read_to_string(&pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        std::fs::remove_file(pid_path).unwrap();
        let reap_deadline = Instant::now() + Duration::from_secs(1);
        while unsafe { libc::kill(descendant_pid, 0) } == 0 && Instant::now() < reap_deadline {
            std::thread::yield_now();
        }
        assert_eq!(unsafe { libc::kill(descendant_pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[cfg(unix)]
    #[test]
    fn command_capture_rejects_stdout_over_limit() {
        let mut command = Command::new("sh");
        command.args(["-c", "dd if=/dev/zero bs=1048576 count=9 2>/dev/null"]);

        let error = run_command_with_timeout(&mut command, Duration::from_secs(3)).unwrap_err();

        assert!(error.contains("stdout exceeded"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn command_capture_rejects_stderr_over_limit() {
        let mut command = Command::new("sh");
        command.args(["-c", "dd if=/dev/zero bs=1048576 count=2 1>&2 2>/dev/null"]);

        let error = run_command_with_timeout(&mut command, Duration::from_secs(3)).unwrap_err();

        assert!(error.contains("stderr exceeded"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn command_capture_drains_large_stdout_and_stderr_without_timing_out() {
        const OUTPUT_BYTES: usize = 1024 * 1024;
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "dd if=/dev/zero bs=1048576 count=1 2>/dev/null; dd if=/dev/zero bs=1048576 count=1 1>&2 2>/dev/null",
            ])
            .stderr(Stdio::piped());

        let output = run_command_with_timeout(&mut command, Duration::from_secs(3)).unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout.len(), OUTPUT_BYTES);
        assert_eq!(output.stderr.len(), OUTPUT_BYTES);
    }

    #[test]
    fn config_rejects_scheduler_command_shell_syntax() {
        for command in ["qstat;id", "qstat --version", "$(id)", "-qstat"] {
            let raw = format!(
                r#"
[[machine]]
name = "Cluster"
host = "cluster"
scheduler = "pbs"
scheduler_user = "sam"
scheduler_command = "{command}"
"#
            );

            let error = parse_machines(&raw).unwrap_err().to_string();
            assert!(error.contains("invalid scheduler_command"), "{command}");
        }
    }

    #[test]
    fn parses_pbs_json_and_filters_jobs_by_owner() {
        let jobs = parse_pbs_jobs(
            r#"{
  "timestamp": 1720000000,
  "Jobs": {
    "1234.aurora-pbs-0001.host": {
      "Job_Name": "train",
      "Job_Owner": "sam@uan01",
      "job_state": "R",
      "Account_Name": "project-a",
      "resources_used": {"walltime": "01:02:03"},
      "Resource_List": {"nodect": 2, "select": "2:ncpus=104"},
      "exec_host": "x1001/0*104+x1002/0*104"
    },
    "1235.aurora-pbs-0001.host": {
      "Job_Name": "waiting",
      "Job_Owner": "sam@uan01",
      "job_state": "Q",
      "project": "project-b",
      "Resource_List": {"select": "2:ncpus=104+1:ncpus=52"},
      "comment": "Not Running: Insufficient amount of resource"
    },
    "9999.aurora-pbs-0001.host": {
      "Job_Name": "someone-else",
      "Job_Owner": "other@uan01",
      "job_state": "R"
    }
  }
}"#,
            "sam",
        )
        .unwrap();

        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].id, "1234.aurora-pbs-0001.host");
        assert_eq!(jobs[0].state, "RUNNING");
        assert_eq!(jobs[0].elapsed, "01:02:03");
        assert_eq!(jobs[0].nodes, "2");
        assert_eq!(jobs[0].account, "project-a");
        assert_eq!(jobs[0].where_, "x1001/0*104+x1002/0*104");
        assert_eq!(jobs[1].state, "PENDING");
        assert_eq!(jobs[1].nodes, "3");
        assert_eq!(jobs[1].account, "project-b");
        assert_eq!(
            jobs[1].reason,
            "Not Running: Insufficient amount of resource"
        );
    }

    #[test]
    fn pbs_parser_falls_back_to_euser_and_pbs_logname() {
        let input = r#"{
          "Jobs": {
            "euser.server": {"euser":"sam", "Job_Name":"one", "job_state":"Q"},
            "logname.server": {"Variable_List":{"PBS_O_LOGNAME":"sam"}, "Job_Name":"two", "job_state":"Q"},
            "other.server": {"euser":"other", "Job_Name":"skip", "job_state":"Q"}
          }
        }"#;

        let jobs = parse_pbs_jobs(input, "sam").unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].id, "euser.server");
        assert_eq!(jobs[1].id, "logname.server");
    }

    #[test]
    fn normalizes_all_common_pbs_states() {
        let cases = [
            ("R", "RUNNING"),
            ("Q", "PENDING"),
            ("W", "PENDING"),
            ("H", "SUSPENDED"),
            ("S", "SUSPENDED"),
            ("U", "SUSPENDED"),
            ("E", "COMPLETING"),
            ("C", "COMPLETED"),
            ("F", "COMPLETED"),
            ("X", "COMPLETED"),
            ("T", "TRANSIT"),
            ("M", "MOVED"),
            ("B", "RUNNING"),
            ("?", "UNKNOWN(?)"),
        ];

        for (pbs, expected) in cases {
            assert_eq!(normalize_pbs_state(pbs), expected);
        }
    }

    #[test]
    fn pbs_parser_tolerates_malformed_jobs_but_rejects_malformed_output() {
        let mixed = r#"{
          "Jobs": {
            "good.server": {"Job_Owner":"sam@host", "Job_Name":"ok", "job_state":"R"},
            "missing-owner.server": {"Job_Name":"skip", "job_state":"Q"},
            "not-an-object.server": "skip"
          }
        }"#;
        let jobs = parse_pbs_jobs(mixed, "sam").unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "good.server");
        assert!(parse_pbs_jobs("not json", "sam").is_err());
        assert!(parse_pbs_jobs(r#"{"Jobs": []}"#, "sam").is_err());
    }

    #[test]
    fn pbs_parser_repairs_nonstandard_scalars_escapes_and_control_bytes() {
        let input = concat!(
            r#"{"Jobs":{"bad.server":{"Job_Owner":"other@host","score":nan,"limit":-inf,"path":"bad\q","unicode":"bad\uZZZZ"},"#,
            "\"good.server\":{\"Job_Owner\":\"sam@host\",\"Job_Name\":\"ok\\u0001 \\\"quoted\\\" name\",\"job_state\":\"R\"}}}"
        );

        let jobs = parse_pbs_jobs(input, "sam").unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "good.server");
        assert_eq!(jobs[0].name, "ok  \"quoted\" name");
    }

    #[test]
    fn pbs_parser_bounds_repair_input() {
        let oversized = " ".repeat(8 * 1024 * 1024 + 1);
        let error = match parse_pbs_jobs(&oversized, "sam") {
            Ok(_) => panic!("oversized input was accepted"),
            Err(error) => error,
        };
        assert!(error.contains("too large"));
    }

    #[test]
    fn scheduler_commands_use_machine_scheduler_and_user() {
        let slurm = Machine {
            name: "Polaris".into(),
            host: "polaris".into(),
            scheduler: Scheduler::Slurm,
            scheduler_user: "sam".into(),
            scheduler_command: "squeue".into(),
            ssh_user: None,
            session: String::new(),
            storage: Vec::new(),
            slurm_conf: None,
        };
        let pbs = Machine {
            scheduler: Scheduler::Pbs,
            scheduler_command: "qstat".into(),
            ..slurm.clone()
        };

        assert_eq!(
            remote_command(&slurm),
            format!("squeue -u sam -h -o '{SQUEUE_FMT}'")
        );
        assert_eq!(remote_command(&pbs), "qstat -f -F json");
    }

    #[test]
    fn config_parses_optional_session_and_defaults_to_empty() {
        let parsed = parse_machines(
            r#"
[[machine]]
name = "WithSession"
host = "polaris"
user = "sam"
session = "agents"

[[machine]]
name = "NoSession"
host = "polaris"
user = "sam"
"#,
        )
        .unwrap();

        assert_eq!(parsed.machines[0].session, "agents");
        assert_eq!(parsed.machines[1].session, "");
    }

    #[test]
    fn config_rejects_unsafe_session() {
        for session in ["agents; id", "$(id)", "agents agents", "agents|id"] {
            let raw = format!(
                r#"
[[machine]]
name = "Cluster"
host = "cluster"
user = "sam"
session = "{session}"
"#
            );

            let error = parse_machines(&raw).unwrap_err().to_string();
            assert!(
                error.contains("invalid session"),
                "session={session}: {error}"
            );
        }
    }

    #[test]
    fn remote_herdr_pins_configured_session() {
        let machine = Machine {
            name: "Polaris".into(),
            host: "polaris".into(),
            scheduler: Scheduler::Slurm,
            scheduler_user: "sam".into(),
            scheduler_command: "squeue".into(),
            ssh_user: None,
            session: "agents".into(),
            storage: Vec::new(),
            slurm_conf: None,
        };
        let default_machine = Machine {
            session: String::new(),
            ..machine.clone()
        };

        assert_eq!(
            remote_herdr(&machine, "workspace list"),
            "herdr --session \"agents\" workspace list"
        );
        assert_eq!(
            remote_herdr(&default_machine, "workspace list"),
            "herdr workspace list"
        );
    }

    #[test]
    fn ssh_argv_uses_batch_options_and_target() {
        let args = ssh_argv("sam@polaris", "herdr workspace list");

        assert_eq!(args[0], "ssh");
        assert!(args.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert_eq!(args[args.len() - 2], "sam@polaris");
        assert_eq!(args[args.len() - 1], "herdr workspace list");
    }

    #[test]
    fn slurm_parser_skips_malformed_lines_in_mixed_output() {
        let jobs = parse_slurm_jobs(
            "123|train|RUNNING|00:02|2|proj||node[01-02]\nmalformed\n124|wait|PENDING|0:00|1|proj|Priority|\n",
        );

        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].id, "123");
        assert_eq!(jobs[1].reason, "Priority");
    }

    #[test]
    fn snapshot_json_carries_jobs_and_errors() {
        let entry: toml::Value = toml::from_str("name='C'\nhost='h'\nscheduler_user='u'").unwrap();
        let m = parse_machine_entry(&entry).unwrap();
        let ok: QueryResult = Ok(parse_slurm_jobs("1|a|RUNNING|0:01|1|acc||n1\n"));
        let v = machine_snapshot(&m, &ok, 7);
        assert_eq!(v["jobs"][0]["state"], "RUNNING");
        assert_eq!(v["jobs"][0]["where"], "n1");
        assert!(v["error"].is_null());
        let bad = machine_snapshot(&m, &Err("down".into()), 7);
        assert_eq!(bad["error"], "down");
        assert_eq!(bad["jobs"].as_array().unwrap().len(), 0);
    }
}
