//! The xrun log: each time the xrun count goes up, a line with the time, the
//! DSP load, how the engine runs and what happened just before (commands to
//! the engine, and what the user did, from `Command::Note`), so xruns can be
//! matched to their cause. Each engine start writes a header with what is
//! known about the system's real-time setup.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How far back "recent" activity goes.
const RECENT: Duration = Duration::from_secs(3);
const MAX_RECENT: usize = 24;
/// The log is started afresh (the old one kept as `.old`) past this size.
const MAX_SIZE: u64 = 2 * 1024 * 1024;

pub struct XrunLog {
    path: Option<PathBuf>,
    recent: VecDeque<(Instant, String, u32)>,
    last_count: Option<u32>,
    /// When to note the real-time threads (once the engine has settled).
    threads_at: Option<Instant>,
}

impl XrunLog {
    pub fn new() -> Self {
        Self {
            path: None,
            recent: VecDeque::new(),
            last_count: None,
            threads_at: None,
        }
    }

    /// Starts a session in the log at `path` (None: no log).
    pub fn start(&mut self, path: Option<PathBuf>, settings: &str) {
        self.path = path;
        self.last_count = None;
        self.recent.clear();
        self.threads_at = Some(Instant::now() + Duration::from_secs(3));
        let Some(path) = &self.path else { return };
        rotate(path);
        let mut s = String::new();
        let _ = writeln!(s, "\n=== {}  engine started: {settings}", now_text());
        let _ = writeln!(s, "    {}", system_text());
        self.write(&s);
    }

    /// Something that happened; repeats within a second are counted.
    pub fn note(&mut self, what: impl Into<String>) {
        let what = what.into();
        let now = Instant::now();
        match self.recent.back_mut() {
            Some((at, last, n))
                if *last == what && now.duration_since(*at) < Duration::from_secs(1) =>
            {
                *at = now;
                *n += 1;
            }
            _ => self.recent.push_back((now, what, 1)),
        }
        while self.recent.len() > MAX_RECENT
            || self
                .recent
                .front()
                .is_some_and(|(at, _, _)| now.duration_since(*at) > RECENT)
        {
            self.recent.pop_front();
        }
    }

    /// Called with the engine's xrun count and DSP load at every meter
    /// update. `context` says how the engine runs right now.
    pub fn check(&mut self, xruns: u32, dsp_load: f32, context: impl FnOnce() -> String) {
        if self.threads_at.is_some_and(|t| Instant::now() >= t) {
            self.threads_at = None;
            let line = format!("    {}  {}\n", now_text(), realtime_threads());
            self.write(&line);
        }
        let last = self.last_count.replace(xruns);
        let Some(last) = last else { return };
        if xruns <= last {
            // Unchanged, or set back to zero.
            return;
        }
        let now = Instant::now();
        let recent: Vec<String> = self
            .recent
            .iter()
            .filter(|(at, _, _)| now.duration_since(*at) <= RECENT)
            .map(|(at, what, n)| {
                let ago = now.duration_since(*at).as_secs_f32();
                if *n > 1 {
                    format!("-{ago:.1}s {what} (x{n})")
                } else {
                    format!("-{ago:.1}s {what}")
                }
            })
            .collect();
        let line = format!(
            "{}  xrun +{} (total {xruns})  DSP {dsp_load:.0}%  {}  recent: {}\n",
            now_text(),
            xruns - last,
            context(),
            if recent.is_empty() {
                "nothing".to_string()
            } else {
                recent.join(", ")
            }
        );
        log::warn!("{}", line.trim_end());
        self.write(&line);
    }

    fn write(&self, text: &str) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
        if let Ok(mut f) = file {
            let _ = f.write_all(text.as_bytes());
        }
    }
}

fn rotate(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_SIZE) {
        let mut old = path.as_os_str().to_owned();
        old.push(".old");
        let _ = std::fs::rename(path, old);
    }
}

/// Local time, "2026-12-05 14:03:22.123".
fn now_text() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as libc::time_t;
    // SAFETY: localtime_r only writes the struct it is given.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        now.subsec_millis()
    )
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// The kernel, its real-time options, the CPU governor and the limits
/// real-time audio needs.
fn system_text() -> String {
    let version = read("/proc/sys/kernel/version");
    let preempt = if version.contains("PREEMPT_RT") || !read("/sys/kernel/realtime").is_empty() {
        "PREEMPT_RT"
    } else if version.contains("PREEMPT_DYNAMIC") {
        "PREEMPT_DYNAMIC"
    } else if version.contains("PREEMPT") {
        "PREEMPT"
    } else {
        "no preempt"
    };
    let cmdline = read("/proc/cmdline");
    let flags: Vec<&str> = cmdline
        .split_whitespace()
        .filter(|w| {
            [
                "threadirqs",
                "preempt=",
                "isolcpus",
                "nohz",
                "mitigations",
                "intel_pstate",
                "amd_pstate",
                "processor.max_cstate",
                "intel_idle.max_cstate",
                "idle=",
            ]
            .iter()
            .any(|k| w.starts_with(k))
        })
        .collect();
    let governor = read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
    let limit = |r| {
        let mut l = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit only writes `l`.
        if unsafe { libc::getrlimit(r, &mut l) } != 0 {
            return "?".to_string();
        }
        if l.rlim_cur == libc::RLIM_INFINITY {
            "unlimited".to_string()
        } else {
            l.rlim_cur.to_string()
        }
    };
    format!(
        "kernel {} ({preempt}), cmdline: {}, CPU governor {}, rtprio limit {}, memlock limit {}, redraw {}",
        read("/proc/sys/kernel/osrelease"),
        if flags.is_empty() {
            "nothing audio-related".to_string()
        } else {
            flags.join(" ")
        },
        if governor.is_empty() { "?" } else { &governor },
        limit(libc::RLIMIT_RTPRIO),
        limit(libc::RLIMIT_MEMLOCK),
        if std::env::var_os("CARLITA_LAZY_REDRAW").is_some() {
            "on demand (CARLITA_LAZY_REDRAW)"
        } else {
            "every frame"
        },
    )
}

/// Carlita's threads that run with real-time scheduling (the audio
/// threads, when the audio system grants it), with their priorities.
fn realtime_threads() -> String {
    let mut rt = Vec::new();
    let mut all = 0;
    if let Ok(dir) = std::fs::read_dir("/proc/self/task") {
        for t in dir.flatten() {
            all += 1;
            let stat = read(&format!("{}/stat", t.path().display()));
            let comm = read(&format!("{}/comm", t.path().display()));
            // Fields after the name: state is field 3, rt_priority 40,
            // policy 41.
            let Some((_, rest)) = stat.rsplit_once(')') else {
                continue;
            };
            let f: Vec<&str> = rest.split_whitespace().collect();
            let (prio, policy) = (f.get(37), f.get(38));
            if let (Some(prio), Some(policy)) = (prio, policy) {
                let policy = match *policy {
                    "1" => "FIFO",
                    "2" => "RR",
                    _ => continue,
                };
                rt.push(format!("{comm} {policy} {prio}"));
            }
        }
    }
    if rt.is_empty() {
        format!("no real-time threads among Carlita's {all} (the audio may not run at real-time priority)")
    } else {
        format!(
            "real-time threads ({} of {all}): {}",
            rt.len(),
            rt.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_xruns_with_what_came_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x").join("xruns.log");
        let mut log = XrunLog::new();
        log.start(Some(path.clone()), "JACK test");
        log.check(0, 1.0, || "ctx".into());
        log.note("show editor Amp");
        log.note("parameter");
        log.note("parameter");
        log.check(0, 1.0, || "ctx".into());
        log.check(2, 55.0, || "one JACK client".into());
        log.check(0, 1.0, || "ctx".into());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("engine started: JACK test"), "{text}");
        assert!(text.contains("kernel"), "{text}");
        let lines: Vec<&str> = text.lines().filter(|l| l.contains("xrun +")).collect();
        assert_eq!(lines.len(), 1, "{text}");
        assert!(lines[0].contains("xrun +2 (total 2)"), "{text}");
        assert!(lines[0].contains("DSP 55%"), "{text}");
        assert!(lines[0].contains("show editor Amp"), "{text}");
        assert!(lines[0].contains("parameter (x2)"), "{text}");
        assert!(lines[0].contains("one JACK client"), "{text}");
    }
}
