//! NVIDIA nvapi.h, NV_GPU_PERF_PSTATES20_INFO_VER3 uses the V2 layout.
//! All fields, including the bitfields and unions, have 4-byte alignment.
use super::{session_gpu_handle, unload_nvapi, with_nvapi_session};
use core::ffi::c_void;
use std::mem::size_of;

pub(super) const GRAPHICS: u32 = 0;
pub(super) const MEMORY: u32 = 4;
const P0: u32 = 0;
const VERSION: u32 = (3 << 16) | size_of::<Pstates>() as u32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Clock {
    domain: u32,
    kind: u32,
    flags: u32,
    pub delta: i32, // freqDelta_kHz.value, signed, independent of the clock type
    min: i32,
    max: i32,
    data: [u32; 5], // single/range union
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct State {
    id: u32,
    flags: u32,
    clocks: [Clock; 8],
    voltages: [[u32; 6]; 4],
}

#[repr(C)]
#[derive(Default)]
struct Pstates {
    version: u32,
    flags: u32,
    num_states: u32,
    num_clocks: u32,
    num_voltages: u32,
    states: [State; 16],
    num_ov: u32,
    ov: [[u32; 6]; 4],
}

const _: [(); 44] = [(); size_of::<Clock>()];
const _: [(); 456] = [(); size_of::<State>()];
const _: [(); 0x1CF8] = [(); size_of::<Pstates>()];

impl Pstates {
    fn single(domain: u32, delta: i32) -> Self {
        let mut buf = Self { version: VERSION, num_states: 1, num_clocks: 1, ..Self::default() };
        buf.states[0].id = P0;
        buf.states[0].clocks[0] = Clock { domain, delta, ..Clock::default() };
        buf
    }

    fn clocks(&self) -> Result<(Clock, Clock), String> {
        if self.version != VERSION
            || !(1..=16).contains(&self.num_states)
            || !(2..=8).contains(&self.num_clocks)
            || self.num_voltages > 4
            || self.num_ov > 4
        {
            return Err("Invalid NVAPI Pstates20 version or counts".into());
        }
        let mut states = self.states[..self.num_states as usize].iter().filter(|s| s.id == P0);
        let p0 = states.next().ok_or("Missing NVAPI P0 state")?;
        if states.next().is_some() {
            return Err("Ambiguous NVAPI P0 state".into());
        }
        let clock = |domain| -> Result<Clock, String> {
            let mut entries = p0.clocks[..self.num_clocks as usize].iter().filter(|c| c.domain == domain);
            let mut c = *entries.next().ok_or_else(|| format!("Missing P0 domain {domain}"))?;
            if entries.next().is_some()
                || c.kind > 1
                || c.min > 0
                || c.max < 0
                || !c.contains(c.delta)
                || (c.min == c.max && c.data == [0; 5])
            {
                return Err(format!("Invalid or ambiguous P0 domain {domain}"));
            }
            // Each level has an independent bIsEditable bit.
            c.flags &= self.flags & p0.flags & 1;
            Ok(c)
        };
        Ok((clock(GRAPHICS)?, clock(MEMORY)?))
    }
}

impl Clock {
    pub(super) fn contains(&self, delta: i32) -> bool {
        (self.min..=self.max).contains(&delta)
    }

    pub(super) fn editable(&self) -> bool {
        self.flags & 1 != 0 && self.min < self.max
    }

    #[cfg(test)]
    pub(super) fn fixture(domain: u32, delta: i32) -> Self {
        Self { domain, delta, min: -500_000, max: 900_000, flags: 1, ..Self::default() }
    }
}

type Gpu = *mut c_void;
type PstatesFn = unsafe extern "C" fn(Gpu, *mut Pstates) -> i32;
type PciFn = unsafe extern "C" fn(Gpu, *mut u32, *mut u32, *mut u32, *mut u32) -> i32;

pub(super) struct NvDriver {
    gpu: Gpu,
    get: PstatesFn,
    set: Option<PstatesFn>,
    pci: PciFn,
}

impl super::offsets::Driver for NvDriver {
    fn identity(&self) -> Result<[u32; 4], String> {
        let (mut device, mut subsystem, mut revision, mut ext) = (0, 0, 0, 0);
        let rc = unsafe { (self.pci)(self.gpu, &mut device, &mut subsystem, &mut revision, &mut ext) };
        if rc != 0 || device == 0 {
            return Err(format!("NvAPI_GPU_GetPCIIdentifiers failed ({rc})"));
        }
        Ok([device, subsystem, revision, ext])
    }

    fn read(&mut self) -> Result<(Clock, Clock), String> {
        let mut buf = Pstates { version: VERSION, ..Pstates::default() };
        let rc = unsafe { (self.get)(self.gpu, &mut buf) };
        if rc != 0 {
            return Err(format!("NvAPI_GPU_GetPstates20 failed ({rc})"));
        }
        buf.clocks()
    }

    fn set(&mut self, domain: u32, delta: i32) -> Result<(), String> {
        let set = self.set.ok_or("NvAPI_GPU_SetPstates20 unavailable")?;
        let rc = unsafe { set(self.gpu, &mut Pstates::single(domain, delta)) };
        if rc != 0 {
            return Err(format!("NvAPI_GPU_SetPstates20 domain {domain} failed ({rc})"));
        }
        Ok(())
    }
}

// Keep the module, function pointers and one physical handle pinned through verification
// and compensation. Never re-enumerate onto a different adapter mid-transaction.
pub(super) fn with_driver<T>(f: impl FnOnce(&mut NvDriver) -> Result<T, String>) -> Result<T, String> {
    if !crate::features::gpu_mux::read_status().is_dgpu_active() {
        return Err("Discrete NVIDIA GPU is currently turned off.".into());
    }
    let result = with_nvapi_session(|session| {
        let (gpu, count) = session_gpu_handle(session)?;
        if count != 1 {
            return Some(Err("Ambiguous NVIDIA GPU selection".into()));
        }
        // nvapi_interface.h lists GetPstates20 and GetPCIIdentifiers. The setter
        // is the existing private driver entry point and may be absent.
        let mut driver = unsafe {
            let get = (session.qi)(0x6FF8_1213);
            let pci = (session.qi)(0x2DDF_B66E);
            let set = (session.qi)(0x0F4D_AE6B);
            if get.is_null() || pci.is_null() {
                return Some(Err("NVAPI Pstates20 readback unavailable".into()));
            }
            NvDriver {
                gpu,
                get: std::mem::transmute::<*const c_void, PstatesFn>(get),
                pci: std::mem::transmute::<*const c_void, PciFn>(pci),
                set: if set.is_null() {
                    None
                } else {
                    Some(std::mem::transmute::<*const c_void, PstatesFn>(set))
                },
            }
        };
        Some(f(&mut driver))
    });
    unload_nvapi();
    result.unwrap_or_else(|| Err("No active NVIDIA GPU or NVAPI unavailable".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn pstate20_v2_abi_matches_hnsdk() {
        let buf = Pstates::single(MEMORY, 250_000);
        assert_eq!(buf.version, 0x0003_1CF8);
        assert_eq!((buf.num_states, buf.num_clocks), (1, 1));
        assert_eq!(offset_of!(Pstates, num_states), 8);
        assert_eq!(offset_of!(Pstates, num_clocks), 12);
        assert_eq!(offset_of!(Pstates, states), 20);
        let clock = offset_of!(Pstates, states) + offset_of!(State, clocks);
        assert_eq!(clock + offset_of!(Clock, domain), 28);
        assert_eq!(clock + offset_of!(Clock, delta), 40);
        assert_eq!(offset_of!(Pstates, num_ov), 7316);
        assert_eq!(buf.states[0].id, 0);
        assert_eq!(buf.states[0].clocks[0].domain, 4);
        assert_eq!(buf.states[0].clocks[0].delta, 250_000);
    }

    fn table() -> Pstates {
        let mut buf = Pstates {
            version: VERSION, flags: 1, num_states: 2, num_clocks: 3, ..Pstates::default()
        };
        buf.states[0].id = 8;
        let p0 = &mut buf.states[1];
        p0.flags = 1;
        p0.clocks[0] = Clock::fixture(MEMORY, 620_125);
        p0.clocks[1] = Clock::fixture(8, 0);
        p0.clocks[2] = Clock::fixture(GRAPHICS, -38_501);
        p0.clocks[2].kind = 1;
        buf
    }

    #[test]
    fn p0_lookup_uses_ids_and_signed_deltas_not_frequency_or_order() {
        let mut buf = table();
        let (core, mem) = buf.clocks().unwrap();
        assert_eq!((core.delta, mem.delta), (-38_501, 620_125));
        assert!(core.editable() && mem.editable());
        buf.states[1].flags = 0;
        assert!(!buf.clocks().unwrap().0.editable());
    }

    #[test]
    fn invalid_pstate_tables_fail_closed() {
        for corrupt in [
            (|p: &mut Pstates| p.version ^= 1) as fn(&mut Pstates),
            |p| p.num_states = 17,
            |p| p.num_clocks = 9,
            |p| p.num_voltages = 5,
            |p| p.num_ov = 5,
            |p| p.states[0].id = P0,
            |p| p.states[1].id = 2,
            |p| p.num_clocks = 2,
            |p| p.states[1].clocks[1].domain = MEMORY,
            |p| p.states[1].clocks[2] = Clock::default(),
            |p| p.states[1].clocks[2].kind = 2,
            |p| p.states[1].clocks[0].delta = i32::MAX,
        ] {
            let mut buf = table();
            corrupt(&mut buf);
            assert!(buf.clocks().is_err());
        }
    }
}
