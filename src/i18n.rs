use crate::native::{registry, win32};
use std::collections::HashMap;
use std::sync::OnceLock;

static RU_TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();
static ZH_TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();

fn parse_table(raw: &str) -> HashMap<String, String> {
    serde_json::from_str::<HashMap<String, String>>(raw).unwrap_or_default()
}

pub fn resolved_lang() -> &'static str {
    let pref = registry::read_hkcu_string(registry::H_SUPER_KEY, "App.Language")
        .unwrap_or_else(|| "Auto".into());
    match pref.as_str() {
        "Russian" => "ru",
        "Chinese" => "zh",
        "English" => "en",
        _ => {
            if win32::is_russian_ui() {
                "ru"
            } else if win32::is_chinese_ui() {
                "zh"
            } else {
                "en"
            }
        }
    }
}

fn strip_context(key: &str) -> &str {
    match key.find('§') {
        Some(idx) => &key[..idx],
        None => key,
    }
}

pub fn t(key: &str) -> String {
    let lang = resolved_lang();
    let table = match lang {
        "ru" => Some(RU_TABLE.get_or_init(|| parse_table(include_str!("../assets/i18n/ru.json")))),
        "zh" => Some(ZH_TABLE.get_or_init(|| parse_table(include_str!("../assets/i18n/zh.json")))),
        _ => None,
    };
    if let Some(map) = table {
        if let Some(val) = map.get(key) {
            return val.clone();
        }
    }
    strip_context(key).to_string()
}

pub fn tf(key: &str, args: &[&str]) -> String {
    let tmpl = t(key);
    let bytes = tmpl.as_bytes();
    let mut out = String::with_capacity(tmpl.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() {
                let close = match bytes[j] {
                    b'}' => Some(j),
                    b':' => tmpl[j + 1..].find('}').map(|rel| j + 1 + rel),
                    _ => None,
                };
                if let Some(end) = close {
                    if let Ok(idx) = tmpl[i + 1..j].parse::<usize>() {
                        if let Some(val) = args.get(idx) {
                            out.push_str(val);
                            i = end + 1;
                            continue;
                        }
                    }
                }
            }
            out.push('{');
            i += 1;
        } else if let Some(rel) = tmpl[i..].find('{') {
            out.push_str(&tmpl[i..i + rel]);
            i += rel;
        } else {
            out.push_str(&tmpl[i..]);
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_disambiguation_context() {
        assert_eq!(strip_context("Balanced§honor"), "Balanced");
        assert_eq!(strip_context("Settings"), "Settings");
    }

    #[test]
    fn formats_positional_and_csharp_specifiers() {
        assert_eq!(tf("Path {0} ok", &["C:\\test"]), "Path C:\\test ok");
        assert_eq!(tf("Power {0:0.0} units", &["12.5"]), "Power 12.5 units");
    }

    #[test]
    fn ru_and_zh_tables_parse_non_empty() {
        let ru = parse_table(include_str!("../assets/i18n/ru.json"));
        let zh = parse_table(include_str!("../assets/i18n/zh.json"));
        assert!(ru.len() > 100);
        assert!(zh.len() > 100);
        for (k, v) in &ru {
            assert!(!v.trim().is_empty(), "Empty Russian translation for key: {k}");
        }
        for (k, v) in &zh {
            assert!(!v.trim().is_empty(), "Empty Chinese translation for key: {k}");
        }
    }

    #[test]
    fn i18n_json_files_have_no_duplicate_keys() {
        for (lang, raw) in [
            ("ru", include_str!("../assets/i18n/ru.json")),
            ("zh", include_str!("../assets/i18n/zh.json")),
        ] {
            let mut seen = std::collections::HashSet::new();
            for line in raw.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix('"') {
                    // Extract JSON key before `":`
                    let mut chars = rest.char_indices().peekable();
                    let mut escaped = false;
                    let mut end = None;
                    while let Some((idx, ch)) = chars.next() {
                        if escaped {
                            escaped = false;
                        } else if ch == '\\' {
                            escaped = true;
                        } else if ch == '"' {
                            end = Some(idx);
                            break;
                        }
                    }
                    if let Some(end_idx) = end {
                        if rest[end_idx + 1..].trim_start().starts_with(':') {
                            let key = &rest[..end_idx];
                            assert!(
                                seen.insert(key.to_string()),
                                "Duplicate key in {lang}.json: {key}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn i18n_translations_preserve_placeholders() {
        for (lang, raw) in [
            ("ru", include_str!("../assets/i18n/ru.json")),
            ("zh", include_str!("../assets/i18n/zh.json")),
        ] {
            let map = parse_table(raw);
            for (k, v) in &map {
                for n in 0..4 {
                    let needle = format!("{{{n}");
                    let in_key = k.contains(&needle);
                    let in_val = v.contains(&needle);
                    assert_eq!(
                        in_key, in_val,
                        "Placeholder {{{n}...}} mismatch in {lang}.json for key '{k}' -> '{v}'"
                    );
                }
            }
        }
    }

    #[test]
    fn formats_multiple_placeholders_and_edge_cases() {
        assert_eq!(tf("{0} / {1}", &["10", "20"]), "10 / 20");
        assert_eq!(tf("No placeholders", &["ignored"]), "No placeholders");
        assert_eq!(tf("Unclosed {0:fmt", &["x"]), "Unclosed {0:fmt");
        assert_eq!(tf("{0} / {1}", &["{1}", "X"]), "{1} / X");
        assert_eq!(tf("{0}", &["{0}"]), "{0}");
        assert_eq!(tf("{0:0.0}", &["{0:0.0}"]), "{0:0.0}");
        assert_eq!(tf("{0} {1}", &["{0:fmt}", "ok"]), "{0:fmt} ok");
        assert_eq!(tf("{0} {2}", &["a"]), "a {2}");
        assert_eq!(tf("功率 {0:0.0} 瓦", &["12.5"]), "功率 12.5 瓦");
    }

    #[test]
    fn all_t_and_tf_keys_in_src_exist_in_ru_and_zh() {
        fn collect_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        collect_rs(&p, out);
                    } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                        out.push(p);
                    }
                }
            }
        }

        fn extract_keys(src: &str) -> Vec<String> {
            // Stop before #[cfg(test)] so test-only dummy strings are ignored
            let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
            let bytes = prod.as_bytes();
            let mut keys = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                // Match standalone `t("` or `tf("` (preceded by non-ident char)
                let matched_len = if bytes[i..].starts_with(b"tf(\"") {
                    Some(4)
                } else if bytes[i..].starts_with(b"t(\"") {
                    Some(3)
                } else {
                    None
                };
                if let Some(prefix_len) = matched_len {
                    let prev_ok = i == 0
                        || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                    if prev_ok {
                        let mut j = i + prefix_len;
                        let mut key = String::new();
                        let mut escaped = false;
                        let mut closed = false;
                        while j < bytes.len() {
                            let ch = prod[j..].chars().next().unwrap();
                            j += ch.len_utf8();
                            if escaped {
                                match ch {
                                    'n' => key.push('\n'),
                                    'r' => key.push('\r'),
                                    't' => key.push('\t'),
                                    '"' => key.push('"'),
                                    '\\' => key.push('\\'),
                                    other => key.push(other),
                                }
                                escaped = false;
                            } else if ch == '\\' {
                                escaped = true;
                            } else if ch == '"' {
                                closed = true;
                                break;
                            } else {
                                key.push(ch);
                            }
                        }
                        if closed && !key.is_empty() {
                            keys.push(key);
                        }
                        i = j;
                        continue;
                    }
                }
                i += 1;
            }
            keys
        }

        let ru = parse_table(include_str!("../assets/i18n/ru.json"));
        let zh = parse_table(include_str!("../assets/i18n/zh.json"));
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs(&src_dir, &mut files);
        assert!(!files.is_empty());

        let mut missing_ru = std::collections::BTreeSet::new();
        let mut missing_zh = std::collections::BTreeSet::new();
        for f in files {
            let content = std::fs::read_to_string(&f).expect("read .rs");
            for key in extract_keys(&content) {
                if !ru.contains_key(&key) {
                    missing_ru.insert(key.clone());
                }
                if !zh.contains_key(&key) {
                    missing_zh.insert(key);
                }
            }
        }
        assert!(
            missing_ru.is_empty() && missing_zh.is_empty(),
            "Missing i18n keys!\n  ru.json missing ({}): {:?}\n  zh.json missing ({}): {:?}",
            missing_ru.len(),
            missing_ru,
            missing_zh.len(),
            missing_zh
        );
    }
}
