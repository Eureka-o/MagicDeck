use crate::native::registry;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaptopVendor {
    Honor,
    Huawei,
    Other,
}

impl LaptopVendor {
    pub fn detect() -> Self {
        static VENDOR: OnceLock<LaptopVendor> = OnceLock::new();
        *VENDOR.get_or_init(detect_uncached)
    }

    pub fn is_huawei(self) -> bool {
        self == Self::Huawei
    }

    pub fn brand_name(self) -> &'static str {
        match self {
            Self::Honor => "HONOR",
            Self::Huawei => "HUAWEI",
            Self::Other => "HONOR",
        }
    }

    pub fn default_laptop_name(self) -> &'static str {
        match self {
            Self::Huawei => "HUAWEI MateBook",
            _ => "HONOR MagicBook",
        }
    }
}

fn detect_uncached() -> LaptopVendor {
    let bios_key = r"HARDWARE\DESCRIPTION\System\BIOS";
    let mfr = registry::read_hklm_string(bios_key, "SystemManufacturer")
        .unwrap_or_default()
        .to_ascii_uppercase();
    let product = registry::read_hklm_string(bios_key, "SystemProductName")
        .unwrap_or_default()
        .to_ascii_uppercase();
    let family = registry::read_hklm_string(bios_key, "SystemFamily")
        .unwrap_or_default()
        .to_ascii_uppercase();

    classify_vendor(&mfr, &product, &family)
        .or_else(|| {
            if registry::has_hklm_key(r"SOFTWARE\HONOR\BIOS") {
                Some(LaptopVendor::Honor)
            } else if registry::has_hklm_key(r"SOFTWARE\Huawei\BIOS")
                || registry::has_hklm_key(r"SOFTWARE\Huawei\PCManager")
            {
                Some(LaptopVendor::Huawei)
            } else {
                None
            }
        })
        .unwrap_or(LaptopVendor::Other)
}

pub fn classify_vendor(mfr: &str, product: &str, family: &str) -> Option<LaptopVendor> {
    let all = format!("{mfr} {product} {family}").to_ascii_uppercase();
    if all.contains("HONOR") || all.contains("MAGICBOOK") {
        Some(LaptopVendor::Honor)
    } else if all.contains("HUAWEI") || all.contains("MATEBOOK") {
        Some(LaptopVendor::Huawei)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_honor_and_huawei_models() {
        assert_eq!(
            classify_vendor("HONOR", "DRB-P", "MagicBook Pro 16"),
            Some(LaptopVendor::Honor)
        );
        assert_eq!(
            classify_vendor("honor", "darwinb", ""),
            Some(LaptopVendor::Honor)
        );
        assert_eq!(
            classify_vendor("OEM", "MagicBook X 16", ""),
            Some(LaptopVendor::Honor)
        );
        assert_eq!(
            classify_vendor("HUAWEI", "MRC-WX0", "MateBook D 16"),
            Some(LaptopVendor::Huawei)
        );
        assert_eq!(
            classify_vendor("HUAWEI", "BOD-WXX9", "MateBook 16s"),
            Some(LaptopVendor::Huawei)
        );
        assert_eq!(
            classify_vendor("OEM", "", "matebook x pro"),
            Some(LaptopVendor::Huawei)
        );
        assert_eq!(classify_vendor("LENOVO", "ThinkPad", "X1"), None);
        assert_eq!(classify_vendor("", "", ""), None);
    }

    #[test]
    fn vendor_metadata_matches_brand() {
        assert_eq!(LaptopVendor::Honor.brand_name(), "HONOR");
        assert_eq!(LaptopVendor::Huawei.brand_name(), "HUAWEI");
        assert_eq!(LaptopVendor::Other.brand_name(), "HONOR");
        assert!(LaptopVendor::Huawei.is_huawei());
        assert!(!LaptopVendor::Honor.is_huawei());
        assert_eq!(LaptopVendor::Huawei.default_laptop_name(), "HUAWEI MateBook");
        assert_eq!(LaptopVendor::Honor.default_laptop_name(), "HONOR MagicBook");
    }
}
