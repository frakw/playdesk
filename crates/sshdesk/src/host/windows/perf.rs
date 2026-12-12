//! Process and GPU numbers: CPU time, memory, per-process GPU engine use and video memory
//! (the same PDH counters Task Manager shows), and the list of graphics adapters.
//!
//! `proc` sums a process and all its descendants, so apps that render in helper processes
//! (browser engines, web views) are measured as a whole.

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
use windows::Win32::System::Performance::*;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::core::{HSTRING, PCWSTR};

/// pid and all descendants
fn family(root: u32) -> Vec<(u32, String)> {
    let mut all = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return vec![(root, String::new())] };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let name = String::from_utf16_lossy(&e.szExeFile[..e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len())]);
                all.push((e.th32ProcessID, e.th32ParentProcessID, name));
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    let mut set: HashSet<u32> = HashSet::from([root]);
    loop {
        let before = set.len();
        for (pid, ppid, _) in &all {
            if set.contains(ppid) && *pid != *ppid {
                set.insert(*pid);
            }
        }
        if set.len() == before {
            break;
        }
    }
    all.into_iter().filter(|(p, _, _)| set.contains(p)).map(|(p, _, n)| (p, n)).collect()
}

fn ft(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

struct ProcNow {
    cpu_100ns: u64,
    working_set: u64,
    private: u64,
}

fn proc_now(pid: u32) -> Option<ProcNow> {
    unsafe {
        let h: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut c, mut e, mut k, mut u) = Default::default();
        let times = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let mut m = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
        let mem = GetProcessMemoryInfo(h, (&mut m as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), m.cb).is_ok();
        let _ = CloseHandle(h);
        (times && mem).then(|| ProcNow { cpu_100ns: ft(k) + ft(u), working_set: m.WorkingSetSize as u64, private: m.PrivateUsage as u64 })
    }
}

/// Values of a wildcard PDH counter, by instance name
fn counter_array(q: PDH_HQUERY, c: PDH_HCOUNTER) -> Vec<(String, f64)> {
    unsafe {
        let (mut size, mut count) = (0u32, 0u32);
        let _ = PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut count, None);
        if size == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        let item = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        if PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut count, Some(item)) != 0 {
            return Vec::new();
        }
        let _ = q;
        (0..count as usize)
            .map(|i| {
                let it = &*item.add(i);
                (it.szName.to_string().unwrap_or_default(), it.FmtValue.Anonymous.doubleValue)
            })
            .collect()
    }
}

fn add(q: PDH_HQUERY, path: &str) -> Option<PDH_HCOUNTER> {
    let mut c = PDH_HCOUNTER::default();
    let r = unsafe { PdhAddEnglishCounterW(q, &HSTRING::from(path), 0, &mut c) };
    (r == 0).then_some(c)
}

pub fn process(pid: u32, sample_ms: u64) -> Result<Value> {
    let fam = family(pid);
    let pids: HashSet<u32> = fam.iter().map(|(p, _)| *p).collect();
    let before: u64 = fam.iter().filter_map(|(p, _)| proc_now(*p)).map(|n| n.cpu_100ns).sum();
    let t = Instant::now();
    let mut q = PDH_HQUERY::default();
    let opened = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut q) } == 0;
    let (eng, ded, shr) = if opened {
        (add(q, r"\GPU Engine(*)\Utilization Percentage"), add(q, r"\GPU Process Memory(*)\Dedicated Usage"), add(q, r"\GPU Process Memory(*)\Shared Usage"))
    } else {
        (None, None, None)
    };
    if opened {
        unsafe { PdhCollectQueryData(q) };
    }
    std::thread::sleep(Duration::from_millis(sample_ms.clamp(100, 10_000)));
    if opened {
        unsafe { PdhCollectQueryData(q) };
    }
    let wall = t.elapsed().as_secs_f64();
    let now: Vec<ProcNow> = fam.iter().filter_map(|(p, _)| proc_now(*p)).collect();
    let after: u64 = now.iter().map(|n| n.cpu_100ns).sum();
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    let ours = |name: &str| name.strip_prefix("pid_").and_then(|r| r.split('_').next()).and_then(|p| p.parse::<u32>().ok()).is_some_and(|p| pids.contains(&p));
    let mut engines: BTreeMap<String, f64> = BTreeMap::new();
    let (mut dedicated, mut shared) = (0.0, 0.0);
    if opened {
        for (name, v) in eng.map(|c| counter_array(q, c)).unwrap_or_default() {
            if ours(&name) {
                let kind = name.rsplit("engtype_").next().unwrap_or("?").to_string();
                *engines.entry(kind).or_default() += v;
            }
        }
        dedicated = ded.map(|c| counter_array(q, c)).unwrap_or_default().into_iter().filter(|(n, _)| ours(n)).map(|(_, v)| v).sum();
        shared = shr.map(|c| counter_array(q, c)).unwrap_or_default().into_iter().filter(|(n, _)| ours(n)).map(|(_, v)| v).sum();
        unsafe { PdhCloseQuery(q) };
    }
    let mb = |b: f64| (b / 1048576.0 * 10.0).round() / 10.0;
    Ok(json!({
        "pid": pid,
        "processes": fam.iter().map(|(p, n)| json!({ "pid": p, "name": n })).collect::<Vec<_>>(),
        "cpu_percent": ((after.saturating_sub(before)) as f64 / 1e7 / wall / cores * 1000.0).round() / 10.0,
        "working_set_mb": mb(now.iter().map(|n| n.working_set as f64).sum()),
        "private_mb": mb(now.iter().map(|n| n.private as f64).sum()),
        "gpu_engines_percent": engines.into_iter().filter(|(_, v)| *v > 0.0).map(|(k, v)| (k, (v * 10.0).round() / 10.0)).collect::<BTreeMap<_, _>>(),
        "gpu_dedicated_mb": mb(dedicated),
        "gpu_shared_mb": mb(shared),
        "sample_ms": (wall * 1000.0) as u64,
    }))
}

pub fn adapters() -> Result<Value> {
    let f: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(|e| anyhow!("DXGI: {e}"))?;
    let mut out = Vec::new();
    let mut i = 0;
    while let Ok(a) = unsafe { f.EnumAdapters1(i) } {
        if let Ok(d) = unsafe { a.GetDesc1() } {
            let name = String::from_utf16_lossy(&d.Description[..d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len())]);
            out.push(json!({
                "name": name,
                "dedicated_mb": d.DedicatedVideoMemory / 1048576,
                "shared_mb": d.SharedSystemMemory / 1048576,
                "software": (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0,
                "vendor_id": format!("{:04x}", d.VendorId),
            }));
        }
        i += 1;
    }
    Ok(json!({ "adapters": out }))
}
