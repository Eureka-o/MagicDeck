use super::*;

    fn fixture_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "md_{label}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        root
    }

    fn fixture_file(root: &Path, sub: &str, days: u64) -> PathBuf {
        let path = root.join(sub);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs::File::create_new(&path).unwrap();
        file.set_len(12).unwrap();
        file.set_modified(SystemTime::now() - std::time::Duration::from_secs(days * 86400))
            .unwrap();
        path
    }

    #[test]
    fn new_cache_rules_restrict_profiles_file_types_and_age() {
        let root = fixture_root("extra");
        let firefox = fixture_file(&root, r"Mozilla\Firefox\Profiles\work\cache2\entries\a", 1);
        fixture_file(&root, r"Mozilla\Firefox\Profiles\work\cookies.sqlite", 10);
        fixture_file(&root, r"Mozilla\Firefox\Profiles\work\cache2\fresh.tmp", 0);
        let code = fixture_file(&root, r"Codex\Code Cache\js\old", 2);
        fixture_file(&root, r"Codex\IndexedDB\private", 2);
        fixture_file(&root, r"Codex\Local Storage\private", 2);
        fixture_file(&root, r"Codex\Code Cache\user.lock", 2);
        let archive = fixture_file(&root, r".cargo\registry\cache\index\serde.crate", 35);
        fixture_file(&root, r".cargo\registry\cache\index\fresh.crate", 10);
        fixture_file(&root, r".cargo\registry\src\example\lib.rs", 40);
        fixture_file(&root, r".cargo\registry\cache\index\other.zip", 35);
        let adobe = fixture_file(&root, r"Adobe\Common\Media Cache Files\audio.pek", 60);
        fixture_file(&root, r"Adobe\Common\Media Cache Files\video.mov", 60);
        let web = fixture_file(&root, r"Quark\User Data\Profile 12\GPUCache\data_0", 2);
        fixture_file(&root, r"Quark\User Data\Profile backup\Cache\important", 2);
        for (id, expected) in [
            ("firefox_cache", firefox),
            ("ai_desktop", code),
            ("dev_cargo", archive),
            ("adobe_media", adobe),
            ("quark_cache", web),
        ] {
            assert_eq!(
                extra_cache_files(id, &root, &root, &root),
                [expected],
                "{id}"
            );
        }
        assert!(extra_cache_files("unknown", &root, &root, &root).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn changed_files_and_expired_previews_are_not_executable() {
        let root = fixture_root("snapshot");
        let old = fixture_file(&root, "old.tmp", 2);
        let mut items = Vec::new();
        push_dism_rule(
            &mut items,
            &mut HashSet::new(),
            "demo",
            "demo",
            "demo",
            "demo",
            false,
            None,
            "",
            true,
            "",
            "0 B".into(),
            false,
            WalkStats::default(),
            vec![old.clone(), old.clone()],
            CleanStrategy::RecyclePaths {
                recreate_dirs: vec![],
            },
            &mut |_| {},
        );
        let item = &mut items[0];
        assert!(item.actionable(false));
        assert_eq!((item.file_count, item.reclaimable_bytes), (1, 12));
        let serialized = serde_json::to_string(&item).unwrap();
        let restored: CleanItemReport = serde_json::from_str(&serialized).unwrap();
        assert!(!restored.actionable(true));
        let files = &item.target.as_ref().unwrap().files;
        assert!(files[0].unchanged());
        fs::write(&old, b"edited outside scanner").unwrap();
        assert_eq!(delete_files_direct_batch(files, |_, _, _| {}), (0, 0, 1));
        assert_eq!(fs::read(&old).unwrap(), b"edited outside scanner");
        item.invalidate("需重扫");
        assert!(!item.actionable(true));
        assert!(item.sample_paths.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "Requires a local filesystem with permission to create NTFS hardlinks"]
    fn hardlink_preview_is_excluded_even_if_only_one_link_was_selected() {
        let root = fixture_root("hardlink");
        let linked = fixture_file(&root, "shared.tmp", 2);
        fs::hard_link(&linked, root.join("shared2.tmp")).unwrap();
        let mut items = Vec::new();
        push_dism_rule(
            &mut items,
            &mut HashSet::new(),
            "demo",
            "demo",
            "demo",
            "demo",
            false,
            None,
            "",
            true,
            "",
            "0 B".into(),
            false,
            WalkStats::default(),
            vec![linked.clone()],
            CleanStrategy::RecyclePaths {
                recreate_dirs: vec![],
            },
            &mut |_| {},
        );
        let item = &items[0];
        assert_eq!(
            (
                item.file_count,
                item.reclaimable_bytes,
                item.hardlink_skipped_bytes
            ),
            (0, 0, 12)
        );
        assert!(!item.actionable(true));
        assert!(linked.is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn permanent_mode_only_removes_the_unchanged_test_file() {
        let root = fixture_root("direct");
        let path = fixture_file(&root, "only-this-file.tmp", 2);
        let other = fixture_file(&root, "not-selected.tmp", 2);
        let (stamp, _) = file_stamp(&path).unwrap();
        let files = [ScannedFile {
            path: path.clone(),
            stamp,
        }];
        let open = fs::File::open(&path).unwrap();
        assert_eq!(delete_files_direct_batch(&files, |_, _, _| {}), (0, 0, 1));
        drop(open);
        assert_eq!(delete_files_direct_batch(&files, |_, _, _| {}), (12, 1, 0));
        assert!(!path.exists());
        assert!(other.is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dism_analysis_distinguishes_corruption_pending_no_work_and_unknown_output() {
        let err = "退出码 2 (0x00000002): Error: 2";
        assert!(dism_path_error(err));
        assert!(!dism_path_error("0x800f081f"));
        assert_eq!(parse_dism_percent_token("进度：42.6%"), Some(43));
        let broken = classify_winsxs(Err(err.into()), false, true);
        assert!(broken.repair_suggested && !broken.recommended && broken.note.contains("Error: 2"));
        assert_eq!(
            classify_winsxs(Err(err.into()), false, false).status_text,
            "分析失败"
        );
        assert_eq!(
            classify_winsxs(Ok(("".into(), true)), false, false).status_text,
            "待重启"
        );
        assert_eq!(
            classify_winsxs(Ok(("".into(), false)), false, false).status_text,
            "分析不完整"
        );
        let no = "Backups and Disabled Features : 9.5 GB\nComponent Store Cleanup Recommended : No";
        let result = classify_winsxs(Ok((no.into(), false)), false, false);
        assert_eq!(result.status_text, "无需清理");
        assert_eq!(result.reclaimable_bytes, 0);
        assert!(!result.recommended);
        let yes = "Number of Reclaimable Packages : 2\nComponent Store Cleanup Recommended : Yes";
        assert!(classify_winsxs(Ok((yes.into(), false)), false, false).recommended);
        assert!(!classify_winsxs(Ok((yes.into(), false)), true, false).recommended);
    }

    #[test]
    fn never_mix_recycling_with_emptying_or_fall_back_to_a_drive_root() {
        let target = |strategy| {
            Arc::new(ScannedRuleTargets {
                id: "demo".into(),
                title: "demo".into(),
                requires_admin: false,
                files: vec![],
                strategy,
            })
        };
        let empty = target(CleanStrategy::EmptyRecycleBin {
            preview: RecycleBinReport::default(),
        });
        let regular = target(CleanStrategy::RecyclePaths {
            recreate_dirs: vec![],
        });
        assert!(validate_selection(&[empty.clone(), regular.clone()], true).is_err());
        assert!(validate_selection(&[regular, empty], true).is_err());
        assert!(validate_selection(&[], true).is_err());
        for root in [
            r"C:\",
            r"\\server\share\cache",
            r"..\temp",
            r"D:\Cache\..\Users",
        ] {
            assert!(!is_local_subpath(Path::new(root)));
        }
        assert!(is_recent_file(None, SystemTime::now(), MIN_AGE_SECS));
        assert!(protected_root(Path::new(r"D:\Users\me\Documents")));
        assert!(is_excluded_path(Path::new(
            r"C:\Users\me\.gemini\tmp\project\chats\session.json"
        )));
    }

    #[test]
    #[ignore = "Read-only inventory of current machine; no cleaning, DISM or repair"]
    fn preview_all_cleanup_rules_on_current_machine() {
        let catalog = preset_catalog_skeleton();
        let report = scan_disk_cleanup(false);
        assert_eq!(catalog.items.len(), report.items.len());
        let mut ids = HashSet::new();
        let mut regular = (0u64, 0u64, 0u64);
        for item in &report.items {
            let spec = catalog.items.iter().find(|s| s.id == item.id).unwrap();
            assert_eq!(item.category, spec.category, "{}", item.id);
            assert!(ids.insert(&item.id));
            if let Some(target) = &item.target {
                if matches!(target.strategy, CleanStrategy::RecyclePaths { .. }) {
                    assert_eq!(item.file_count, target.files.len() as u64);
                    assert_eq!(
                        item.reclaimable_bytes,
                        target.files.iter().map(|f| f.stamp.size).sum::<u64>()
                    );
                    if item.actionable(false) {
                        regular.0 += 1;
                        regular.1 += item.file_count;
                        regular.2 += item.reclaimable_bytes;
                        println!(
                            "{} {} files {} bytes",
                            item.id, item.file_count, item.reclaimable_bytes
                        );
                    }
                }
            }
        }
        println!(
            "{} rules in {} ms | regular user file groups {} files {} bytes {}",
            ids.len(),
            report.scan_ms,
            regular.0,
            regular.1,
            regular.2
        );
    }

    #[test]
    #[ignore = "Read-only inventory of the current user's extra cache directories"]
    fn preview_extra_cache_rules_on_current_machine() {
        let ids: Vec<_> = EXTRA_CACHE_SPECS.iter().map(|s| s.0.to_owned()).collect();
        let report = scan_selected_disk_cleanup_with_progress(false, &ids, |_, _| {}, |_| {});
        assert_eq!(report.items.len(), ids.len());
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());
        println!("{} rules in {} ms", ids.len(), report.scan_ms);
        for item in report.items {
            if item.file_count > 0 {
                println!(
                    "{} {} files {} bytes",
                    item.id, item.file_count, item.reclaimable_bytes
                );
            }
        }
    }

    #[test]
    fn protects_critical_blacklisted_paths_and_databases() {
        assert!(is_excluded_path(Path::new(
            r"C:\ProgramData\Package Cache\foo.msi"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\ProgramData\NVIDIA\NGX\models"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Users\me\AppData\Local\Google\Chrome\User Data\Default\Cookies"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Users\me\AppData\Local\Microsoft\Edge\User Data\Default\Login Data"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Users\me\Documents\WeChat Files\wxid_1\Msg"
        )));
        assert!(is_excluded_path(Path::new(
            r"D:\SteamLibrary\steamapps\common\Game"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Windows\SoftwareDistribution\DataStore\DataStore.edb"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Windows\System32\kernel32.dll"
        )));
        assert!(!is_excluded_path(Path::new(
            r"C:\Windows\System32\DriverStore\Temp\stale.tmp"
        )));
        assert!(!is_excluded_path(Path::new(
            r"C:\Users\me\AppData\Local\Temp\old.tmp"
        )));
    }

    #[test]
    fn recent_write_guard_protects_last_10_minutes() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10_000);
        let fresh = Some(now - std::time::Duration::from_secs(120));
        let stale = Some(now - std::time::Duration::from_secs(601));
        assert!(is_recent_file(fresh, now, MIN_AGE_SECS));
        assert!(!is_recent_file(stale, now, MIN_AGE_SECS));
    }

    #[test]
    fn semver_and_wps_dedup_keep_strictly_newest_version() {
        let files = vec![
            (
                PathBuf::from("codex-command-runner-0.8.0-alpha.exe"),
                "codex-command-runner-0.8.0-alpha.exe".into(),
                50,
            ),
            (
                PathBuf::from("codex-command-runner-0.8.0.exe"),
                "codex-command-runner-0.8.0.exe".into(),
                40,
            ),
            (
                PathBuf::from("codex-command-runner-0.7.9.exe"),
                "codex-command-runner-0.7.9.exe".into(),
                30,
            ),
        ];
        let stale = dedup_semver_files(&files);
        assert!(!stale.contains(&PathBuf::from("codex-command-runner-0.8.0.exe")));
        assert_eq!(stale.len(), 2);

        let wps = vec![
            (PathBuf::from("addon_1.0.9"), "addon_1.0.9".into()),
            (PathBuf::from("addon_1.0.12"), "addon_1.0.12".into()),
        ];
        assert_eq!(
            dedup_wps_addon_dirs(&wps),
            vec![PathBuf::from("addon_1.0.9")]
        );
    }

    #[test]
    fn dism_parser_handles_sizes_and_localized_output() {
        let sample = "\
            Backups and Disabled Features : 420.5 MB\r\n\
            Cache and Temporary Data : 10.0 MB\r\n\
            Number of Reclaimable Packages : 3\r\n\
            Component Store Cleanup Recommended : Yes\r\n";
        let info = parse_dism_analyze_report(sample);
        assert!(info.recommended);
        assert_eq!(info.reclaimable_packages, 3);
        assert!(info.reclaimable_bytes > 430 * 1024 * 1024);

        assert!(parse_dism_recommend_cleanup("组件存储清理推荐 : 是\r\n"));
        assert!(!parse_dism_recommend_cleanup(
            "Component Store Cleanup Recommended : No\r\n"
        ));
        assert!(is_guid_temp_dirname(
            ".01234567-89ab-cdef-0123-456789abcdef"
        ));
        assert!(!is_guid_temp_dirname("ms-vscode.cpptools-1.2.3"));
    }

    #[test]
    fn pnputil_stale_selector_keeps_newest_date_and_bound_drivers() {
        let entries = vec![
            OemDriverEntry {
                oem_inf: "oem6.inf".into(),
                original_name: "voice.inf".into(),
                date_ymd: (2026, 10, 16),
                version: vec![1, 0, 4, 55794],
                version_raw: "10/16/2026 1.0.4.55794".into(),
            },
            OemDriverEntry {
                oem_inf: "oem111.inf".into(),
                original_name: "voice.inf".into(),
                date_ymd: (2026, 6, 16),
                version: vec![1, 0, 4, 7057],
                version_raw: "06/16/2026 1.0.4.7057".into(),
            },
            OemDriverEntry {
                oem_inf: "oem20.inf".into(),
                original_name: "bound.inf".into(),
                date_ymd: (2025, 1, 1),
                version: vec![1, 0],
                version_raw: "01/01/2025 1.0".into(),
            },
            OemDriverEntry {
                oem_inf: "oem21.inf".into(),
                original_name: "bound.inf".into(),
                date_ymd: (2026, 1, 1),
                version: vec![2, 0],
                version_raw: "01/01/2026 2.0".into(),
            },
        ];
        let mut bound = HashSet::new();
        bound.insert("oem20.inf".into());
        let stale = select_stale_oem_infs(&entries, &bound);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].oem_inf, "oem111.inf");
    }

    #[test]
    fn numeric_plugin_dedup_and_selective_scan_work() {
        let tmp = std::env::temp_dir().join(format!(
            "md_cleaner_test_{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(1)
        ));
        let v1 = tmp.join("7734");
        let v2 = tmp.join("8043");
        let v3_empty = tmp.join("9000");
        let _ = fs::create_dir_all(&v1);
        let _ = fs::create_dir_all(&v2);
        let _ = fs::create_dir_all(&v3_empty);
        let _ = fs::write(v1.join("a.dll"), b"old");
        let _ = fs::write(v2.join("a.dll"), b"new");
        let dirs = vec![
            (v1.clone(), "7734".into()),
            (v2.clone(), "8043".into()),
            (v3_empty.clone(), "9000".into()),
        ];
        let stale = dedup_numeric_plugin_dirs(&dirs);
        assert_eq!(stale, vec![v1.clone()]);
        let _ = fs::remove_dir_all(&tmp);

        let selected = vec!["win_uwp_temp".to_string()];
        let mut streamed = Vec::new();
        let report = scan_selected_disk_cleanup_with_progress(
            false,
            &selected,
            |_, _| {},
            |item| streamed.push(item.id.clone()),
        );
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].id, "win_uwp_temp");
        assert_eq!(streamed, vec!["win_uwp_temp".to_string()]);
    }
