const isRunning = (state) => state === "RUNNING" || state === "COMPLETING";

export function endedJobs(prevRunning, snapshot) {
  if (!snapshot || snapshot.error) return { running: prevRunning, ended: [] };
  const machines = {};
  for (const m of snapshot.machines || []) machines[m.name] = m;
  const running = {};
  const ended = [];
  if (prevRunning) {
    for (const key of Object.keys(prevRunning)) {
      const entry = prevRunning[key];
      const m = machines[entry.machine];
      if (!m || m.error) running[key] = entry;
    }
  }
  for (const m of snapshot.machines || []) {
    if (m.error) continue;
    for (const j of m.jobs || []) {
      if (isRunning(j.state)) running[`${m.name}/${j.id}`] = { machine: m.name, id: j.id, name: j.name };
    }
  }
  if (prevRunning) {
    for (const key of Object.keys(prevRunning)) {
      if (!(key in running)) ended.push(prevRunning[key]);
    }
  }
  return { running, ended };
}

const ERROR_STATES = ["FAILED", "OUT_OF_MEMORY", "TIMEOUT", "NODE_FAIL", "CANCELLED", "PREEMPTED", "BOOT_FAIL", "DEADLINE"];

export function notifyLevel(state) {
  const token = String(state || "").trim().split(/\s+/)[0].toUpperCase();
  if (token === "COMPLETED") return "success";
  if (ERROR_STATES.includes(token)) return "error";
  return "warning";
}

export function gpuUnderuse(allocGpus, gpus) {
  if (!(allocGpus > 0) || !gpus || gpus.length === 0) return null;
  const busy = gpus.filter((g) => g.util >= 10).length;
  return busy < allocGpus ? `${busy} of ${allocGpus} GPUs busy` : null;
}

export function storagePct(entry) {
  return Math.max(entry.pct, entry.quota?.pct ?? 0);
}

export function storageColorKey(pct) {
  if (pct >= 90) return "blocked";
  if (pct >= 80) return "ansi3";
  return "ansi2";
}

// With `projectsState` (the `projects` output) a path under a user quota uses the quota %.
export function storageAlerts(prevArmed, cluster, projectsState) {
  const armed = { ...(prevArmed || {}) };
  const alerts = [];
  for (const m of cluster?.machines || []) {
    if (m.error) continue;
    const mp = projectsState?.machines?.find((x) => x.name === m.name) ?? null;
    for (const s of m.storage || []) {
      const key = `${m.name}:${s.path}`;
      const pct = projectsState ? mergedStoragePct(s, mp).pct : storagePct(s);
      const isArmed = armed[key] !== false;
      if (isArmed && pct >= 90) {
        alerts.push({ machine: m.name, path: s.path, pct });
        armed[key] = false;
      } else if (!isArmed && pct < 85) {
        armed[key] = true;
      } else {
        armed[key] = isArmed;
      }
    }
  }
  return { armed, alerts };
}

export function quotaFor(machineProjects, path) {
  let best = null;
  let bestLen = -1;
  for (const q of machineProjects?.quotas || []) {
    if (typeof q.path !== "string" || q.pct == null) continue;
    const p = q.path.replace(/\/+$/, "");
    if ((path === p || path.startsWith(p + "/")) && p.length > bestLen) {
      best = q;
      bestLen = p.length;
    }
  }
  return best ? { pct: best.pct, quota: true } : null;
}

export function mergedStoragePct(entry, machineProjects) {
  return quotaFor(machineProjects, entry.path) || { pct: storagePct(entry), quota: false };
}

export function burnDays(h) {
  if (!h || h.used == null || h.awarded == null || h.used_30d == null) return null;
  if (!(h.awarded > h.used) || !(h.used_30d > 0)) return null;
  return Math.floor((h.awarded - h.used) / (h.used_30d / 30));
}

export function hoursPct(h) {
  if (!h || h.used == null || !h.awarded) return null;
  return Math.round((h.used / h.awarded) * 100);
}

// Bars of a project row: CPU then GPU, skipping a kind with neither used nor awarded.
// `label` is `CPU 120/1000 h` (`CPU 120 h` without an award); `burn` the days-left line or null.
export function projectBars(p) {
  const out = [];
  for (const [kind, h] of [["CPU", p.cpu], ["GPU", p.gpu]]) {
    if (!h || (h.used == null && !h.awarded)) continue;
    const label = h.awarded ? `${kind} ${h.used ?? "?"}/${h.awarded} h` : `${kind} ${h.used} h`;
    const days = burnDays(h);
    out.push({ kind, label, pct: hoursPct(h), burn: days == null ? null : `~${days} days left at the 30-day rate` });
  }
  return out;
}

export function mineLine(p) {
  return p.gpu?.mine == null ? null : `you: ${p.gpu.mine} GPU h (30 d)`;
}

// Header of the collapsed Projects section: how many are active and how many have CPU or GPU
// hours or project storage at or above 90 %, so hiding the section never hides a warning.
export function projectsSummary(mp) {
  if (mp?.error) return { text: "unavailable", warn: true };
  const projects = mp?.projects ?? [];
  if (projects.length === 0) return { text: "none active", warn: false };
  const hot = projects.filter((p) =>
    [hoursPct(p.cpu), hoursPct(p.gpu), p.storage?.pct ?? null].some((v) => v != null && v >= 90)).length;
  return { text: `${projects.length} active${hot ? ` · ${hot} at ≥90%` : ""}`, warn: hot > 0 };
}

// Storage bar label with the merged %, ` quota` when a user quota decided it.
export function mergedStorageLabel(path, merged) {
  return `${path} ${merged.pct}%${merged.quota ? " quota" : ""}`;
}

// New `projects` output over the last good one: a top-level error keeps `prev` whole, and a
// machine whose new entry has `error` keeps its previous entry, so a failed poll neither
// drops quota % from the strip nor re-arms quota alerts. An unparsed myquota/perunfsusage
// (or quotas gone empty) keeps the previous quotas, and the previous project storage for
// accounts whose storage went null while perunfsusage did not parse.
export function mergeProjects(prev, next) {
  if (!prev) return next ?? null;
  if (!next || next.error) return prev;
  const machines = (next.machines || []).map((m) => {
    const old = prev.machines?.find((p) => p.name === m.name && !p.error);
    if (m.error) return old || m;
    if (!old) return m;
    const raw = m.raw || {};
    const keepQuotas = raw.myquota || raw.perunfsusage || (!m.quotas?.length && old.quotas?.length);
    let projects = m.projects;
    if (raw.perunfsusage) {
      projects = (m.projects || []).map((p) => {
        if (p.storage?.pct != null) return p;
        const o = old.projects?.find((x) => x.account === p.account);
        return o?.storage ? { ...p, storage: o.storage } : p;
      });
    }
    return { ...m, projects, quotas: keepQuotas ? old.quotas : m.quotas };
  });
  return { ...next, machines };
}

// `raw` holds a tool's output only when it did not parse: a `could not read <tool>` entry
// per such tool, with its first 5 non-empty lines.
export function rawFallbacks(mp) {
  const out = [];
  for (const [tool, text] of Object.entries(mp?.raw ?? {})) {
    if (typeof text !== "string" || !text.trim()) continue;
    out.push({ title: `could not read ${tool}`, lines: text.split(/\r?\n/).filter((l) => l.trim()).slice(0, 5) });
  }
  return out;
}

export function projectAlerts(prevArmed, projectsState) {
  const armed = { ...(prevArmed || {}) };
  const alerts = [];
  for (const m of projectsState?.machines || []) {
    if (m.error) continue;
    for (const p of m.projects || []) {
      const kinds = [["CPU", hoursPct(p.cpu)], ["GPU", hoursPct(p.gpu)], ["storage", p.storage?.pct ?? null]];
      for (const [kind, pct] of kinds) {
        if (pct == null) continue;
        const key = `${m.name}:${p.account}:${kind}`;
        const isArmed = armed[key] !== false;
        if (isArmed && pct >= 90) {
          alerts.push({ machine: m.name, account: p.account, kind, pct });
          armed[key] = false;
        } else if (!isArmed && pct < 85) {
          armed[key] = true;
        } else {
          armed[key] = isArmed;
        }
      }
    }
  }
  return { armed, alerts };
}

export function projectNotice(alert) {
  if (alert.kind === "storage") {
    return { title: `${alert.machine}: ${alert.account} storage ${alert.pct}% of quota`, body: "Free space before jobs fail.", level: "warning" };
  }
  return {
    title: `${alert.machine}: ${alert.account} ${alert.kind} hours ${alert.pct}% used`,
    body: "Ask the PI for more hours or slow down.",
    level: "warning",
  };
}

const DAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const pad2 = (n) => (n < 10 ? "0" : "") + n;

export function formatStart(iso, now) {
  if (!iso) return "";
  const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})(?::(\d{2}))?$/.exec(String(iso).trim());
  if (!m) return "";
  const d = new Date(+m[1], +m[2] - 1, +m[3], +m[4], +m[5], +(m[6] || 0));
  if (isNaN(d.getTime())) return "";
  const hm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  const sameDay = d.getFullYear() === now.getFullYear() && d.getMonth() === now.getMonth() && d.getDate() === now.getDate();
  return sameDay ? hm : `${DAYS[d.getDay()]} ${hm}`;
}

export function shouldLead(lease, me, now, isWatcher) {
  if (!lease) return true;
  if (lease.copy === me) return true;
  if (now - lease.at > 60000) return true;
  return Boolean(isWatcher && !lease.watch);
}

// Adopt the shared maps when this copy is not leading yet, or when another copy held the
// lease in between (e.g. a stalled watcher whose lease a panel copy took): our own maps
// are stale then and would repeat that copy's notifications.
export function mustAdopt(leading, lease, me) {
  return !leading || lease?.copy !== me;
}

// `fin` is the job's entry from `herdr-slurm final`, or null when it could not be resolved.
export function jobNotice(entry, fin) {
  const state = fin?.state || "UNKNOWN";
  const n = {
    title: `${entry.machine}: job ${entry.id} ${state}`,
    body: `${entry.name} · exit ${fin?.exit_code ?? "?"}`,
    level: notifyLevel(state),
  };
  // Log paths are known while Slurm still keeps the job: clicking the toast opens them.
  if (fin?.stdout || fin?.stderr) {
    n.body += " · click for the log";
    n.action = { name: `slurm.log:${entry.machine}/${entry.id}` };
  }
  return n;
}

// What the mod keeps about an ended job for its log toast and for resubmitting.
// `target` is the ssh target of its machine.
export function endedRecord(entry, fin, target, at) {
  return {
    key: `${entry.machine}/${entry.id}`, machine: entry.machine, id: String(entry.id), name: entry.name,
    state: fin?.state || "UNKNOWN", target, at,
    stdout: fin?.stdout ?? null, stderr: fin?.stderr ?? null, workdir: fin?.workdir ?? null, command: fin?.command ?? null,
    submit: fin?.submit_line ?? null,
  };
}

// Newest first, one per key, at most `max`.
export function rememberEnded(list, records, max = 50) {
  const keys = new Set(records.map((r) => r.key));
  return [...records, ...(list || []).filter((r) => !keys.has(r.key))].slice(0, max);
}

const shQuote = (s) => `'${String(s).replaceAll("'", "'\\''")}'`;

// The sbatch line that submits a job again: the one Slurm recorded (SubmitLine, with its
// options and arguments), else its batch script alone. Null when neither is an sbatch job.
export function submitLine(rec) {
  if (/^sbatch\s+\S/.test(rec.submit ?? "")) return rec.submit.trim();
  return rec.command ? `sbatch ${shQuote(rec.command)}` : null;
}

// The newest ended job that can be submitted again (its folder and an sbatch line are known).
export function lastResubmittable(list) {
  return (list || []).find((r) => r.workdir && submitLine(r)) ?? null;
}

// A terminal tab showing the job's logs at their end (stdout, then stderr when it is another file).
export function logArgv(rec) {
  const files = [...new Set([rec.stdout, rec.stderr].filter(Boolean))];
  return ["ssh", "-t", rec.target, `less -R +G ${files.map(shQuote).join(" ")}`];
}

export function resubmitAsk(rec) {
  const exact = /^sbatch\s+\S/.test(rec.submit ?? "");
  return {
    title: `Resubmit ${rec.name || `job ${rec.id}`}?`,
    detail: `${rec.machine}, in ${rec.workdir}: ${submitLine(rec)}\nJob ${rec.id} ended ${rec.state}. The script runs as it is now`
      + (exact ? "." : "; Slurm kept no submit line, so options given to the original sbatch are not reused."),
    command: { name: `slurm.resubmit:${rec.key}` },
  };
}

export function storageNotice(alert) {
  return { title: `${alert.machine}: ${alert.path} ${alert.pct}% full`, body: "Free space before jobs fail.", level: "warning" };
}

/** @type {Record<string, number>} */
const LEVEL_RANK = { success: 0, warning: 1, error: 2 };

// One toast for many ended jobs on a machine: counts per state, most severe level.
// `items` are `{ state, level }`.
/** @param {string} machine @param {{ state: string, level: string }[]} items */
export function endedSummary(machine, items) {
  /** @type {Record<string, number>} */
  const counts = {};
  let level = "success";
  for (const it of items) {
    counts[it.state] = (counts[it.state] ?? 0) + 1;
    if (LEVEL_RANK[it.level] > LEVEL_RANK[level]) level = it.level;
  }
  return {
    title: `${machine}: ${items.length} jobs ended`,
    body: Object.entries(counts).map(([s, n]) => `${n} ${s}`).join(", "),
    level,
  };
}

const ADOPT_MS = 120000;

// A new leader continues the previous leader's maps only when they are recent;
// otherwise it reseeds (no notifications for jobs that ended while nobody watched).
export function adoptState(state, now) {
  if (state && typeof state.updated_at === "number" && now - state.updated_at < ADOPT_MS) {
    return { running: state.running ?? null, armed: state.armed || {}, projArmed: state.projArmed || {} };
  }
  return { running: null, armed: {}, projArmed: {} };
}

// Action bar of an expanded job, in display order.
export function jobButtons({ scheduler, state, allocGpus }) {
  const keys = ["cancel", "requeue", "hold", "release"];
  const slurmRunning = scheduler === "slurm" && state === "RUNNING";
  if (slurmRunning) keys.push("terminal");
  keys.push("agent");
  if (slurmRunning && allocGpus > 0) keys.push("gpu");
  return keys;
}

// Cancel and requeue ask first; hold and release run at once (null).
export function confirmText(verb, id) {
  if (verb === "cancel") return `Cancel job ${id}?`;
  if (verb === "requeue") return `Requeue job ${id}?`;
  return null;
}

export function factsLine(d, now) {
  const parts = [];
  if (d?.node_list) parts.push(d.node_list);
  const start = formatStart(d?.start_time, now);
  if (start) parts.push(`start ${start}`);
  const a = d?.alloc;
  if (a?.cpus) parts.push(`${a.cpus} cpus`);
  if (a?.mem) parts.push(a.mem);
  if (a?.gpus > 0) parts.push(`${a.gpus} GPU`);
  for (const s of d?.steps ?? []) parts.push(`${s.step} ${s.ave_cpu || "-"} / ${s.max_rss || "-"}`);
  return parts.join(" · ");
}

export function gpuChip(g) {
  return `${g.node}#${g.index} ${g.util}% ${Math.round(g.mem_used_mib / 1024)}/${Math.round(g.mem_total_mib / 1024)}G`;
}

export function partitionLabel(p) {
  return `${p.name}${p.gpu_type ? " " + p.gpu_type : ""} ${p.gpus_free}/${p.gpus_total} free`;
}

export function partitionColorKey(p) {
  return p.gpus_free > 0 ? "ansi2" : "muted";
}

export function storageLabel(s) {
  return `${s.path} ${storagePct(s)}%`;
}

// Expected start of a pending job from `cluster.pending`, or null when unknown. Only for
// PENDING jobs: a job that just started keeps its stale pending entry until the next cluster poll.
export function pendingStart(clusterMachine, id, state, now) {
  if (!/^PEND/i.test(state || "")) return null;
  const p = (clusterMachine?.pending ?? []).find((e) => String(e.id) === String(id));
  const when = p ? formatStart(p.start, now) : "";
  return when ? `starts ~${when}` : null;
}

const LOG_LINES = 50;

export function logTabs(d) {
  return d?.err_tail?.length ? ["out", "err"] : ["out"];
}

// Chronological (newest last), at most LOG_LINES; an unavailable err tab shows out.
export function logLines(d, tab) {
  const tail = tab === "err" && d?.err_tail?.length ? d.err_tail : d?.out_tail ?? [];
  return tail.slice(-LOG_LINES);
}

export function agentPrompt({ machine, ssh_target, id, state, name, stdout, stderr, out_tail, err_tail }) {
  const block = (tail) => (tail?.length ? tail.slice(-LOG_LINES).join("\n") : "(empty)");
  return [
    `Slurm job ${id} on ${machine} (ssh target: ${ssh_target})`,
    `Name: ${name || "-"}`,
    `State: ${state || "-"}`,
    `Stdout: ${stdout || "-"}`,
    `Stderr: ${stderr || "-"}`,
    "",
    `Last ${LOG_LINES} lines of stdout:`,
    "```",
    block(out_tail),
    "```",
    "",
    `Last ${LOG_LINES} lines of stderr${err_tail?.length ? "" : " (same file as stdout or empty)"}:`,
    "```",
    block(err_tail),
    "```",
    "",
    `Diagnose why this Slurm job failed or is misbehaving. Use ssh ${ssh_target} to read more of the logs.`,
  ].join("\n");
}
