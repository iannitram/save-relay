// These integration cases use Unix symlink creation; Windows runners may lack symlink rights.
#[cfg(unix)]
mod unix {
    use save_relay::layout::Layout;
    use save_relay::remote::MemoryRemote;
    use save_relay::scan::{scan, scan_with_skipped_links};
    use save_relay::transfer::{stage_entry, upload_entry};
    use save_relay::Error;
    use std::fs;
    use std::path::PathBuf;

    fn temp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("save-relay-k4-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn upload_skips_and_names_file_and_folder_links() {
        let saves = temp("upload");
        let outside = temp("outside");
        fs::write(outside.join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), saves.join("file-link")).unwrap();
        std::os::unix::fs::symlink(&outside, saves.join("folder-link")).unwrap();
        fs::write(saves.join("good"), b"good").unwrap();
        let (set, links) = scan_with_skipped_links(&saves, &["**".into()], &[]).unwrap();
        assert_eq!(links, vec!["file-link", "folder-link"]);
        let remote = MemoryRemote::new();
        upload_entry(
            &remote,
            &Layout::new("root").unwrap(),
            "g",
            "e",
            &saves,
            &set,
        )
        .unwrap();
        assert_eq!(scan(&saves, &["**".into()], &[]).unwrap().files.len(), 1);
    }

    #[test]
    fn pull_refuses_link_target_and_leaves_outside_and_local_files_unchanged() {
        let saves = temp("pull");
        let outside = temp("outside-pull");
        fs::write(outside.join("target"), b"outside-original").unwrap();
        fs::write(saves.join("keep"), b"keep-original").unwrap();
        std::os::unix::fs::symlink(outside.join("target"), saves.join("linked")).unwrap();
        let remote = MemoryRemote::new();
        let layout = Layout::new("root").unwrap();
        let source = temp("source");
        fs::write(source.join("linked"), b"remote").unwrap();
        let set = scan(&source, &["**".into()], &[]).unwrap();
        upload_entry(&remote, &layout, "g", "e", &source, &set).unwrap();
        let error = stage_entry(
            &remote,
            &layout,
            "g",
            "e",
            &set,
            &saves,
            &scan(&saves, &["**".into()], &[]).unwrap(),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Io(ref message) if message.contains("linked")));
        assert_eq!(
            fs::read(outside.join("target")).unwrap(),
            b"outside-original"
        );
        assert_eq!(fs::read(saves.join("keep")).unwrap(), b"keep-original");
    }
}
