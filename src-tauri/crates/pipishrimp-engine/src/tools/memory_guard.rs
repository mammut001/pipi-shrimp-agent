//! Memory watchdog for commands run by `execute_command`.
//!
//! A command that builds an unbounded structure (an infinite iterator collected into a list, a
//! runaway loop appending to a buffer) can take the whole machine down within seconds: on
//! 2026-12-08 an agent's reproduction script grew to 284 GB in two minutes on a 24 GB Mac. The
//! guard watches the command's processes and the machine's real memory state and stops the
//! command when it is the one exhausting memory. Nothing is configured: every limit is a share of
//! what this machine has and what it can still hand out right now.
//!
//! What is measured, so that a runaway cannot hide and a healthy job is not blamed:
//! * per process, private memory: on macOS the physical footprint (`proc_pid_rusage`), which
//!   includes pages the compressor squeezed; on Linux the proportional set size, so pages shared
//!   between forked workers count once;
//! * for the machine, memory the kernel can give out without squeezing anyone's private memory:
//!   on macOS free + purgeable + file-backed pages (`host_statistics64`), on Linux `MemAvailable`.
//!   A runaway's own pages never count as available.

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::time::{Duration, Instant};

/// Total and currently available physical memory, in bytes.
pub type MachineMemory = (u64, u64);

/// How long growth must last before the growth rule may stop anything: one big allocation that
/// then stays flat (a 2 GB fixture, a JVM pre-touching its heap) is not a runaway.
pub const GROWTH_WINDOW: Duration = Duration::from_secs(2);

#[cfg(target_os = "macos")]
#[allow(deprecated)]
pub fn machine_memory() -> Option<MachineMemory> {
    use std::sync::OnceLock;
    // `mach_host_self` hands out a send right on every call: take it once.
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    let total = sysctl_u64("hw.memsize")?;
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let rc = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            &mut stats as *mut libc::vm_statistics64 as libc::host_info64_t,
            &mut count,
        )
    };
    if rc != 0 {
        return None;
    }
    let page = unsafe { libc::vm_page_size } as u64;
    // `free_count` includes the speculative pages.
    let pages =
        stats.free_count as u64 + stats.purgeable_count as u64 + stats.external_page_count as u64;
    Some((total, (pages * page).min(total)))
}

#[cfg(target_os = "macos")]
fn sysctl_u64(name: &str) -> Option<u64> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut value: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut value as *mut u64 as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of::<u64>()).then_some(value)
}

#[cfg(target_os = "linux")]
pub fn machine_memory() -> Option<MachineMemory> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn machine_memory() -> Option<MachineMemory> {
    None
}

/// Reads `MemTotal` and `MemAvailable` (both in kB) from `/proc/meminfo` text.
#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> Option<MachineMemory> {
    Some((kb_field(text, "MemTotal")?, kb_field(text, "MemAvailable")?))
}

/// `Key:   123 kB` from a `/proc` text, in bytes.
#[cfg(any(target_os = "linux", test))]
fn kb_field(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb * 1024)
}

/// Private memory of one process, in bytes (see the module docs), or `None` when it is gone.
#[cfg(target_os = "macos")]
pub fn private_bytes(pid: u32) -> Option<u64> {
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V2,
            &mut info as *mut libc::rusage_info_v2 as *mut libc::rusage_info_t,
        )
    };
    (rc == 0).then_some(info.ri_phys_footprint)
}

#[cfg(target_os = "linux")]
pub fn private_bytes(pid: u32) -> Option<u64> {
    if let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        if let Some(pss) = kb_field(&text, "Pss") {
            return Some(pss);
        }
    }
    kb_field(
        &std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?,
        "VmRSS",
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn private_bytes(_pid: u32) -> Option<u64> {
    None
}

/// One row of `ps -A -o pid=,ppid=,pgid=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PsRow {
    pid: u32,
    ppid: u32,
    pgid: u32,
}

fn parse_ps(text: &str) -> Vec<PsRow> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(|f| f.parse::<u32>().ok());
            Some(PsRow {
                pid: fields.next()??,
                ppid: fields.next()??,
                pgid: fields.next()??,
            })
        })
        .collect()
}

fn ps_rows() -> Vec<PsRow> {
    Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_ps(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// The command's processes now: its process group, every process seen in it before that is
/// still alive (one that left the group with `setsid` stays a member), and their descendants.
fn members(rows: &[PsRow], pgid: u32, known: &HashSet<u32>) -> HashSet<u32> {
    let alive: HashSet<u32> = rows.iter().map(|r| r.pid).collect();
    let mut out: HashSet<u32> = rows
        .iter()
        .filter(|r| r.pgid == pgid)
        .map(|r| r.pid)
        .collect();
    out.extend(known.iter().filter(|p| alive.contains(p)));
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for r in rows {
        children.entry(r.ppid).or_default().push(r.pid);
    }
    let mut queue: Vec<u32> = out.iter().copied().collect();
    while let Some(pid) = queue.pop() {
        for &c in children.get(&pid).map(Vec::as_slice).unwrap_or(&[]) {
            if out.insert(c) {
                queue.push(c);
            }
        }
    }
    out
}

/// One reading: what the command held and what the machine could still hand out.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub at: Instant,
    pub held: u64,
    pub available: u64,
}

/// The start of the growth still going on: the oldest sample from which every later one held
/// more, if it lies at least [`GROWTH_WINDOW`] back. A flat or falling step resets it.
pub fn growth_start(history: &[Sample], now: &Sample) -> Option<Sample> {
    let mut start = *now;
    for s in history.iter().rev() {
        if s.held < start.held {
            start = *s;
        } else {
            break;
        }
    }
    (now.at.duration_since(start.at) >= GROWTH_WINDOW).then_some(start)
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const MIB: f64 = 1024.0 * 1024.0;

fn format_bytes(bytes: f64) -> String {
    if bytes >= GIB {
        format!("{:.1} GB", bytes / GIB)
    } else {
        format!("{:.1} MB", bytes / MIB)
    }
}

/// Whether the command must be stopped now, and why (shown to the model).
///
/// * `now`: what the command holds and what the machine can still hand out.
/// * `start`: the start of the growth that is still going on ([`growth_start`]), if any.
/// * `total`: the machine's physical memory.
///
/// Every rule needs the machine itself to be short, not only the command to be big:
/// a) the command holds over 75% of memory and under 25% is left;
/// b) under 10% is left, the command holds 20% or more and it is still growing (a stable job
///    next to someone else's runaway is a bystander);
/// c) the command holds 10% or more, has grown for [`GROWTH_WINDOW`] while available memory
///    fell, and at that rate what is left lasts under 5 seconds.
pub fn verdict(now: &Sample, start: Option<&Sample>, total: u64) -> Option<String> {
    if total == 0 {
        return None;
    }
    let (held, available, total) = (now.held as u128, now.available as u128, total as u128);
    let grew = start.map(|s| now.held.saturating_sub(s.held)).unwrap_or(0) as u128;
    let rate = start
        .map(|s| {
            let dt = now.at.duration_since(s.at).as_secs_f64();
            if dt > 0.0 {
                grew as f64 / dt
            } else {
                0.0
            }
        })
        .unwrap_or(0.0);

    let most_of_machine = held * 4 > total * 3 && available * 4 < total;
    let machine_full_and_growing =
        available * 10 < total && held * 5 >= total && grew * 50 >= total;
    let runs_out_soon = held * 10 >= total
        && start.is_some_and(|s| now.available < s.available)
        && rate > 0.0
        && (available as f64) / rate < 5.0;
    if !(most_of_machine || machine_full_and_growing || runs_out_soon) {
        return None;
    }
    let growing = if rate > 0.0 {
        format!(" and growing {}/s", format_bytes(rate))
    } else {
        String::new()
    };
    Some(format!(
        "pipishrimp stopped this command: it was using {} of this machine's {}{} with {} left. \
         If it builds a huge structure or reads an infinite iterator, bound it (islice, a limit, a smaller input).",
        format_bytes(held as f64),
        format_bytes(total as f64),
        growing,
        format_bytes(available as f64),
    ))
}

/// Watches one command's processes across samples.
pub struct Watch {
    pgid: u32,
    known: HashSet<u32>,
    history: Vec<Sample>,
    machine: fn() -> Option<MachineMemory>,
}

impl Watch {
    /// `pgid`: the command's process group (its leader's pid). `machine` reads the machine's
    /// memory; tests pass a small fake machine.
    pub fn new(pgid: u32, machine: fn() -> Option<MachineMemory>) -> Self {
        Self {
            pgid,
            known: HashSet::from([pgid]),
            history: Vec::new(),
            machine,
        }
    }

    /// One sample; the reason to stop the command, or `None`. Reads nothing (no `ps`) where the
    /// machine's memory cannot be read.
    pub fn sample(&mut self) -> Option<String> {
        let (total, available) = (self.machine)()?;
        let rows = ps_rows();
        let pids = members(&rows, self.pgid, &self.known);
        let held: u64 = pids.iter().filter_map(|&p| private_bytes(p)).sum();
        self.known = pids;
        let now = Sample {
            at: Instant::now(),
            held,
            available,
        };
        let start = growth_start(&self.history, &now);
        let reason = verdict(&now, start.as_ref(), total);
        // Keep a little more than the window.
        let keep = GROWTH_WINDOW * 3;
        self.history.retain(|s| now.at.duration_since(s.at) <= keep);
        self.history.push(now);
        reason
    }

    /// Whether any of the command's processes is still alive (its group, or a member that left
    /// it).
    pub fn alive(&self) -> bool {
        #[cfg(unix)]
        {
            let group = unsafe { libc::kill(-(self.pgid as libc::pid_t), 0) } == 0;
            group
                || self
                    .known
                    .iter()
                    .any(|&p| unsafe { libc::kill(p as libc::pid_t, 0) } == 0)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Kill every process of the command (its group and members that left it).
    pub fn kill_all(&self) {
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.pgid as libc::pid_t), libc::SIGKILL);
            for &p in &self.known {
                libc::kill(p as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn at(t0: Instant, ms: u64, held: u64, available: u64) -> Sample {
        Sample {
            at: t0 + Duration::from_millis(ms),
            held,
            available,
        }
    }

    #[test]
    fn rule_a_needs_most_of_memory_and_the_machine_short() {
        let t0 = Instant::now();
        let reason = verdict(&at(t0, 0, 19 * GB, 3 * GB), None, 24 * GB).expect("rule a");
        assert!(reason.starts_with("pipishrimp stopped this command"));
        assert!(reason.contains("bound it"));
        // Same size, but plenty is left (e.g. shared pages over-counted elsewhere): no.
        assert!(verdict(&at(t0, 0, 19 * GB, 10 * GB), None, 24 * GB).is_none());
        // Exactly 75%: no.
        assert!(verdict(&at(t0, 0, 18 * GB, 3 * GB), None, 24 * GB).is_none());
    }

    #[test]
    fn rule_b_needs_the_command_to_be_growing() {
        let t0 = Instant::now();
        let start = at(t0, 0, 5 * GB, 2 * GB);
        // 6 GB of 24 GB, 2 GB left, grew 1 GB: the cause.
        assert!(verdict(&at(t0, 2500, 6 * GB, 2 * GB), Some(&start), 24 * GB).is_some());
        // A stable 6 GB build while another process fills the machine: a bystander.
        assert!(verdict(&at(t0, 2500, 6 * GB, 2 * GB), None, 24 * GB).is_none());
    }

    #[test]
    fn rule_c_is_the_2026_12_08_runaway() {
        let t0 = Instant::now();
        // 2.4 GB/s for 2.5 s, available falling from 15 GB to 9 GB: 9 / 2.4 < 5 s.
        let start = at(t0, 0, 8 * GB, 15 * GB);
        let now = at(t0, 2500, 14 * GB, 9 * GB);
        let reason = verdict(&now, Some(&start), 24 * GB).expect("rule c");
        assert!(reason.contains("growing 2.4 GB/s"), "{reason}");
        // The same growth while available memory did not fall (it came from elsewhere): no.
        let flat_avail = at(t0, 2500, 14 * GB, 15 * GB);
        assert!(verdict(&flat_avail, Some(&start), 24 * GB).is_none());
        // Under 10% of the machine: no.
        let small = at(t0, 2500, 2 * GB, GB / 2);
        let small_start = at(t0, 0, GB, GB);
        assert!(verdict(&small, Some(&small_start), 24 * GB).is_none());
    }

    #[test]
    fn growth_must_be_sustained_for_the_window() {
        let t0 = Instant::now();
        // One jump inside half a second, then flat: no growth start.
        let history = vec![at(t0, 0, 0, 10 * GB), at(t0, 500, 3 * GB, 7 * GB)];
        assert!(growth_start(&history, &at(t0, 1000, 3 * GB, 7 * GB)).is_none());
        // Growing at every sample for 2 s: the start is the first sample.
        let history: Vec<Sample> = (0..5)
            .map(|i| at(t0, i * 500, i * GB, 20 * GB - i * GB))
            .collect();
        let start = growth_start(&history, &at(t0, 2500, 5 * GB, 15 * GB)).expect("sustained");
        assert_eq!(start.held, 0);
        // A flat step in the middle resets the start to after it.
        let mut history = history;
        history[3].held = history[2].held;
        assert!(growth_start(&history, &at(t0, 2500, 5 * GB, 15 * GB)).is_none());
    }

    #[test]
    fn a_normal_command_and_a_bystander_are_not_stopped() {
        let t0 = Instant::now();
        assert!(verdict(&at(t0, 0, 10_000_000, 12 * GB), None, 24 * GB).is_none());
        // Machine nearly out of memory, this command holds 5%.
        let start = at(t0, 0, GB / 4, GB / 2);
        assert!(verdict(&at(t0, 2500, GB / 2, GB / 2), Some(&start), 10 * GB).is_none());
        assert!(verdict(&at(t0, 0, GB, 0), None, 0).is_none());
    }

    #[test]
    fn meminfo_is_read_in_bytes() {
        let text = "MemTotal:       16384000 kB\nMemFree:  100 kB\nMemAvailable:    8192000 kB\n";
        assert_eq!(
            parse_meminfo(text),
            Some((16_384_000 * 1024, 8_192_000 * 1024))
        );
        assert_eq!(parse_meminfo("MemFree: 1 kB\n"), None);
    }

    #[test]
    fn members_follow_the_group_descendants_and_processes_that_left() {
        // 100 leads group 100; 101 is its child; 102 left the group (setsid) but descends from
        // 101; 300 was seen before and left; 400 is unrelated.
        let rows = parse_ps("100 1 100\n101 100 100\n102 101 102\n300 1 300\n400 1 400\n");
        assert_eq!(rows.len(), 5);
        let known = HashSet::from([100, 300, 999]);
        let m = members(&rows, 100, &known);
        assert_eq!(m, HashSet::from([100, 101, 102, 300]));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn this_process_and_the_machine_are_measured() {
        assert!(private_bytes(std::process::id()).unwrap_or(0) > 0);
        let (total, available) = machine_memory().expect("macOS and Linux report their memory");
        assert!(total > 0 && available <= total);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "prints this machine's readings"]
    fn print_readings() {
        let (total, available) = machine_memory().unwrap();
        eprintln!(
            "total {} available {} self {}",
            format_bytes(total as f64),
            format_bytes(available as f64),
            format_bytes(private_bytes(std::process::id()).unwrap() as f64)
        );
    }
}
