use crate::native::{registry, win32};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineSpecs {
    pub laptop_name: String,
    pub laptop_details: String,
    pub cpu_name: String,
    pub gpu_name: String,
    pub ram_gb: Option<u32>,
    pub vram_gb: Option<u32>,
    pub storage_text: Option<String>,
    pub has_discrete_gpu: bool,
}

fn clean_name(raw: &str) -> String {
    raw.replace("(R)", "")
        .replace("(r)", "")
        .replace("(TM)", "")
        .replace("(tm)", "")
        .replace("CPU", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn read_cpu_name() -> String {
    registry::read_hklm_string(
        r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
        "ProcessorNameString",
    )
    .map(|s| clean_name(s.trim()))
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| "Processor".into())
}

fn read_gpu_and_vram() -> (String, Option<u32>, bool) {
    let class_key = r"SYSTEM\ControlSet001\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
    let mut best_name: Option<String> = None;
    let mut best_vram: u64 = 0;
    let mut has_discrete = false;

    for sub in registry::list_hklm_subkeys(class_key) {
        if !sub.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let adapter_key = format!(r"{class_key}\{sub}");
        let Some(desc) = registry::read_hklm_string(&adapter_key, "DriverDesc") else {
            continue;
        };
        if desc.trim().is_empty() || desc.to_ascii_lowercase().contains("virtual") {
            continue;
        }
        let qw = registry::read_hklm_qword_or_bytes(&adapter_key, "HardwareInformation.qwMemorySize")
            .unwrap_or(0);
        let lower = desc.to_ascii_lowercase();
        let is_discrete = lower.contains("nvidia") || lower.contains("radeon");
        if is_discrete {
            has_discrete = true;
        }
        if best_name.is_none() || is_discrete || qw > best_vram {
            best_name = Some(clean_name(&desc));
            if qw > 0 {
                best_vram = qw;
            }
            if is_discrete && qw > 0 {
                break;
            }
        }
    }

    let vram_gb = if best_vram > 0 {
        Some(((best_vram as f64) / (1024.0 * 1024.0 * 1024.0)).round().max(1.0) as u32)
    } else {
        None
    };

    (
        best_name.unwrap_or_else(|| "Graphics".into()),
        vram_gb,
        has_discrete,
    )
}

fn read_laptop_identity() -> (String, String) {
    let bios_key = r"HARDWARE\DESCRIPTION\System\BIOS";
    let family = registry::read_hklm_string(bios_key, "SystemFamily")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let product = registry::read_hklm_string(bios_key, "SystemProductName")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let version = registry::read_hklm_string(bios_key, "BIOSVersion")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let name = family
        .or_else(|| product.clone())
        .unwrap_or_else(|| crate::hardware::vendor::LaptopVendor::detect().default_laptop_name().into());
    let mut parts = Vec::new();
    if let Some(p) = product {
        parts.push(p);
    }
    if let Some(v) = version {
        parts.push(format!("BIOS {v}"));
    }
    (name, parts.join(" · "))
}

pub fn read_specs() -> MachineSpecs {
    static CACHED: std::sync::OnceLock<MachineSpecs> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let (laptop_name, laptop_details) = read_laptop_identity();
            let cpu_name = read_cpu_name();
            let (gpu_name, vram_gb, has_discrete_gpu) = read_gpu_and_vram();
            let ram_gb = win32::total_ram_gb();
            let storage_text = win32::total_fixed_storage_text();

            MachineSpecs {
                laptop_name,
                laptop_details,
                cpu_name,
                gpu_name,
                ram_gb,
                vram_gb,
                storage_text,
                has_discrete_gpu,
            }
        })
        .clone()
}

pub fn read_gpu_temp() -> Option<u32> {
    win32::read_nvidia_gpu_temp().map(|t| t.max(0) as u32)
}
