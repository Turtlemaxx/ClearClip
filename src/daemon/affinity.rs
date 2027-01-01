//! Hybrid-CPU topology detection, E-core pinning through CPU Sets, and EcoQoS.
//!
//! `EfficiencyClass`: "higher numerical values ... faster but less power-efficient", so the lowest
//! class is the E-cores. CPU Sets are a *soft* affinity: while Windows has the E-cores parked it runs
//! the work on P-cores anyway (93 % of wake-ups on an idle i7-12700). A hard process affinity mask is
//! therefore applied as well, and telemetry reports how often the capture loop really was on a P-core.
//! See docs/REFERENCES.md [1]-[4].

use std::{os::windows::io::AsRawHandle, process::Child, sync::OnceLock};
use windows::Win32::{
    Foundation::HANDLE,
    System::{SystemInformation::*, Threading::*},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuSet {
    pub id: u32,
    pub logical: u8,
    pub core: u8,
    pub group: u16,
    pub class: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Topology {
    pub hybrid: bool,
    /// CPU Set ids to pin to. Empty on uniform CPUs.
    pub ecore_ids: Vec<u32>,
    pub ecores: usize,
    pub pcores: usize,
    /// (group, logical processor) pairs that are *not* E-cores.
    pub pcore_cpus: Vec<(u16, u8)>,
    /// Affinity mask of the E-cores, or 0 if the CPU spans several processor groups.
    pub ecore_mask: usize,
}

fn core_count<'a>(sets: impl Iterator<Item = &'a CpuSet>) -> usize {
    let mut v: Vec<_> = sets.map(|s| (s.group, s.core)).collect();
    v.sort_unstable();
    v.dedup();
    v.len()
}

pub fn classify(sets: &[CpuSet]) -> Topology {
    let mut classes: Vec<u8> = sets.iter().map(|s| s.class).collect();
    classes.sort_unstable();
    classes.dedup();
    if classes.len() < 2 {
        return Topology { pcores: core_count(sets.iter()), ..Default::default() };
    }
    // Some laptop chips add a third tier of two very slow "LP E-cores". Real-time capture should not
    // be squeezed onto those alone, so widen to every class below the fastest one.
    let mut limit = classes[0];
    if classes.len() > 2 && sets.iter().filter(|s| s.class <= limit).count() < 4 {
        limit = classes[classes.len() - 2];
    }
    let is_e = |s: &&CpuSet| s.class <= limit;
    Topology {
        hybrid: true,
        ecore_ids: sets.iter().filter(is_e).map(|s| s.id).collect(),
        ecores: core_count(sets.iter().filter(is_e)),
        pcores: core_count(sets.iter().filter(|s| !is_e(s))),
        pcore_cpus: sets.iter().filter(|s| !is_e(s)).map(|s| (s.group, s.logical)).collect(),
        ecore_mask: if sets.iter().all(|s| s.group == 0 && s.logical < 64) {
            sets.iter().filter(is_e).fold(0, |m, s| m | 1 << s.logical)
        } else {
            0
        },
    }
}

fn query() -> Vec<CpuSet> {
    let mut out = Vec::new();
    unsafe {
        let mut len = 0;
        _ = GetSystemCpuSetInformation(None, 0, &mut len, Some(GetCurrentProcess()), None);
        if len == 0 {
            return out;
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        let base = buf.as_mut_ptr().cast::<u8>();
        if !GetSystemCpuSetInformation(Some(base.cast()), len, &mut len, Some(GetCurrentProcess()), None).as_bool() {
            return out;
        }
        let mut off = 0usize;
        while off + 8 <= len as usize {
            let info = &*base.add(off).cast::<SYSTEM_CPU_SET_INFORMATION>();
            // Entries are variable-sized; always step by the size the OS reports.
            if info.Size == 0 || off + info.Size as usize > len as usize {
                break;
            }
            if info.Type == CpuSetInformation {
                let c = info.Anonymous.CpuSet;
                out.push(CpuSet {
                    id: c.Id,
                    logical: c.LogicalProcessorIndex,
                    core: c.CoreIndex,
                    group: c.Group,
                    class: c.EfficiencyClass,
                });
            }
            off += info.Size as usize;
        }
    }
    out
}

pub fn topology() -> &'static Topology {
    static T: OnceLock<Topology> = OnceLock::new();
    T.get_or_init(|| classify(&query()))
}

pub fn describe(enabled: bool) -> String {
    let t = topology();
    match (enabled, t.hybrid) {
        (true, true) => format!("Pinned to {} E-Cores ({} P-Cores untouched)", t.ecores, t.pcores),
        (true, false) => format!("Uniform CPU ({} cores): EcoQoS active", t.pcores),
        (false, true) => format!("Not pinned ({} P-Cores + {} E-Cores)", t.pcores, t.ecores),
        (false, false) => format!("EcoQoS off ({} cores)", t.pcores),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Qos {
    /// Lowest power: housekeeping, IPC and saving.
    Eco,
    /// Never throttled: hotkey, capture and audio threads.
    High,
}

fn throttling(q: Option<Qos>) -> (u32, u32) {
    const SPEED: u32 = 1; // *_POWER_THROTTLING_EXECUTION_SPEED
    match q {
        Some(Qos::Eco) => (SPEED, SPEED),
        Some(Qos::High) => (SPEED, 0),
        None => (0, 0),
    }
}

static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_thread_qos(q: Qos) {
    let eco_off = q == Qos::Eco && !ENABLED.load(std::sync::atomic::Ordering::Relaxed);
    let (control, state) = throttling((!eco_off).then_some(q));
    let s = THREAD_POWER_THROTTLING_STATE { Version: 1, ControlMask: control, StateMask: state };
    unsafe {
        _ = SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&raw const s).cast(),
            size_of_val(&s) as u32,
        );
    }
}

/// Apply or remove the process-wide E-core restriction and EcoQoS.
///
/// Child processes inherit the affinity mask. That is right for FFmpeg; the window calls this with
/// `false` at startup to get every core back.
///
/// Threads that must stay responsive call `set_thread_qos(High)`, which overrides the process state.
pub fn apply_process(enable: bool) -> bool {
    ENABLED.store(enable, std::sync::atomic::Ordering::Relaxed);
    let t = topology();
    unsafe {
        let me = GetCurrentProcess();
        let pinned = if enable && t.hybrid {
            SetProcessDefaultCpuSets(me, Some(&t.ecore_ids)).as_bool()
        } else {
            SetProcessDefaultCpuSets(me, None).as_bool()
        };
        let (mut current, mut system) = (0, 0);
        if GetProcessAffinityMask(me, &mut current, &mut system).is_ok() && system != 0 {
            let want = if enable && t.ecore_mask & system != 0 { t.ecore_mask & system } else { system };
            if want != current {
                _ = SetProcessAffinityMask(me, want);
            }
        }
        let (control, state) = throttling(enable.then_some(Qos::Eco));
        let s = PROCESS_POWER_THROTTLING_STATE { Version: 1, ControlMask: control, StateMask: state };
        let eco = SetProcessInformation(me, ProcessPowerThrottling, (&raw const s).cast(), size_of_val(&s) as u32);
        pinned && eco.is_ok()
    }
}

/// Pin the calling thread explicitly (thread selection wins over the process default).
pub fn pin_current_thread(enable: bool) {
    let t = topology();
    if enable && t.hybrid {
        unsafe { _ = SetThreadSelectedCpuSets(GetCurrentThread(), &t.ecore_ids) };
    }
}

/// CPU Sets are not documented as inherited, so FFmpeg children are pinned explicitly.
pub fn pin_child(child: &Child) {
    let t = topology();
    if ENABLED.load(std::sync::atomic::Ordering::Relaxed) && t.hybrid {
        unsafe { _ = SetProcessDefaultCpuSets(HANDLE(child.as_raw_handle()), Some(&t.ecore_ids)) };
    }
}

pub fn on_pcore() -> bool {
    let t = topology();
    if !t.hybrid {
        return false;
    }
    let p = unsafe { GetCurrentProcessorNumberEx() };
    t.pcore_cpus.contains(&(p.Group, p.Number))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(id: u32, core: u8, class: u8) -> CpuSet {
        CpuSet { id, logical: id as u8, core, group: 0, class }
    }

    #[test]
    fn hybrid_picks_lowest_class_and_counts_physical_cores() {
        // 2 hyper-threaded P-cores + 4 E-cores.
        let sets = [set(0, 0, 1), set(1, 0, 1), set(2, 2, 1), set(3, 2, 1), set(4, 4, 0), set(5, 5, 0), set(6, 6, 0), set(7, 7, 0)];
        let t = classify(&sets);
        assert!(t.hybrid);
        assert_eq!(t.ecore_ids, [4, 5, 6, 7]);
        assert_eq!((t.ecores, t.pcores), (4, 2));
        assert_eq!(t.pcore_cpus.len(), 4);
        assert_eq!(t.ecore_mask, 0b1111_0000);
    }

    #[test]
    fn uniform_cpu_is_not_pinned() {
        let t = classify(&[set(0, 0, 0), set(1, 0, 0), set(2, 1, 0)]);
        assert!(!t.hybrid && t.ecore_ids.is_empty());
        assert_eq!(t.pcores, 2);
    }

    #[test]
    fn lp_ecores_alone_are_widened() {
        let sets = [set(0, 0, 2), set(1, 1, 2), set(2, 2, 1), set(3, 3, 1), set(4, 4, 1), set(5, 5, 1), set(6, 6, 0), set(7, 7, 0)];
        assert_eq!(classify(&sets).ecore_ids, [2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn live_query_finds_this_cpu() {
        assert!(!query().is_empty());
        println!("{}", describe(true));
    }
}
