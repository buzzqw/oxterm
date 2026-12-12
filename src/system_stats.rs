use std::fs;
use std::io::{BufRead, BufReader};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::Instant;

fn mb(val: u64) -> String {
    let gb = 1024 * 1024 * 1024;
    let mb = 1024 * 1024;
    if val >= gb {
        format!("{:.1}G", val as f64 / gb as f64)
    } else {
        format!("{}M", val / mb)
    }
}

fn parse_kmg_swap(unit: &str, factor: u64) -> u64 {
    unit.split_whitespace()
        .next()
        .and_then(|value| value.parse::<f64>().ok())
        .map(|value| (value * factor as f64) as u64)
        .unwrap_or(0)
}

fn meminfo() -> (u64, u64) {
    let Ok(content) = fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    let mut total = 0u64;
    let mut avail = 0u64;
    for line in content.lines() {
        if let Some(v) = line.strip_prefix("MemTotal:") {
            total = parse_kmg_swap(v, 1024);
        } else if let Some(v) = line.strip_prefix("MemAvailable:") {
            avail = parse_kmg_swap(v, 1024);
        }
    }
    let used = total.saturating_sub(avail);
    (used, total)
}

fn stat_cpu() -> Option<(u64, u64)> {
    // Only the aggregate first line is used; read just it instead of the
    // whole `/proc/stat` (one line per CPU) every sample.
    let mut line = String::new();
    BufReader::new(fs::File::open("/proc/stat").ok()?)
        .read_line(&mut line)
        .ok()?;
    if line.is_empty() {
        return None;
    }
    let mut parts = line.split_whitespace();
    let _ = parts.next();
    let vals: Vec<u64> = parts.filter_map(|p| p.parse().ok()).collect();
    let total: u64 = vals.iter().sum();
    let idle: u64 = vals.get(3).copied().unwrap_or(0) + vals.get(4).copied().unwrap_or(0);
    Some((idle, total))
}

fn cpu_percent(prev: &mut Option<(u64, u64)>) -> f64 {
    match stat_cpu() {
        Some(cur) => {
            if let Some((p_idle, p_total)) = prev {
                let d_total = cur.1.saturating_sub(*p_total);
                let d_idle = cur.0.saturating_sub(*p_idle);
                if d_total > 0 {
                    let pct = d_total.saturating_sub(d_idle) as f64 / d_total as f64 * 100.0;
                    *prev = Some(cur);
                    return pct;
                }
            }
            *prev = Some(cur);
            0.0
        }
        None => 0.0,
    }
}

fn disk_usage(path: &str) -> (u64, u64) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, 0);
    };
    let Ok(stats) = nix::sys::statvfs::statvfs(path) else {
        return (0, 0);
    };
    let _ = meta;
    let block_size = stats.fragment_size();
    let total = stats.blocks() * block_size;
    let free = stats.blocks_free() * block_size;
    let avail = stats.blocks_available() * block_size;
    let used = total.saturating_sub(free.max(avail));
    (used, total)
}

static CPU_PREV: Mutex<Option<(u64, u64)>> = Mutex::new(None);

/// Latest values, written by the worker and read by the GTK thread without
/// touching `/proc` or calling `statvfs`.
#[derive(Default)]
struct Snapshot {
    system: String,
    own: String,
}

static SNAPSHOT: OnceLock<RwLock<Snapshot>> = OnceLock::new();

fn snapshot() -> &'static RwLock<Snapshot> {
    SNAPSHOT.get_or_init(|| {
        // One synchronous sample gives the first caller real values; every
        // later update happens on the worker.
        RwLock::new(Snapshot {
            system: collect_system(),
            own: collect_own(),
        })
    })
}

/// The worker is process-lifetime by design: it starts once, samples every
/// two seconds, and dies with the process. There is deliberately no stop
/// path, because every caller wants the snapshot kept fresh for as long as
/// any status bar is on screen; a stop flag with no caller would be dead
/// code. (If a future caller needs on-demand sampling, this is the place to
/// add the flag.)
fn start_worker(snapshot: &'static RwLock<Snapshot>) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("oxterm-stats".to_string())
            .spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let system = collect_system();
                let own = collect_own();
                if let Ok(mut guard) = snapshot.write() {
                    guard.system = system;
                    guard.own = own;
                }
            });
    });
}

pub fn collect(is_ssh: bool) -> String {
    if is_ssh {
        return ssh_placeholder();
    }
    let snapshot = snapshot();
    start_worker(snapshot);
    snapshot
        .read()
        .map(|value| value.system.clone())
        .unwrap_or_default()
}

pub fn collect_self() -> String {
    let snapshot = snapshot();
    start_worker(snapshot);
    snapshot
        .read()
        .map(|value| value.own.clone())
        .unwrap_or_default()
}

fn collect_system() -> String {
    let mut prev = CPU_PREV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cpu = cpu_percent(&mut prev);
    drop(prev);
    let (mem_used, mem_total) = meminfo();
    let (disk_used, disk_total) = disk_usage("/");
    let mem_pct = if mem_total > 0 {
        (mem_used as f64 / mem_total as f64 * 100.0) as i64
    } else {
        0
    };
    let disk_pct = if disk_total > 0 {
        (disk_used as f64 / disk_total as f64 * 100.0) as i64
    } else {
        0
    };
    format!(
        "  CPU {:5.1}%  RAM {}/{} ({}%)  Disk {}/{} ({}%)",
        cpu,
        mb(mem_used),
        mb(mem_total),
        mem_pct,
        mb(disk_used),
        mb(disk_total),
        disk_pct
    )
}

fn collect_own() -> String {
    let pid = std::process::id();
    let rss = proc_rss(pid);
    let cpu = process_cpu_percent(pid);
    format!("Oxterm  CPU {:5.1}%  RAM {}  ", cpu, mb(rss))
}

fn proc_rss(pid: u32) -> u64 {
    let Ok(content) = fs::read_to_string(format!("/proc/{}/statm", pid)) else {
        return 0;
    };
    let rss_pages = content
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = if page_size > 0 {
        page_size as u64
    } else {
        4096
    };
    rss_pages * page_size
}

fn process_cpu_percent(pid: u32) -> f64 {
    static PROCESS_CPU_PREV: std::sync::Mutex<Option<(u32, u64, Instant)>> =
        std::sync::Mutex::new(None);
    let Ok(content) = fs::read_to_string(format!("/proc/{}/stat", pid)) else {
        return 0.0;
    };
    // /proc/pid/stat: field 3 is state, fields 14 and 15 are utime/stime.
    let after_comm = content.split(')').nth(1).unwrap_or("");
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let utime: u64 = fields.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
    let stime: u64 = fields.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
    let ticks = utime + stime;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    if hz <= 0.0 {
        return 0.0;
    }
    let now = Instant::now();
    let mut previous = PROCESS_CPU_PREV.lock().unwrap();
    let result = previous
        .filter(|(previous_pid, _, _)| *previous_pid == pid)
        .and_then(|(_, previous_ticks, previous_at)| {
            let elapsed = previous_at.elapsed().as_secs_f64();
            if elapsed <= 0.0 {
                return None;
            }
            Some(ticks.saturating_sub(previous_ticks) as f64 / hz / elapsed * 100.0)
        })
        .unwrap_or(0.0);
    *previous = Some((pid, ticks, now));
    result
}

pub fn ssh_placeholder() -> String {
    "  [SSH] Remote session".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_memory_with_units() {
        assert_eq!(parse_kmg_swap(" 123456 kB", 1024), 123456 * 1024);
        assert_eq!(parse_kmg_swap("invalid", 1024), 0);
    }

    #[test]
    fn snapshot_reports_system_and_process_values() {
        let system = collect(false);
        assert!(
            system.contains("CPU") && system.contains("RAM") && system.contains("Disk"),
            "{system}"
        );
        let own = collect_self();
        assert!(own.contains("Oxterm") && own.contains("CPU"), "{own}");
        assert_eq!(collect(true), ssh_placeholder());
    }
}
