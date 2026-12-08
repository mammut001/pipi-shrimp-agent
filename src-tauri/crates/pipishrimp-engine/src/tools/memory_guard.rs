//! Memory watchdog for commands run by `execute_command`.
//!
//! A command that builds an unbounded structure (an infinite iterator collected into a list, a
//! runaway loop appending to a buffer) can take the whole machine down within seconds. The guard
//! samples the command's process tree and the machine's real memory state and stops the command
//! when it is about to exhaust memory. There are no configured thresholds: every limit below is a
//! share of what the machine actually has, and what is free right now.

use std::collections::{HashMap, HashSet};
use std::process::Command;

/// Total and currently available physical memory, in bytes.
pub type MachineMemory = (u64, u64);

/// Total and available memory of this machine, in bytes. `None` when the platform is not
/// supported or the figures cannot be read; the guard then does not stop anything.
#[cfg(target_os = "macos")]
pub fn machine_memory() -> Option<MachineMemory> {
    let total = sysctl_value::<u64>("hw.memsize")?;
    // `kern.memorystatus_level` is the percentage of memory the kernel considers available.
    let level = sysctl_value::<u32>("kern.memorystatus_level")?;
    if level > 100 {
        return None;
    }
    let available = (total as u128 * level as u128 / 100) as u64;
    Some((total, available))
}

#[cfg(target_os = "macos")]
fn sysctl_value<T: Copy + Default>(name: &str) -> Option<T> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut value = T::default();
    let mut len = std::mem::size_of::<T>();
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut value as *mut T as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of::<T>()).then_some(value)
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
    let field = |key: &str| -> Option<u64> {
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|kb| kb.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    Some((field("MemTotal")?, field("MemAvailable")?))
}

/// One row of `ps -A -o pid=,ppid=,pgid=,rss=`; `rss` is in KiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PsRow {
    pid: u32,
    ppid: u32,
    pgid: u32,
    rss_kib: u64,
}

fn parse_ps(text: &str) -> Vec<PsRow> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(|f| f.parse::<u64>().ok());
            Some(PsRow {
                pid: fields.next()?? as u32,
                ppid: fields.next()?? as u32,
                pgid: fields.next()?? as u32,
                rss_kib: fields.next()??,
            })
        })
        .collect()
}

/// Sum of resident memory, in bytes, for every process in group `pgid` and every descendant of
/// `root_pid`. Each process is counted once. Returns 0 when `ps` cannot be run.
pub fn tree_rss(pgid: u32, root_pid: u32) -> u64 {
    let Ok(output) = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,rss="])
        .output()
    else {
        return 0;
    };
    if !output.status.success() {
        return 0;
    }
    tree_rss_from_rows(
        &parse_ps(&String::from_utf8_lossy(&output.stdout)),
        pgid,
        root_pid,
    )
}

fn tree_rss_from_rows(rows: &[PsRow], pgid: u32, root_pid: u32) -> u64 {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for row in rows {
        children.entry(row.ppid).or_default().push(row.pid);
    }

    let mut members: HashSet<u32> = HashSet::from([root_pid]);
    let mut queue = vec![root_pid];
    while let Some(pid) = queue.pop() {
        for &child in children.get(&pid).map(Vec::as_slice).unwrap_or(&[]) {
            if members.insert(child) {
                queue.push(child);
            }
        }
    }

    rows.iter()
        .filter(|row| members.contains(&row.pid) || (pgid > 0 && row.pgid == pgid))
        .map(|row| row.rss_kib * 1024)
        .sum()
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

/// Decides whether a command must be stopped now.
///
/// * `tree` / `prev_tree`: resident memory of the command's process tree, now and at the previous
///   sample, `dt_secs` apart.
/// * `total` / `available`: machine memory, in bytes.
///
/// Returns the plain-English reason when the command must be stopped, `None` otherwise.
pub fn verdict(
    tree: u64,
    prev_tree: u64,
    dt_secs: f64,
    total: u64,
    available: u64,
) -> Option<String> {
    if total == 0 {
        return None;
    }
    let tree_pct = |pct: u128| tree as u128 * 100 > total as u128 * pct;
    let growth = if dt_secs > 0.0 {
        (tree as f64 - prev_tree as f64) / dt_secs
    } else {
        0.0
    };

    // a) the command alone holds most of the machine.
    let too_big = tree_pct(75);
    // b) the machine is nearly out of memory and the command is a large part of the problem.
    let machine_nearly_full =
        (available as u128) * 10 < total as u128 && (tree as u128) * 5 >= total as u128;
    // c) the command is large and growing so fast that the rest of memory lasts under 5 seconds.
    let runs_out_soon =
        (tree as u128) * 10 >= total as u128 && growth > 0.0 && (available as f64) / growth < 5.0;

    if !(too_big || machine_nearly_full || runs_out_soon) {
        return None;
    }

    let growing = if growth > 0.0 {
        format!(" and growing {}/s", format_bytes(growth))
    } else {
        String::new()
    };
    Some(format!(
        "pipishrimp stopped this command: it was using {} of this machine's {}{} with {} left. \
         If it builds a huge structure or reads an infinite iterator, bound it (islice, a limit, a smaller input).",
        format_bytes(tree as f64),
        format_bytes(total as f64),
        growing,
        format_bytes(available as f64),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    #[test]
    fn rule_a_stops_a_command_holding_most_of_the_machine() {
        // 18 GB of 24 GB is 75%, so 19 GB is over the line even with plenty available.
        let reason = verdict(19 * GB, 19 * GB, 1.0, 24 * GB, 20 * GB).expect("rule a");
        assert!(reason.starts_with("pipishrimp stopped this command"));
        assert!(reason.contains("bound it"));
    }

    #[test]
    fn rule_a_does_not_fire_at_exactly_75_percent() {
        assert!(verdict(18 * GB, 18 * GB, 1.0, 24 * GB, 20 * GB).is_none());
    }

    #[test]
    fn rule_b_stops_a_large_command_when_the_machine_is_nearly_full() {
        // 5 GB of 24 GB is over 20%, and only 2 GB (under 10%) is left, with no growth.
        let reason = verdict(5 * GB, 5 * GB, 1.0, 24 * GB, 2 * GB).expect("rule b");
        assert!(reason.contains("left"));
    }

    #[test]
    fn rule_c_stops_a_fast_growing_command_that_runs_out_in_under_five_seconds() {
        // 4 GB -> 5 GB in one second is 1 GB/s; 4 GB left lasts 4 s.
        let reason = verdict(5 * GB, 4 * GB, 1.0, 24 * GB, 4 * GB).expect("rule c");
        assert_eq!(
            reason,
            "pipishrimp stopped this command: it was using 5.0 GB of this machine's 24.0 GB and \
             growing 1.0 GB/s with 4.0 GB left. If it builds a huge structure or reads an infinite \
             iterator, bound it (islice, a limit, a smaller input)."
        );
    }

    #[test]
    fn rule_c_allows_growth_that_leaves_more_than_five_seconds() {
        // Same growth, but 6 GB left lasts 6 s.
        assert!(verdict(5 * GB, 4 * GB, 1.0, 24 * GB, 6 * GB).is_none());
    }

    #[test]
    fn rule_c_needs_a_command_above_ten_percent_of_the_machine() {
        // 2 GB growing 1 GB/s with 1 GB left is a rate problem, but not yet a large command.
        assert!(verdict(2 * GB, GB, 1.0, 24 * GB, GB).is_none());
    }

    #[test]
    fn bystander_on_a_low_memory_machine_is_not_stopped() {
        // The machine is nearly out of memory, but this command holds only 5% of it.
        assert!(verdict(GB / 2, GB / 2, 1.0, 10 * GB, GB / 2).is_none());
    }

    #[test]
    fn normal_command_is_not_stopped() {
        assert!(verdict(10_000_000, 9_000_000, 0.5, 24 * GB, 12 * GB).is_none());
    }

    #[test]
    fn zero_total_never_stops_anything() {
        assert!(verdict(GB, 0, 1.0, 0, 0).is_none());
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
    fn ps_rows_are_parsed_and_summed_by_group_and_descendants() {
        let text = "  100   1  100   1000\n  101 100  100   2000\n  102 101  102   4000\n  200   1  200   8000\n  300 200  300   16000\n";
        let rows = parse_ps(text);
        assert_eq!(rows.len(), 5);
        // Group 100 (pids 100, 101 and 102 by group or descent) plus descendants of 200 (pid 300).
        // Pid 102 is in group 102 but a descendant of 100, so it is counted once.
        let total = tree_rss_from_rows(&rows, 100, 100);
        assert_eq!(total, (1000 + 2000 + 4000) * 1024);
        // Descendants of 200 only, with a group that matches nothing.
        let total = tree_rss_from_rows(&rows, 0, 200);
        assert_eq!(total, (8000 + 16000) * 1024);
    }

    #[test]
    fn tree_rss_of_the_current_process_group_is_positive() {
        #[cfg(unix)]
        let pgid = unsafe { libc::getpgid(0) } as u32;
        #[cfg(not(unix))]
        let pgid = 0;
        assert!(tree_rss(pgid, std::process::id()) > 0);
    }

    #[test]
    fn machine_memory_reports_total_above_available_when_supported() {
        let reading = machine_memory();
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            let (total, available) = reading.expect("macOS and Linux report their memory");
            assert!(total > 0);
            assert!(available <= total);
        } else {
            assert!(reading.is_none());
        }
    }
}
