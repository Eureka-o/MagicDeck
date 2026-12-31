use std::ptr::null_mut;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{BSTR, PCWSTR, VARIANT};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CoUninitialize,
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE, SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayCreateVector, SafeArrayDestroy, SafeArrayGetLBound,
    SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{VT_ARRAY, VT_UI1};
use windows::Win32::System::Wmi::{
    IEnumWbemClassObject, IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator,
    WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY,
};

const WMI_QUERY_TIMEOUT_MS: i32 = 5000;

struct ComGuard(bool);

impl ComGuard {
    fn init_mta() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            unsafe {
                let _ = CoInitializeSecurity(
                    None,
                    -1,
                    None,
                    None,
                    RPC_C_AUTHN_LEVEL_DEFAULT,
                    RPC_C_IMP_LEVEL_IMPERSONATE,
                    None,
                    EOAC_NONE,
                    None,
                );
            }
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            Err(format!("CoInitializeEx failed: {hr:?}"))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn connect(scope: &str) -> Result<IWbemServices, String> {
    let locator: IWbemLocator = unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }
        .map_err(|e| format!("WbemLocator failed: {e}"))?;
    let clean_scope = scope.strip_prefix(r"\\.\").unwrap_or(scope);
    let bstr_scope = BSTR::from(clean_scope);
    let services = unsafe {
        locator.ConnectServer(
            &bstr_scope,
            &BSTR::new(),
            &BSTR::new(),
            &BSTR::new(),
            0,
            &BSTR::new(),
            None,
        )
    }
    .map_err(|e| format!("WMI ConnectServer({clean_scope}) failed: {e}"))?;

    unsafe {
        CoSetProxyBlanket(
            &services,
            10, // RPC_C_AUTHN_WINNT
            0,  // RPC_C_AUTHZ_NONE
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
    }
    .map_err(|e| format!("CoSetProxyBlanket failed: {e}"))?;

    Ok(services)
}

struct OemWmiSession {
    services: IWbemServices,
    obj_bstr: BSTR,
    method_name: BSTR,
    in_sig: IWbemClassObject,
}

impl OemWmiSession {
    fn open() -> Result<Self, String> {
        let services = connect(r"root\wmi")?;
        let wql = BSTR::from("WQL");
        let query = BSTR::from("SELECT InstanceName FROM OemWMIMethod");
        let enumerator: IEnumWbemClassObject = unsafe {
            services.ExecQuery(
                &wql,
                &query,
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
        }
        .map_err(|e| format!("OemWMIMethod query failed: {e}"))?;

        let mut first_path: Option<String> = None;
        let mut preferred_path: Option<String> = None;
        loop {
            let mut objs = [None];
            let mut returned = 0u32;
            let hr = unsafe { enumerator.Next(5000, &mut objs, &mut returned) };
            if hr.is_err() {
                return Err(format!(
                    "OemWMIMethod enumeration failed (admin rights required): {hr:?}"
                ));
            }
            if returned == 0 {
                break;
            }
            if let Some(obj) = objs[0].take() {
                let relpath = read_string_prop(&obj, "__RELPATH").unwrap_or_default();
                let inst = read_string_prop(&obj, "InstanceName").unwrap_or_default();
                if first_path.is_none() && !relpath.is_empty() {
                    first_path = Some(relpath.clone());
                }
                if preferred_path.is_none() && inst.to_ascii_uppercase().ends_with("HWMI_0") {
                    preferred_path = Some(relpath);
                }
            }
        }

        let chosen_path = preferred_path
            .or(first_path)
            .ok_or_else(|| "OemWMIMethod instance not found".to_string())?;

        let class_name = BSTR::from("OemWMIMethod");
        let mut class_obj: Option<IWbemClassObject> = None;
        unsafe { services.GetObject(&class_name, Default::default(), None, Some(&mut class_obj), None) }
            .map_err(|e| format!("GetObject(OemWMIMethod) failed: {e}"))?;
        let class_obj = class_obj.ok_or_else(|| "OemWMIMethod class object was null".to_string())?;

        let method_name = BSTR::from("OemWMIfun");
        let method_wide: Vec<u16> = "OemWMIfun".encode_utf16().chain(std::iter::once(0)).collect();
        let mut in_sig: Option<IWbemClassObject> = None;
        unsafe { class_obj.GetMethod(PCWSTR(method_wide.as_ptr()), 0, &mut in_sig, null_mut()) }
            .map_err(|e| format!("GetMethod(OemWMIfun) failed: {e}"))?;
        let in_sig = in_sig.ok_or_else(|| "OemWMIfun input signature was null".to_string())?;

        Ok(Self {
            services,
            obj_bstr: BSTR::from(chosen_path),
            method_name,
            in_sig,
        })
    }

    fn exec(&self, req: &WmiReq, gate: &DispatchGate) -> WmiResult {
        let input_bytes = &req.input;
        let in_params = unsafe { self.in_sig.SpawnInstance(0) }
            .map_err(|e| format!("SpawnInstance failed: {e}"))?;

        if put_bytes_prop(&in_params, "u8Input", input_bytes).is_err() {
            // Newer Huawei MateBook BIOSes expose u64Input (uint64 passed as decimal BSTR in WMI)
            put_u64_prop(&in_params, "u64Input", legacy_input(input_bytes)?)?;
        }

        // A caller-side transaction mutex is released on timeout. Keep this
        // second, worker-owned lock until COM actually returns in that case.
        let _flight = req.flight_lock.map(|name| NamedMutex::acquire(name, 0)).transpose()?;
        gate.dispatch(|| self.exec_method(&in_params))
    }

    fn exec_method(&self, in_params: &IWbemClassObject) -> WmiResult {
        let mut out_params: Option<IWbemClassObject> = None;
        unsafe {
            self.services.ExecMethod(
                &self.obj_bstr,
                &self.method_name,
                Default::default(),
                None,
                in_params,
                Some(&mut out_params),
                None,
            )
        }
        .map_err(|e| format!("ExecMethod(OemWMIfun) failed: {e}"))?;

        let out_params = out_params.ok_or_else(|| "OemWMIfun returned no output".to_string())?;
        read_oem_output(&out_params)
    }
}

fn legacy_input(input: &[u8]) -> Result<u64, String> {
    // Commands are zero-padded to 64 bytes. Never truncate a multi-byte fan table.
    if input.iter().skip(8).any(|&b| b != 0) {
        return Err("OEM WMI u64Input cannot carry this command".into());
    }
    let mut buf = [0u8; 8];
    let n = input.len().min(8);
    buf[..n].copy_from_slice(&input[..n]);
    Ok(u64::from_le_bytes(buf))
}

use crate::native::named_mutex::Guard as NamedMutex;

const UNKNOWN_MARKER: &str = "[WMI_RESULT_UNKNOWN]";

/// Survives BiosError::Display and callers adding context to a String error.
pub fn is_result_unknown(error: &str) -> bool {
    error.contains(UNKNOWN_MARKER)
}

pub(crate) fn result_unknown(detail: impl std::fmt::Display) -> String {
    format!("{UNKNOWN_MARKER} OEM WMI result unknown: {detail}")
}

type WmiResult = Result<Vec<u8>, String>;
const OEM_TIMEOUT: Duration = Duration::from_secs(10);
const PENDING: u8 = 0;
const DISPATCHED: u8 = 1;
const CANCELLED: u8 = 2;

// The caller and the worker must agree which side won. A clock check alone
// leaves a race between recv_timeout and entry into the non-cancellable COM call.
struct DispatchGate {
    deadline: Instant,
    phase: AtomicU8,
}

impl DispatchGate {
    fn new(deadline: Instant) -> Self {
        Self { deadline, phase: AtomicU8::new(PENDING) }
    }

    fn check_pending(&self) -> Result<(), String> {
        if self.phase.load(Ordering::Acquire) != PENDING || Instant::now() >= self.deadline {
            return Err("OEM WMI request expired before dispatch".into());
        }
        Ok(())
    }

    fn dispatch(&self, exec: impl FnOnce() -> WmiResult) -> WmiResult {
        self.check_pending()?;
        self.phase
            .compare_exchange(PENDING, DISPATCHED, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "OEM WMI request cancelled before dispatch".to_string())?;
        // Preparation, including a stale-session reconnect, may have consumed
        // the entire budget even when the waiting thread has not run yet.
        if Instant::now() >= self.deadline {
            self.phase.store(CANCELLED, Ordering::Release);
            return Err("OEM WMI request expired before dispatch".into());
        }
        exec().map_err(result_unknown)
    }

    fn cancel(&self, reason: &str) -> String {
        match self.phase.compare_exchange(PENDING, CANCELLED, Ordering::AcqRel, Ordering::Acquire) {
            Err(DISPATCHED) => result_unknown(reason),
            _ => format!("{reason} before dispatch"),
        }
    }
}

struct WmiReq {
    input: Vec<u8>,
    flight_lock: Option<&'static str>,
    gate: Arc<DispatchGate>,
    reply: mpsc::Sender<WmiResult>,
}

fn execute_request<S>(
    session: &mut Option<S>,
    gate: &DispatchGate,
    mut open: impl FnMut() -> Result<S, String>,
    mut exec: impl FnMut(&S, &DispatchGate) -> WmiResult,
) -> WmiResult {
    let mut retried = false;
    loop {
        gate.check_pending()?;
        if session.is_none() {
            *session = Some(open()?);
        }
        gate.check_pending()?;
        let result = exec(session.as_ref().unwrap(), gate);
        if result.is_ok() {
            return result;
        }
        *session = None;
        // Only preparation can be retried. ExecMethod may have applied a write
        // even when the transport or the output decoder returned an error.
        if retried || gate.phase.load(Ordering::Acquire) != PENDING {
            return result;
        }
        retried = true;
    }
}

fn oem_wmi_sender() -> &'static mpsc::Sender<WmiReq> {
    static WORKER: OnceLock<mpsc::Sender<WmiReq>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<WmiReq>();
        let _ = std::thread::Builder::new()
            .name("md-oem-wmi".into())
            .spawn(move || {
                crate::native::win32::opt_out_thread_efficiency_mode(true);
                let com = ComGuard::init_mta();
                let mut session: Option<OemWmiSession> = None;
                while let Ok(req) = rx.recv() {
                    let res = match &com {
                        Ok(_) => execute_request(
                            &mut session,
                            &req.gate,
                            OemWmiSession::open,
                            |s, gate| s.exec(&req, gate),
                        ),
                        Err(e) => Err(e.clone()),
                    };
                    let _ = req.reply.send(res);
                }
            });
        tx
    })
}

pub fn invoke_oem_wmi_fun(input_bytes: &[u8]) -> Result<Vec<u8>, String> {
    invoke_oem_wmi_fun_with_lock(input_bytes, None)
}

pub(crate) fn invoke_oem_wmi_fun_with_lock(
    input_bytes: &[u8],
    flight_lock: Option<&'static str>,
) -> Result<Vec<u8>, String> {
    let gate = Arc::new(DispatchGate::new(Instant::now() + OEM_TIMEOUT));
    let (reply, rx) = mpsc::channel();
    let req = WmiReq {
        input: input_bytes.to_vec(),
        flight_lock,
        gate: Arc::clone(&gate),
        reply,
    };
    oem_wmi_sender()
        .send(req)
        .map_err(|_| "WMI worker channel closed".to_string())?;
    wait_for_reply(&gate, rx)
}

fn wait_for_reply(gate: &DispatchGate, rx: mpsc::Receiver<WmiResult>) -> WmiResult {
    match rx.recv_timeout(gate.deadline.saturating_duration_since(Instant::now())) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(gate.cancel("WMI call timed out (10s)")),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(gate.cancel("WMI worker dropped reply")),
    }
}

#[cfg(test)]
mod oem_tests {
    use super::*;

    #[test]
    fn expired_queue_entry_never_opens_a_session_or_executes() {
        let gate = DispatchGate::new(Instant::now());
        let (_tx, rx) = mpsc::channel();
        assert!(!is_result_unknown(&wait_for_reply(&gate, rx).unwrap_err()));
        let result = execute_request::<()>(
            &mut None,
            &gate,
            || panic!("opened expired request"),
            |_, _| panic!("executed expired request"),
        );
        assert!(result.is_err());
        let expired = DispatchGate::new(Instant::now());
        assert!(expired.dispatch(|| panic!("deadline ignored")).is_err());
    }

    #[test]
    fn cancellation_during_preparation_or_reconnect_prevents_dispatch() {
        let gate = DispatchGate::new(Instant::now() + OEM_TIMEOUT);
        let result = execute_request(&mut Some(()), &gate, || Ok(()), |_, gate| {
            assert!(!is_result_unknown(&gate.cancel("timeout")));
            gate.dispatch(|| panic!("cancelled write"))
        });
        assert!(result.is_err());

        let gate = DispatchGate::new(Instant::now() + OEM_TIMEOUT);
        let mut attempts = 0;
        let result = execute_request(
            &mut Some(()),
            &gate,
            || {
                gate.cancel("timeout");
                Ok(())
            },
            |_, _| {
                attempts += 1;
                Err("stale input signature".into())
            },
        );
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn only_pre_dispatch_failure_can_reconnect() {
        let gate = DispatchGate::new(Instant::now() + OEM_TIMEOUT);
        let mut session = Some(false);
        let mut calls = 0;
        let result = execute_request(&mut session, &gate, || Ok(true), |fresh, gate| {
            if !*fresh {
                return Err("stale input signature".into());
            }
            gate.dispatch(|| {
                calls += 1;
                Err("lost output after ExecMethod".into())
            })
        });
        assert!(is_result_unknown(&result.unwrap_err()));
        assert_eq!(calls, 1);
        assert!(session.is_none());
    }

    #[test]
    fn missing_reply_after_dispatch_is_unknown_and_never_replayed() {
        let gate = DispatchGate::new(Instant::now() + OEM_TIMEOUT);
        let mut calls = 0;
        let err = execute_request(
            &mut Some(()),
            &gate,
            || panic!("reconnected after dispatch"),
            |_, gate| gate.dispatch(|| {
                calls += 1;
                assert!(is_result_unknown(&gate.cancel("timeout")));
                let (tx, rx) = mpsc::channel();
                drop(tx);
                assert!(is_result_unknown(&wait_for_reply(gate, rx).unwrap_err()));
                Err("COM failure".into())
            }),
        ).unwrap_err();
        assert_eq!(calls, 1);
        assert!(is_result_unknown(&format!("other context: {err}")));
        assert!(!is_result_unknown("WMI call timed out before dispatch"));
    }

    #[test]
    fn expired_wait_with_an_outstanding_reply_preserves_unknown_status() {
        let mut gate = DispatchGate::new(Instant::now() + OEM_TIMEOUT);
        gate.dispatch(|| Ok(vec![0])).unwrap();
        gate.deadline = Instant::now();
        let (late_reply, rx) = mpsc::channel();
        let error = wait_for_reply(&gate, rx).unwrap_err();
        assert!(is_result_unknown(&error));
        assert!(late_reply.send(Ok(vec![0])).is_err());
    }

    #[test]
    fn legacy_input_only_accepts_lossless_commands() {
        let mut input = [0; 64];
        input[..3].copy_from_slice(&[0x02, 0x08, 0x01]);
        assert_eq!(legacy_input(&input), Ok(0x010802));
        input[..3].copy_from_slice(&[0x04, 0x11, 0x01]);
        input[12] = 100;
        assert!(legacy_input(&input).is_err());
    }

    #[test]
    fn named_mutex_excludes_another_owner_until_drop() {
        let name = format!(r"Local\MagicDeck_test_mutex_{}", std::process::id());
        let contender = || std::thread::scope(|scope| {
            scope.spawn(|| NamedMutex::acquire(&name, 0).map(drop)).join().unwrap()
        });
        let guard = NamedMutex::acquire(&name, 0).unwrap();
        assert!(contender().is_err());
        drop(guard);
        assert!(contender().is_ok());
    }
}

struct EventHandleGuard(isize);

impl Drop for EventHandleGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(
                    windows::Win32::Foundation::HANDLE(self.0 as *mut _),
                );
            }
        }
    }
}

pub struct OemWmiWatcher {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop_event: std::sync::Arc<EventHandleGuard>,
    done: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl OemWmiWatcher {
    pub fn request_stop(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if self.stop_event.0 != 0 {
            unsafe {
                let _ = windows::Win32::System::Threading::SetEvent(
                    windows::Win32::Foundation::HANDLE(self.stop_event.0 as *mut _),
                );
            }
        }
    }

    pub fn stop_and_wait(&self, timeout: std::time::Duration) {
        self.request_stop();
        let (lock, cv) = &*self.done;
        let guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !*guard {
            let _ = cv.wait_timeout_while(guard, timeout, |finished| !*finished);
        }
    }
}

/// Watches `root\wmi` `SELECT * FROM OemWMIEvent` and invokes `on_event(force_code)` until stopped.
pub fn watch_oem_wmi_events<F>(on_event: F) -> OemWmiWatcher
where
    F: Fn(u32) + Send + 'static,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    let stop = Arc::new(AtomicBool::new(false));
    let raw_event = unsafe { CreateEventW(None, true, false, None) }
        .map(|h| h.0 as isize)
        .unwrap_or(0);
    let stop_event = Arc::new(EventHandleGuard(raw_event));
    let done = Arc::new((Mutex::new(false), Condvar::new()));

    let stop_t = Arc::clone(&stop);
    let event_t = Arc::clone(&stop_event);
    let done_t = Arc::clone(&done);

    let spawned = std::thread::Builder::new()
        .name("md-oem-wmi".into())
        .spawn(move || {
            struct DoneGuard(Arc<(Mutex<bool>, Condvar)>);
            impl Drop for DoneGuard {
                fn drop(&mut self) {
                    let (lock, cv) = &*self.0;
                    if let Ok(mut g) = lock.lock() {
                        *g = true;
                    }
                    cv.notify_all();
                }
            }
            let _done_guard = DoneGuard(done_t);
            crate::native::win32::opt_out_thread_efficiency_mode(true);
            let _com = match ComGuard::init_mta() {
                Ok(c) => c,
                Err(e) => {
                    crate::maintenance::logger::info(&format!("OemWMIEvent COM init failed: {e}"));
                    return;
                }
            };
            let services = match connect(r"root\wmi") {
                Ok(s) => s,
                Err(e) => {
                    crate::maintenance::logger::info(&format!("OemWMIEvent connect failed: {e}"));
                    return;
                }
            };
            let wql = BSTR::from("WQL");
            let query = BSTR::from("SELECT * FROM OemWMIEvent");
            let enumerator = match unsafe {
                services.ExecNotificationQuery(
                    &wql,
                    &query,
                    WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                    None,
                )
            } {
                Ok(e) => e,
                Err(e) => {
                    crate::maintenance::logger::info(&format!(
                        "OemWMIEvent ExecNotificationQuery failed: {e}"
                    ));
                    return;
                }
            };
            crate::maintenance::logger::info("OemWMIEvent listener started");

            while !stop_t.load(Ordering::Acquire) {
                let mut objs = [None];
                let mut returned = 0u32;
                let hr = unsafe { enumerator.Next(5000, &mut objs, &mut returned) };
                if stop_t.load(Ordering::Acquire) {
                    break;
                }
                if hr.is_err() {
                    if event_t.0 != 0 {
                        let _ = unsafe {
                            WaitForSingleObject(HANDLE(event_t.0 as *mut _), 2000)
                        };
                    } else {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                    }
                    continue;
                }
                if returned == 0 {
                    continue;
                }
                if let Some(obj) = objs[0].take() {
                    if let Some(code) = read_u32_prop(&obj, "Force") {
                        crate::maintenance::logger::info(&format!(
                            "OemWMIEvent Force=0x{code:X} (low16=0x{:X})",
                            code & 0xFFFF
                        ));
                        on_event(code & 0xFFFF);
                    }
                }
            }
            crate::maintenance::logger::info("OemWMIEvent listener stopped");
        });

    if spawned.is_err() {
        let (lock, cv) = &*done;
        if let Ok(mut g) = lock.lock() {
            *g = true;
        }
        cv.notify_all();
    }

    OemWmiWatcher {
        stop,
        stop_event,
        done,
    }
}

/// Executes a read-only WQL query and returns the string value of `prop` from the first row.
pub fn query_first_string(scope: &str, wql: &str, prop: &str) -> Result<String, String> {
    let _com = ComGuard::init_mta()?;
    let services = connect(scope)?;
    let lang = BSTR::from("WQL");
    let query = BSTR::from(wql);
    let enumerator: IEnumWbemClassObject = unsafe {
        services.ExecQuery(
            &lang,
            &query,
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        )
    }
    .map_err(|e| format!("WMI ExecQuery failed: {e}"))?;

    let mut objs: [Option<IWbemClassObject>; 1] = [None];
    let mut returned = 0u32;
    let hr = unsafe { enumerator.Next(WMI_QUERY_TIMEOUT_MS, &mut objs, &mut returned) };
    if hr.is_err() || returned == 0 {
        return Err("WMI query returned no rows".into());
    }
    let Some(obj) = objs[0].take() else {
        return Err("WMI row object was empty".into());
    };
    let prop_w: Vec<u16> = prop.encode_utf16().chain(Some(0)).collect();
    let mut val = VARIANT::default();
    unsafe { obj.Get(PCWSTR(prop_w.as_ptr()), 0, &mut val, None, None) }
        .map_err(|e| format!("WMI Get({prop}) failed: {e}"))?;
    let s = val.to_string();
    if s.is_empty() {
        Err(format!("WMI property {prop} was empty"))
    } else {
        Ok(s)
    }
}

pub fn query_battery_watts() -> Option<f64> {
    let _com = ComGuard::init_mta().ok()?;
    let services = connect(r"root\wmi").ok()?;
    let wql = BSTR::from("WQL");
    let query = BSTR::from("SELECT ChargeRate, DischargeRate, Charging, Discharging FROM BatteryStatus");
    let enumerator = unsafe {
        services.ExecQuery(&wql, &query, WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY, None)
    }
    .ok()?;

    let mut objs = [None];
    let mut returned = 0u32;
    let hr = unsafe { enumerator.Next(2000, &mut objs, &mut returned) };
    if hr.is_err() || returned == 0 {
        return None;
    }
    let obj = objs[0].take()?;
    let charging = read_bool_prop(&obj, "Charging").unwrap_or(false);
    let discharging = read_bool_prop(&obj, "Discharging").unwrap_or(false);
    let charge_rate = read_u32_prop(&obj, "ChargeRate").unwrap_or(0) as f64;
    let discharge_rate = read_u32_prop(&obj, "DischargeRate").unwrap_or(0) as f64;
    if charging && charge_rate > 0.0 && charge_rate < 300_000.0 {
        Some(charge_rate / 1000.0)
    } else if discharging && discharge_rate > 0.0 && discharge_rate < 300_000.0 {
        Some(-discharge_rate / 1000.0)
    } else {
        Some(0.0)
    }
}

#[repr(C)]
struct RawSafeArrayVariant {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    parray: *mut SAFEARRAY,
}

fn read_string_prop(obj: &IWbemClassObject, name: &str) -> Option<String> {
    let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut var = VARIANT::new();
    let hr = unsafe { obj.Get(PCWSTR(wname.as_ptr()), 0, &mut var, None, None) };
    if hr.is_err() {
        return None;
    }
    BSTR::try_from(&var).ok().map(|b| b.to_string())
}

fn read_u32_prop(obj: &IWbemClassObject, name: &str) -> Option<u32> {
    let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut var = VARIANT::new();
    let hr = unsafe { obj.Get(PCWSTR(wname.as_ptr()), 0, &mut var, None, None) };
    if hr.is_err() {
        return None;
    }
    u32::try_from(&var)
        .ok()
        .or_else(|| u16::try_from(&var).ok().map(u32::from))
        .or_else(|| i32::try_from(&var).ok().map(|v| v as u32))
        .or_else(|| i16::try_from(&var).ok().map(|v| v as u32))
        .or_else(|| {
            BSTR::try_from(&var)
                .ok()
                .and_then(|b| b.to_string().trim().parse::<u32>().ok())
        })
}

fn read_bool_prop(obj: &IWbemClassObject, name: &str) -> Option<bool> {
    let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut var = VARIANT::new();
    let hr = unsafe { obj.Get(PCWSTR(wname.as_ptr()), 0, &mut var, None, None) };
    if hr.is_err() {
        return None;
    }
    bool::try_from(&var).ok()
}

fn put_u64_prop(obj: &IWbemClassObject, name: &str, value: u64) -> Result<(), String> {
    let var = VARIANT::from(BSTR::from(value.to_string()));
    let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let hr = unsafe { obj.Put(PCWSTR(wname.as_ptr()), 0, &var, 0) };
    if hr.is_err() {
        return Err(format!("WMI Put({name}) failed: {hr:?}"));
    }
    Ok(())
}

fn put_bytes_prop(obj: &IWbemClassObject, name: &str, bytes: &[u8]) -> Result<(), String> {
    let sa = unsafe { SafeArrayCreateVector(VT_UI1, 0, bytes.len() as u32) };
    if sa.is_null() {
        return Err("SafeArrayCreateVector failed".into());
    }
    let mut raw_ptr: *mut std::ffi::c_void = null_mut();
    let hr = unsafe { SafeArrayAccessData(sa, &mut raw_ptr) };
    if hr.is_err() || raw_ptr.is_null() {
        unsafe { let _ = SafeArrayDestroy(sa); }
        return Err(format!("SafeArrayAccessData failed: {hr:?}"));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), raw_ptr as *mut u8, bytes.len());
        let _ = SafeArrayUnaccessData(sa);
    }

    let mut var = VARIANT::new();
    unsafe {
        let raw = &mut *(&mut var as *mut VARIANT as *mut RawSafeArrayVariant);
        raw.vt = VT_ARRAY.0 | VT_UI1.0;
        raw.parray = sa;
    }

    let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let hr = unsafe { obj.Put(PCWSTR(wname.as_ptr()), 0, &var, 0) };
    if hr.is_err() {
        return Err(format!("WMI Put({name}) failed: {hr:?}"));
    }
    Ok(())
}

fn read_oem_output(obj: &IWbemClassObject) -> WmiResult {
    let name = "u8Output";
    let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut var = VARIANT::new();
    let hr = unsafe { obj.Get(PCWSTR(wname.as_ptr()), 0, &mut var, None, None) };
    if hr.is_err() {
        // Fall back only for a missing byte property. A malformed byte array
        // must never be interpreted as a successful legacy command.
        return read_string_prop(obj, "u64Output")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|v| v.to_le_bytes().to_vec())
            .ok_or_else(|| format!("WMI Get({name}) failed: {hr:?}"));
    }
    unsafe {
        let raw = &*(var.as_raw() as *const _ as *const RawSafeArrayVariant);
        let sa = raw.parray;
        if raw.vt != (VT_ARRAY.0 | VT_UI1.0) || sa.is_null()
            || (*sa).cDims != 1 || (*sa).cbElements != 1
        {
            return Err(format!("WMI Get({name}) expected a byte array"));
        }
        let lb = SafeArrayGetLBound(sa, 1).map_err(|e| e.to_string())?;
        let ub = SafeArrayGetUBound(sa, 1).map_err(|e| e.to_string())?;
        let count = i64::from(ub) - i64::from(lb) + 1;
        if count <= 0 || count > isize::MAX as i64 {
            return Err(format!("WMI Get({name}) returned an invalid array length"));
        }
        // Never turn a failed SAFEARRAY access into a synthetic BIOS status 0.
        let mut raw_ptr: *mut std::ffi::c_void = null_mut();
        SafeArrayAccessData(sa, &mut raw_ptr).map_err(|e| e.to_string())?;
        let bytes = if raw_ptr.is_null() {
            Err(format!("WMI Get({name}) returned a null array"))
        } else {
            Ok(std::slice::from_raw_parts(raw_ptr.cast::<u8>(), count as usize).to_vec())
        };
        SafeArrayUnaccessData(sa).map_err(|e| e.to_string())?;
        bytes
    }
}

/// Reads the current built-in display brightness (0..=100) via `root\wmi` `WmiMonitorBrightness`.
pub fn read_display_brightness() -> Option<u8> {
    let _com = ComGuard::init_mta().ok()?;
    let services = connect(r"root\wmi").ok()?;
    let enum_obj: IEnumWbemClassObject = unsafe {
        services
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT CurrentBrightness FROM WmiMonitorBrightness"),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .ok()?
    };
    let mut objects = [None; 1];
    let mut returned = 0u32;
    let hr = unsafe { enum_obj.Next(WMI_QUERY_TIMEOUT_MS, &mut objects, &mut returned) };
    if hr.is_err() || returned == 0 {
        return None;
    }
    let obj = objects[0].as_ref()?;
    let wname: Vec<u16> = "CurrentBrightness".encode_utf16().chain(std::iter::once(0)).collect();
    let mut var = VARIANT::new();
    if unsafe { obj.Get(PCWSTR(wname.as_ptr()), 0, &mut var, None, None) }.is_err() {
        return None;
    }
    let val = u32::try_from(&var)
        .ok()
        .or_else(|| i32::try_from(&var).ok().and_then(|v| u32::try_from(v).ok()))
        .or_else(|| unsafe {
            let inner = &(*var.as_raw()).Anonymous.Anonymous;
            if inner.vt == VT_UI1.0 {
                Some(inner.Anonymous.bVal as u32)
            } else {
                None
            }
        })?;
    Some((val.min(100)) as u8)
}

/// Sets the built-in display brightness (0..=100) via `root\wmi` `WmiMonitorBrightnessMethods.WmiSetBrightness`.
pub fn set_display_brightness(percent: u8) -> Result<(), String> {
    let _com = ComGuard::init_mta()?;
    let services = connect(r"root\wmi")?;
    let enum_obj: IEnumWbemClassObject = unsafe {
        services
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT InstanceName FROM WmiMonitorBrightnessMethods"),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .map_err(|e| format!("WmiMonitorBrightnessMethods query failed: {e}"))?
    };
    let mut objects = [None; 1];
    let mut returned = 0u32;
    let hr = unsafe { enum_obj.Next(WMI_QUERY_TIMEOUT_MS, &mut objects, &mut returned) };
    if hr.is_err() || returned == 0 {
        return Err("No WmiMonitorBrightnessMethods instance found".into());
    }
    let obj = objects[0]
        .as_ref()
        .ok_or_else(|| "Empty brightness method instance".to_string())?;
    let wrel: Vec<u16> = "__RELPATH".encode_utf16().chain(std::iter::once(0)).collect();
    let mut rel_var = VARIANT::new();
    unsafe { obj.Get(PCWSTR(wrel.as_ptr()), 0, &mut rel_var, None, None) }
        .map_err(|e| format!("Failed to read __RELPATH: {e}"))?;
    let rel_path = BSTR::try_from(&rel_var).map_err(|_| "Invalid __RELPATH".to_string())?;

    let mut class_obj: Option<IWbemClassObject> = None;
    unsafe {
        services
            .GetObject(
                &BSTR::from("WmiMonitorBrightnessMethods"),
                Default::default(),
                None,
                Some(&mut class_obj),
                None,
            )
            .map_err(|e| format!("GetObject(WmiMonitorBrightnessMethods) failed: {e}"))?;
    }
    let class_obj = class_obj.ok_or_else(|| "Missing WmiMonitorBrightnessMethods class".to_string())?;
    let wmethod: Vec<u16> = "WmiSetBrightness".encode_utf16().chain(std::iter::once(0)).collect();
    let mut in_sig: Option<IWbemClassObject> = None;
    unsafe {
        class_obj
            .GetMethod(PCWSTR(wmethod.as_ptr()), 0, &mut in_sig, null_mut())
            .map_err(|e| format!("GetMethod(WmiSetBrightness) failed: {e}"))?;
    }
    let in_sig = in_sig.ok_or_else(|| "Missing WmiSetBrightness signature".to_string())?;
    let in_inst = unsafe { in_sig.SpawnInstance(0) }
        .map_err(|e| format!("SpawnInstance failed: {e}"))?;

    let w_timeout: Vec<u16> = "Timeout".encode_utf16().chain(std::iter::once(0)).collect();
    let w_bright: Vec<u16> = "Brightness".encode_utf16().chain(std::iter::once(0)).collect();
    let v_timeout = VARIANT::from(0u32);
    let v_bright = VARIANT::from(percent.min(100));
    unsafe {
        in_inst
            .Put(PCWSTR(w_timeout.as_ptr()), 0, &v_timeout, 0)
            .map_err(|e| format!("Put(Timeout) failed: {e}"))?;
        in_inst
            .Put(PCWSTR(w_bright.as_ptr()), 0, &v_bright, 0)
            .map_err(|e| format!("Put(Brightness) failed: {e}"))?;
        services
            .ExecMethod(
                &rel_path,
                &BSTR::from("WmiSetBrightness"),
                Default::default(),
                None,
                &in_inst,
                None,
                None,
            )
            .map_err(|e| format!("WmiSetBrightness failed: {e}"))?;
    }
    Ok(())
}

/// Adjusts the built-in display brightness by `delta` (clamped to `0..=100`) via native WMI COM.
pub fn step_display_brightness(delta: i32) -> Result<u8, String> {
    let cur = read_display_brightness()
        .ok_or_else(|| "No WmiMonitorBrightness instance found".to_string())?;
    let next = (cur as i32 + delta).clamp(0, 100) as u8;
    set_display_brightness(next)?;
    Ok(next)
}

/// Generic read/write helpers for native WMI COM consumers (Security Center, Defender, Firewall).
/// Avoids spawning PowerShell for routine status queries and preference writes.
pub struct WmiRow {
    obj: IWbemClassObject,
    // Keep the COM apartment alive until every IWbemClassObject drops (fields drop in declaration order).
    _com: std::rc::Rc<ComGuard>,
}

impl WmiRow {
    pub fn string(&self, name: &str) -> Option<String> {
        read_string_prop(&self.obj, name)
    }

    pub fn u32(&self, name: &str) -> Option<u32> {
        read_u32_prop(&self.obj, name)
    }

    pub fn bool(&self, name: &str) -> Option<bool> {
        read_bool_prop(&self.obj, name)
    }

    pub fn u32_array(&self, name: &str) -> Option<Vec<u32>> {
        let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut var = VARIANT::new();
        if unsafe { self.obj.Get(PCWSTR(wname.as_ptr()), 0, &mut var, None, None) }.is_err() {
            return None;
        }
        unsafe {
            let raw = &*(var.as_raw() as *const _ as *const RawSafeArrayVariant);
            let sa = raw.parray;
            let elem_vt = raw.vt & !VT_ARRAY.0;
            if (raw.vt & VT_ARRAY.0) == 0 || sa.is_null() {
                return None;
            }
            let lb = SafeArrayGetLBound(sa, 1).ok()?;
            let ub = SafeArrayGetUBound(sa, 1).ok()?;
            if ub < lb {
                return Some(Vec::new());
            }
            let count = i64::from(ub) - i64::from(lb) + 1;
            if count <= 0 || count > isize::MAX as i64 {
                return None;
            }
            let count = count as usize;
            let mut ptr: *mut std::ffi::c_void = null_mut();
            if SafeArrayAccessData(sa, &mut ptr).is_err() || ptr.is_null() {
                return None;
            }
            let out = match elem_vt {
                19 => Some(std::slice::from_raw_parts(ptr as *const u32, count).to_vec()), // VT_UI4
                3 => Some(
                    std::slice::from_raw_parts(ptr as *const i32, count)
                        .iter()
                        .map(|&v| v as u32)
                        .collect(),
                ), // VT_I4
                17 => Some(
                    std::slice::from_raw_parts(ptr as *const u8, count)
                        .iter()
                        .map(|&v| v as u32)
                        .collect(),
                ), // VT_UI1
                _ => None,
            };
            let _ = SafeArrayUnaccessData(sa);
            out
        }
    }

    pub fn string_array(&self, name: &str) -> Option<Vec<String>> {
        let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut var = VARIANT::new();
        if unsafe { self.obj.Get(PCWSTR(wname.as_ptr()), 0, &mut var, None, None) }.is_err() {
            return None;
        }
        unsafe {
            let raw = &*(var.as_raw() as *const _ as *const RawSafeArrayVariant);
            let sa = raw.parray;
            let vt_bstr = windows::Win32::System::Variant::VT_BSTR.0;
            if raw.vt != (VT_ARRAY.0 | vt_bstr) || sa.is_null() {
                return None;
            }
            let lb = SafeArrayGetLBound(sa, 1).ok()?;
            let ub = SafeArrayGetUBound(sa, 1).ok()?;
            if ub < lb {
                return Some(Vec::new());
            }
            let count = i64::from(ub) - i64::from(lb) + 1;
            if count <= 0 || count > isize::MAX as i64 {
                return None;
            }
            let count = count as usize;
            let mut ptr: *mut std::ffi::c_void = null_mut();
            if SafeArrayAccessData(sa, &mut ptr).is_err() || ptr.is_null() {
                return None;
            }
            let slots = std::slice::from_raw_parts(ptr as *const *const u16, count);
            let mut out = Vec::with_capacity(count);
            for &raw_bstr in slots {
                if !raw_bstr.is_null() {
                    let borrowed = std::mem::ManuallyDrop::new(BSTR::from_raw(raw_bstr));
                    out.push(borrowed.to_string());
                }
            }
            let _ = SafeArrayUnaccessData(sa);
            Some(out)
        }
    }

    /// Parses a CIM datetime string (`YYYYMMDDHHMMSS.ffffff±OOO`) to Unix epoch seconds.
    pub fn cim_datetime_unix(&self, name: &str) -> Option<i64> {
        let raw = self.string(name)?;
        parse_cim_datetime_unix(&raw)
    }
}

pub fn parse_cim_datetime_unix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 25 || s.starts_with("****") || s.starts_with("16010101") {
        return None;
    }
    let year: i32 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(4..6)?.parse().ok()?;
    let day: u32 = s.get(6..8)?.parse().ok()?;
    let hour: u32 = s.get(8..10)?.parse().ok()?;
    let min: u32 = s.get(10..12)?.parse().ok()?;
    let sec: u32 = s.get(12..14)?.parse().ok()?;
    let sign = match s.as_bytes().get(21)? {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let tz_mins: i64 = s.get(22..25)?.parse().ok()?;
    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
    let dt = date.and_hms_opt(hour, min, sec)?;
    let local_ts = dt.and_utc().timestamp();
    Some(local_ts - sign * tz_mins * 60)
}

/// Executes a read-only WQL query and returns up to `max_rows` rows (bounded to avoid runaway memory).
pub fn query_rows(scope: &str, wql: &str, timeout_ms: i32, max_rows: usize) -> Result<Vec<WmiRow>, String> {
    let com = std::rc::Rc::new(ComGuard::init_mta()?);
    let services = connect(scope)?;
    let lang = BSTR::from("WQL");
    let query = BSTR::from(wql);
    let enumerator: IEnumWbemClassObject = unsafe {
        services.ExecQuery(
            &lang,
            &query,
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        )
    }
    .map_err(|e| format!("WMI ExecQuery({scope}) failed: {e}"))?;

    let mut rows = Vec::new();
    while rows.len() < max_rows {
        let mut objs: [Option<IWbemClassObject>; 1] = [None];
        let mut returned = 0u32;
        let hr = unsafe { enumerator.Next(timeout_ms, &mut objs, &mut returned) };
        if hr.is_err() || returned == 0 {
            break;
        }
        if let Some(obj) = objs[0].take() {
            rows.push(WmiRow {
                obj,
                _com: std::rc::Rc::clone(&com),
            });
        }
    }
    drop(enumerator);
    drop(services);
    Ok(rows)
}

pub enum WmiArg {
    Bool(bool),
    U32(u32),
    StringArray(Vec<String>),
}

/// Executes a static WMI class method (`class_name.method_name`) with typed input arguments.
/// Returns the raw HRESULT on failure so callers can classify access-denied / tamper-protected errors.
pub fn exec_static_method(
    scope: &str,
    class_name: &str,
    method_name: &str,
    args: &[(&str, WmiArg)],
) -> Result<(), (i32, String)> {
    let _com = ComGuard::init_mta().map_err(|e| (-1, e))?;
    let services = connect(scope).map_err(|e| (-1, e))?;
    let mut class_obj: Option<IWbemClassObject> = None;
    unsafe {
        services.GetObject(
            &BSTR::from(class_name),
            Default::default(),
            None,
            Some(&mut class_obj),
            None,
        )
    }
    .map_err(|e| (e.code().0, format!("GetObject({class_name}) failed: {e}")))?;
    let class_obj = class_obj.ok_or_else(|| (-1, format!("{class_name} class object was null")))?;

    let wmethod: Vec<u16> = method_name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut in_sig: Option<IWbemClassObject> = None;
    unsafe { class_obj.GetMethod(PCWSTR(wmethod.as_ptr()), 0, &mut in_sig, null_mut()) }
        .map_err(|e| (e.code().0, format!("GetMethod({method_name}) failed: {e}")))?;
    let in_sig = in_sig.ok_or_else(|| (-1, format!("{method_name} input signature was null")))?;
    let in_inst = unsafe { in_sig.SpawnInstance(0) }
        .map_err(|e| (e.code().0, format!("SpawnInstance({method_name}) failed: {e}")))?;

    for (name, val) in args {
        let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let var = match val {
            WmiArg::Bool(b) => VARIANT::from(*b),
            WmiArg::U32(u) => VARIANT::from(*u as i32),
            WmiArg::StringArray(items) => build_bstr_safearray_variant(items)
                .map_err(|e| (-1, format!("Build SAFEARRAY({name}) failed: {e}")))?,
        };
        unsafe { in_inst.Put(PCWSTR(wname.as_ptr()), 0, &var, 0) }
            .map_err(|e| (e.code().0, format!("WMI Put({name}) failed: {e}")))?;
    }

    let mut out_params: Option<IWbemClassObject> = None;
    unsafe {
        services.ExecMethod(
            &BSTR::from(class_name),
            &BSTR::from(method_name),
            Default::default(),
            None,
            &in_inst,
            Some(&mut out_params),
            None,
        )
    }
    .map_err(|e| (e.code().0, format!("ExecMethod({class_name}.{method_name}) failed: {e}")))?;

    if let Some(out) = out_params {
        if let Some(rv) = read_u32_prop(&out, "ReturnValue") {
            if rv != 0 {
                return Err((rv as i32, format!("{class_name}.{method_name} returned {rv}")));
            }
        }
    }
    Ok(())
}

fn build_bstr_safearray_variant(items: &[String]) -> Result<VARIANT, String> {
    let vt_bstr = windows::Win32::System::Variant::VT_BSTR;
    let sa = unsafe { SafeArrayCreateVector(vt_bstr, 0, items.len() as u32) };
    if sa.is_null() {
        return Err("SafeArrayCreateVector(VT_BSTR) failed".into());
    }
    let mut ptr: *mut std::ffi::c_void = null_mut();
    let hr = unsafe { SafeArrayAccessData(sa, &mut ptr) };
    if hr.is_err() || ptr.is_null() {
        unsafe {
            let _ = SafeArrayDestroy(sa);
        }
        return Err(format!("SafeArrayAccessData failed: {hr:?}"));
    }
    unsafe {
        let slots = std::slice::from_raw_parts_mut(ptr as *mut *const u16, items.len());
        for (slot, s) in slots.iter_mut().zip(items.iter()) {
            *slot = BSTR::from(s.as_str()).into_raw();
        }
        let _ = SafeArrayUnaccessData(sa);
    }
    let mut var = VARIANT::new();
    unsafe {
        let raw = &mut *(&mut var as *mut VARIANT as *mut RawSafeArrayVariant);
        raw.vt = VT_ARRAY.0 | vt_bstr.0;
        raw.parray = sa;
    }
    Ok(var)
}
