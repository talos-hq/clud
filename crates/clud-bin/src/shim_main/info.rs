//! On-demand host snapshot for the session-only bare info alias.
use crate::platform::host;
use std::path::Path;
use std::time::Duration;
use sysinfo::{Disks, System};

fn size(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0)
}

fn capacity(total: u64, free: u64, label: &str) -> String {
    format!(
        "{} total, {} allocated, {} {label}",
        size(total),
        size(total.saturating_sub(free)),
        size(free)
    )
}

fn probe(args: &[&str]) -> Option<String> {
    let output = crate::subprocess::capture_separate(
        args.iter().map(|s| s.to_string()).collect(),
        Duration::from_secs(3),
    )
    .ok()?;
    (output.exit == 0).then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn linux_commit(text: &str) -> Option<(u64, u64)> {
    let bytes = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    Some((bytes("Committed_AS:")?, bytes("CommitLimit:")?))
}

fn commit() -> Option<(u64, u64)> {
    if host::LINUX {
        return linux_commit(&std::fs::read_to_string("/proc/meminfo").ok()?);
    }
    if host::WINDOWS {
        let text = probe(&["powershell.exe", "-NoProfile", "-Command",
            "$m = Get-CimInstance Win32_PerfRawData_PerfOS_Memory; $m.CommittedBytes; $m.CommitLimit"])?;
        let mut values = text.split_whitespace();
        return Some((values.next()?.parse().ok()?, values.next()?.parse().ok()?));
    }
    None
}

fn nvidia(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let (name, mib) = line.rsplit_once(',')?;
            Some(format!(
                "{} ({} MiB VRAM)",
                name.trim(),
                mib.trim().parse::<u64>().ok()?
            ))
        })
        .collect()
}

fn graphics() -> Vec<String> {
    if let Some(text) = probe(&[
        "nvidia-smi",
        "--query-gpu=name,memory.total",
        "--format=csv,noheader,nounits",
    ]) {
        let cards = nvidia(&text);
        if !cards.is_empty() {
            return cards;
        }
    }
    if host::MACOS {
        let text = probe(&["system_profiler", "SPDisplaysDataType", "-json"]).unwrap_or_default();
        let data: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        return data["SPDisplaysDataType"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|card| {
                let model = card["sppci_model"].as_str()?;
                let memory = card["spdisplays_vram"]
                    .as_str()
                    .or_else(|| card["spdisplays_vram_shared"].as_str())
                    .unwrap_or("shared or unavailable");
                Some(format!("{model} (VRAM {memory})"))
            })
            .collect();
    }
    if host::WINDOWS {
        return probe(&["powershell.exe", "-NoProfile", "-Command",
            "Get-CimInstance Win32_VideoController | ForEach-Object { $_.Name + ' (VRAM bytes: ' + $_.AdapterRAM + ')' }"])
            .unwrap_or_default().lines().map(String::from).collect();
    }
    probe(&["lspci", "-D"])
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (address, description) = line.split_once(' ')?;
            let (kind, model) = description.split_once(": ")?;
            if !matches!(
                kind,
                "VGA compatible controller" | "3D controller" | "Display controller"
            ) {
                return None;
            }
            let memory = std::fs::read_to_string(format!(
                "/sys/bus/pci/devices/{address}/mem_info_vram_total"
            ))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .map(size)
            .unwrap_or_else(|| "unavailable".into());
            Some(format!("{model} (VRAM {memory})"))
        })
        .collect()
}

// POSIX df reports used and available separately, excluding reserved blocks
// from both. Parse from the right because device names can contain spaces.
fn root_capacity(df: &str) -> Option<String> {
    let mut fields = df.lines().last()?.split_whitespace().rev();
    if fields.next()? != "/" {
        return None;
    }
    fields.next()?; // capacity percentage
    let mut bytes = || fields.next()?.parse::<u64>().ok()?.checked_mul(1024);
    let free = bytes()?;
    let used = bytes()?;
    let total = bytes()?;
    let reserved = total.saturating_sub(used).saturating_sub(free);
    let mut output = format!(
        "{} total, {} allocated, {} free",
        size(total),
        size(used),
        size(free)
    );
    if reserved > 0 {
        output.push_str(&format!(", {} reserved", size(reserved)));
    }
    Some(output)
}

pub(super) fn run() -> i32 {
    let mut system = System::new();
    system.refresh_cpu_usage();
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    system.refresh_cpu_usage();
    system.refresh_memory();
    let model = system
        .cpus()
        .first()
        .map(|cpu| cpu.brand())
        .filter(|s| !s.is_empty())
        .unwrap_or("unavailable");
    println!(
        "CPU: {model} ({} logical CPUs), {:.1}% load",
        system.cpus().len(),
        system.global_cpu_usage()
    );
    println!(
        "Memory: {}",
        capacity(
            system.total_memory(),
            system.available_memory(),
            "available"
        )
    );
    println!(
        "Swap: {}",
        capacity(system.total_swap(), system.free_swap(), "free")
    );
    match commit() {
        Some((used, limit)) => println!(
            "Overcommitted: {} ({} committed, {} limit)",
            size(used.saturating_sub(limit)),
            size(used),
            size(limit)
        ),
        None => println!("Overcommitted: unavailable"),
    }
    let cards = graphics();
    if cards.is_empty() {
        println!("GPU: unavailable (VRAM unavailable)");
    }
    for card in cards {
        println!("GPU: {card}");
    }
    if host::UNIX {
        if let Some(summary) = probe(&["df", "-Pk", "/"]).and_then(|text| root_capacity(&text)) {
            println!("Disk /: {summary}");
            return 0;
        }
    }
    let root = if host::WINDOWS {
        format!(
            "{}\\",
            std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())
        )
    } else {
        "/".into()
    };
    let disks = Disks::new_with_refreshed_list();
    match disks
        .iter()
        .find(|disk| disk.mount_point() == Path::new(&root))
    {
        Some(disk) => println!(
            "Disk {root}: {}",
            capacity(disk.total_space(), disk.available_space(), "free")
        ),
        None => println!("Disk {root}: unavailable"),
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_reservations_are_neither_free_nor_allocated() {
        assert_eq!(
            root_capacity("my volume 4194304 2097152 1048576 67% /").as_deref(),
            Some("4.00 GiB total, 2.00 GiB allocated, 1.00 GiB free, 1.00 GiB reserved")
        );
        assert_eq!(root_capacity("invalid"), None);
    }

    #[test]
    fn commit_counters_are_kib_and_both_required() {
        assert_eq!(
            linux_commit("CommitLimit:  100 kB\nCommitted_AS: 123 kB"),
            Some((123 * 1024, 100 * 1024))
        );
        assert_eq!(linux_commit("CommitLimit: 100 kB"), None);
    }

    #[test]
    fn one_vram_reading_per_card() {
        assert_eq!(
            nvidia("RTX 3090, 24576\nother, 4096\n"),
            ["RTX 3090 (24576 MiB VRAM)", "other (4096 MiB VRAM)"]
        );
    }
}
