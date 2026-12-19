use std::ptr::null_mut;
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
    WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_INFINITE,
};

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
            let hr = unsafe { enumerator.Next(WBEM_INFINITE, &mut objs, &mut returned) };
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

    fn exec(&self, input_bytes: &[u8]) -> Result<Vec<u8>, String> {
        let in_params = unsafe { self.in_sig.SpawnInstance(0) }
            .map_err(|e| format!("SpawnInstance failed: {e}"))?;

        if put_bytes_prop(&in_params, "u8Input", input_bytes).is_err() {
            // Newer Huawei MateBook BIOSes expose u64Input (uint64 passed as decimal BSTR in WMI)
            let mut buf = [0u8; 8];
            let n = input_bytes.len().min(8);
            buf[..n].copy_from_slice(&input_bytes[..n]);
            let val = u64::from_le_bytes(buf);
            put_u64_prop(&in_params, "u64Input", val)?;
        }

        let mut out_params: Option<IWbemClassObject> = None;
        unsafe {
            self.services.ExecMethod(
                &self.obj_bstr,
                &self.method_name,
                Default::default(),
                None,
                &in_params,
                Some(&mut out_params),
                None,
            )
        }
        .map_err(|e| format!("ExecMethod(OemWMIfun) failed: {e}"))?;

        let out_params = out_params.ok_or_else(|| "OemWMIfun returned no output".to_string())?;
        read_bytes_prop(&out_params, "u8Output").or_else(|e| {
            read_string_prop(&out_params, "u64Output")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|v| v.to_le_bytes().to_vec())
                .ok_or(e)
        })
    }
}

type WmiReq = (Vec<u8>, std::sync::mpsc::Sender<Result<Vec<u8>, String>>);

fn oem_wmi_sender() -> &'static std::sync::Mutex<std::sync::mpsc::Sender<WmiReq>> {
    static WORKER: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<WmiReq>>> =
        std::sync::OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<WmiReq>();
        std::thread::spawn(move || {
            crate::native::win32::opt_out_thread_efficiency_mode(true);
            let _com = ComGuard::init_mta();
            let mut session: Option<OemWmiSession> = None;
            while let Ok((input, reply_tx)) = rx.recv() {
                if session.is_none() {
                    match OemWmiSession::open() {
                        Ok(s) => session = Some(s),
                        Err(e) => {
                            let _ = reply_tx.send(Err(e));
                            continue;
                        }
                    }
                }
                let res = match session.as_ref().unwrap().exec(&input) {
                    Ok(v) => Ok(v),
                    Err(_) => {
                        // Session may have gone stale after sleep/WMI restart — reconnect once
                        session = OemWmiSession::open().ok();
                        match session.as_ref() {
                            Some(s) => s.exec(&input),
                            None => Err("OemWMIMethod reconnect failed".into()),
                        }
                    }
                };
                let _ = reply_tx.send(res);
            }
        });
        std::sync::Mutex::new(tx)
    })
}

pub fn invoke_oem_wmi_fun(input_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    {
        let tx = oem_wmi_sender()
            .lock()
            .map_err(|_| "WMI worker lock poisoned".to_string())?;
        tx.send((input_bytes.to_vec(), reply_tx))
            .map_err(|_| "WMI worker channel closed".to_string())?;
    }
    reply_rx
        .recv()
        .map_err(|_| "WMI worker dropped reply".to_string())?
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
    let hr = unsafe { enumerator.Next(WBEM_INFINITE, &mut objs, &mut returned) };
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

fn read_bytes_prop(obj: &IWbemClassObject, name: &str) -> Result<Vec<u8>, String> {
    let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut var = VARIANT::new();
    let hr = unsafe { obj.Get(PCWSTR(wname.as_ptr()), 0, &mut var, None, None) };
    if hr.is_err() {
        return Err(format!("WMI Get({name}) failed: {hr:?}"));
    }
    unsafe {
        let raw = &*(var.as_raw() as *const _ as *const RawSafeArrayVariant);
        let sa = raw.parray;
        if raw.vt != (VT_ARRAY.0 | VT_UI1.0) || sa.is_null() {
            Ok(Vec::new())
        } else {
            let lb = SafeArrayGetLBound(sa, 1).unwrap_or(0);
            let ub = SafeArrayGetUBound(sa, 1).unwrap_or(-1);
            let count = (ub - lb + 1).max(0) as usize;
            let mut vec = vec![0u8; count];
            if count > 0 {
                let mut raw_ptr: *mut std::ffi::c_void = null_mut();
                if SafeArrayAccessData(sa, &mut raw_ptr).is_ok() && !raw_ptr.is_null() {
                    std::ptr::copy_nonoverlapping(raw_ptr as *const u8, vec.as_mut_ptr(), count);
                    let _ = SafeArrayUnaccessData(sa);
                }
            }
            Ok(vec)
        }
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
    let hr = unsafe { enum_obj.Next(WBEM_INFINITE, &mut objects, &mut returned) };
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
    let hr = unsafe { enum_obj.Next(WBEM_INFINITE, &mut objects, &mut returned) };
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
