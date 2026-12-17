use super::*;
use std::collections::VecDeque;
use std::fmt::Write as _;

pub(super) fn stamp(at: SystemTime, local: bool) -> impl fmt::Display {
    let d = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let sec = d.as_secs();
    let mut clock = (sec / 3600 % 24, sec / 60 % 60, sec % 60, "Z");
    if local && let Ok(t) = sec.try_into() {
        let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
        // SAFETY: these reentrant functions initialize the caller's tm on success.
        #[cfg(unix)]
        let ok = unsafe { !libc::localtime_r(&t, tm.as_mut_ptr()).is_null() };
        #[cfg(windows)]
        let ok = unsafe { libc::localtime_s(tm.as_mut_ptr(), &t) == 0 };
        if ok {
            // SAFETY: conversion succeeded above.
            let tm = unsafe { tm.assume_init() };
            clock = (tm.tm_hour as u64, tm.tm_min as u64, tm.tm_sec as u64, "");
        }
    }
    let (h, m, s, z) = clock;
    fmt::from_fn(move |f| write!(f, "{h:02}:{m:02}:{s:02}{z}"))
}

pub(super) struct Task {
    key: u64,
    number: usize,
    call: usize,
    preview: Option<String>,
}

#[derive(Default)]
struct Tasks {
    next: usize,
    items: VecDeque<Task>,
}
impl Tasks {
    fn start(&mut self, key: u64, line: &mut Line) -> Task {
        self.next = self.next.wrapping_add(1).max(1);
        Task {
            key,
            number: self.next,
            call: line.id,
            preview: line.summary.preview.take(),
        }
    }
    fn get(&self, key: u64) -> Option<&Task> {
        self.items.iter().rev().find(|t| t.key == key)
    }
}

fn remember<T>(items: &mut VecDeque<T>, item: T, limit: usize) {
    if items.len() >= limit {
        items.pop_front();
    }
    items.push_back(item);
}

// Writer-owned caches. A termination response can arrive after the exit hook.
// Keep recent exits separate so a burst of short jobs cannot evict active jobs.
#[derive(Default)]
pub(super) struct Jobs {
    running: Tasks,
    recent: VecDeque<Task>,
    searches: Tasks,
    early: VecDeque<(u64, Line)>,
}
impl Jobs {
    pub(super) fn observe(
        &mut self,
        mut line: Line,
        write: &mut impl FnMut(&Line, Option<&Task>) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if let Some(key) = line.summary.number("search_id_ref") {
            if line.op == "start_search" && matches!(line.phase, Phase::Ok(_)) {
                let task = self.searches.start(key, &mut line);
                remember(&mut self.searches.items, task, 16);
            }
            return write(&line, self.searches.get(key));
        }
        let Some(key) = line.summary.number("job_id_ref") else {
            return write(&line, None);
        };
        if matches!(line.phase, Phase::Exit(_)) {
            if let Some(i) = self.running.items.iter().position(|t| t.key == key) {
                let task = self.running.items.remove(i).unwrap();
                line.id = task.call;
                write(&line, Some(&task))?;
                remember(&mut self.recent, task, 64);
            } else {
                remember(&mut self.early, (key, line), 64);
            }
            return Ok(());
        }
        if line.op != "start_process" || !matches!(line.phase, Phase::Ok(_)) {
            return write(
                &line,
                self.running
                    .get(key)
                    .or_else(|| self.recent.iter().rev().find(|t| t.key == key)),
            );
        }
        let early = self
            .early
            .iter()
            .position(|x| x.0 == key)
            .and_then(|i| self.early.remove(i));
        if line.summary.label != "running" {
            return write(&line, None);
        }
        let task = self.running.start(key, &mut line);
        write(&line, Some(&task))?;
        if let Some((_, mut end)) = early {
            end.id = task.call;
            end.at = end.at.max(line.at);
            write(&end, Some(&task))?;
            remember(&mut self.recent, task, 64);
        } else {
            remember(&mut self.running.items, task, 64);
        }
        Ok(())
    }
}

fn columns(op: &'static str) -> (&'static str, &'static str) {
    match op {
        "list_mcp_servers" => ("mcp", "servers"),
        "list_mcp_tools" => ("mcp", "tools"),
        "call_mcp_tool" => ("mcp", "call"),
        "list_directory" => ("dir", "list"),
        "make_directory" => ("dir", "create"),
        "file_info" => ("file", "info"),
        "read_file" => ("file", "read"),
        "read_file_chunk" => ("file", "chunk"),
        "read_multiple_files" => ("file", "read_many"),
        "write_file" => ("file", "write"),
        "edit_file" => ("file", "edit"),
        "move_file" => ("file", "move"),
        "search_files" => ("file", "search"),
        "start_process" => ("process", "start"),
        "process_exit" => ("process", "exit"),
        "read_process" => ("process", "read"),
        "list_processes" => ("process", "list"),
        "write_process_stdin" => ("process", "stdin"),
        "terminate_process" => ("process", "terminate"),
        "start_search" => ("search", "start"),
        "get_search_results" => ("search", "results"),
        "stop_search" => ("search", "stop"),
        "list_searches" => ("search", "list"),
        "get_startup" => ("startup", "get"),
        "set_startup" => ("startup", "set"),
        "device_info" => ("system", "info"),
        "update_agent" => ("agent", "update"),
        "get_agent_update" => ("agent", "progress"),
        "get_operation_status" => ("agent", "status"),
        _ => op
            .strip_prefix("browser_")
            .map_or(("other", op), |action| ("browser", action)),
    }
}

pub(super) fn render(
    row: &mut String,
    line: &Line,
    task: Option<&Task>,
    tty: bool,
    color: bool,
    level: Level,
) {
    let failed = matches!(line.phase, Phase::Error(_))
        || matches!(line.summary.label, "failed" | "timed_out")
        || line.summary.number("exit_code").is_some_and(|n| n != 0)
        || line.summary.number("failed") == Some(1);
    let detail = level != Level::Normal;
    let s = &line.summary;
    let (category, action) = columns(line.op);
    let background = line.op == "start_process" && s.label == "running";
    let dim = if color { "\x1b[2m" } else { "" };
    let reset = if color { "\x1b[0m" } else { "" };
    let tint = if !color {
        ""
    } else if failed {
        "\x1b[31m"
    } else {
        "\x1b[36m"
    };
    row.clear();
    let _ = write!(row, "{dim}{}{reset}  ", stamp(line.at, tty));
    match line.phase {
        Phase::Ok(d) | Phase::Error(d) | Phase::Exit(d) if !background => {
            let seconds = d.as_secs_f64();
            if seconds < 1.0 {
                let _ = write!(row, "{:8.2}ms", seconds * 1000.0);
            } else if seconds < 60.0 {
                let _ = write!(row, "{seconds:9.2}s");
            } else {
                let _ = write!(row, "{:6}m{:02}s", d.as_secs() / 60, d.as_secs() % 60);
            }
        }
        _ => row.push_str("         -"),
    }
    let _ = write!(row, "  {tint}{category:>7}{reset}  {action:<9}");
    if let Some(task) = task {
        let _ = write!(row, "  [{}]", task.number);
    }
    if let Some(v) = s
        .preview
        .as_deref()
        .or_else(|| task.and_then(|t| t.preview.as_deref()))
    {
        row.push_str(if task.is_some() { " " } else { "  " });
        row.push_str(v);
    }
    for &(key, n) in &s.fields[..s.len] {
        let count = match key {
            "entries" => Some(("entry", "entries")),
            "jobs" => Some(("process", "processes")),
            "searches" => Some(("search", "searches")),
            "matches" => Some(("match", "matches")),
            _ => None,
        };
        if let Some((one, many)) = count {
            let noun = if n == 1 { one } else { many };
            let _ = write!(row, "  ({n} {noun})");
        } else if key.ends_with("_ref")
            && !detail
            && task.is_none()
            && !matches!(line.op, "start_process" | "process_exit")
        {
            let _ = write!(row, "  @{:08x}", n as u32);
        } else if matches!(
            key,
            "step" | "truncated" | "output_truncated" | "cleanup_pending" | "failed"
        ) && n > 0
        {
            let _ = write!(row, "  {key}={n}");
        }
    }
    if failed && color {
        row.push_str(tint);
    }
    if !matches!(
        s.label,
        "" | "running" | "exited" | "completed" | "succeeded"
    ) {
        let _ = write!(row, "  ({})", s.label);
    }
    if let Some(n) = s
        .number("exit_code")
        .filter(|&n| n != 0 || matches!(line.phase, Phase::Exit(_)))
    {
        let _ = write!(row, "  (exit {n})");
    }
    if failed && color {
        row.push_str(reset);
    }
    if detail {
        let phase = match line.phase {
            Phase::Received => "request",
            Phase::Ok(_) => "response",
            Phase::Error(_) => "error",
            Phase::Exit(_) => "exit",
        };
        let _ = write!(row, "  #{:04} {phase}", line.id);
        if background && let Phase::Ok(d) = line.phase {
            let _ = write!(row, " rpc_ms={:.2}", d.as_secs_f64() * 1000.0);
        }
        for &(key, n) in &s.fields[..s.len] {
            match key {
                "entries" | "jobs" | "searches" | "matches" | "step" | "truncated"
                | "output_truncated" | "cleanup_pending" | "failed" => continue,
                "exit_code" if n != 0 || matches!(line.phase, Phase::Exit(_)) => continue,
                "job_id_ref" | "search_id_ref" => {
                    if let Some(k) = key.strip_suffix("_ref") {
                        let _ = write!(row, " {k}=@{:08x}", n as u32);
                    }
                }
                _ => {
                    let _ = write!(row, " {key}={n}");
                }
            }
        }
    }
    while row.ends_with(' ') {
        row.pop();
    }
    row.push('\n');
}
