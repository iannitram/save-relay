// These integration cases use Unix symlink creation; Windows runners may lack symlink rights.
#[cfg(unix)]
mod unix {
    use save_relay::layout::Layout;
    use save_relay::local::LocalStore;
    use save_relay::manifest::Manifest;
    use save_relay::platform::AppDirs;
    use save_relay::remote::MemoryRemote;
    use save_relay::scan::{scan, scan_with_skipped_links};
    use save_relay::sync::{push, Game, Session};
    use save_relay::transfer::{commit_staged, stage_entry, upload_entry};
    use save_relay::Error;
    use std::fs;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl std::ops::Deref for TempDir {
        type Target = std::path::Path;

        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl AsRef<std::path::Path> for TempDir {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp(tag: &str) -> TempDir {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "save-relay-k4-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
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

    #[test]
    fn pull_refuses_link_in_parent_folder_and_writes_nothing_outside() {
        let saves = temp("parent");
        let outside = temp("outside-parent");
        fs::write(outside.join("file"), b"outside-original").unwrap();
        fs::write(saves.join("keep"), b"keep-original").unwrap();
        std::os::unix::fs::symlink(&outside, saves.join("folder")).unwrap();
        let source = temp("source-parent");
        fs::create_dir_all(source.join("folder")).unwrap();
        fs::write(source.join("folder").join("file"), b"remote").unwrap();
        let remote = MemoryRemote::new();
        let layout = Layout::new("root").unwrap();
        let set = scan(&source, &["**".into()], &[]).unwrap();
        upload_entry(&remote, &layout, "g", "e", &source, &set).unwrap();
        let local = scan(&saves, &["**".into()], &[]).unwrap();
        let error = stage_entry(&remote, &layout, "g", "e", &set, &saves, &local).unwrap_err();
        assert!(matches!(error, Error::Io(ref message) if message.contains("folder")));
        assert_eq!(fs::read(outside.join("file")).unwrap(), b"outside-original");
        assert!(!outside.join("file.save-relay-part").exists());
        assert_eq!(fs::read(saves.join("keep")).unwrap(), b"keep-original");
    }

    #[test]
    fn a_saves_folder_that_is_itself_a_link_still_syncs() {
        let real = temp("real-saves");
        let base = temp("link-root");
        let link = base.join("saves");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let source = temp("source-root");
        fs::write(source.join("save.sav"), b"remote").unwrap();
        let remote = MemoryRemote::new();
        let layout = Layout::new("root").unwrap();
        let set = scan(&source, &["**".into()], &[]).unwrap();
        upload_entry(&remote, &layout, "g", "e", &source, &set).unwrap();
        let local = scan(&link, &["**".into()], &[]).unwrap();
        let staged = stage_entry(&remote, &layout, "g", "e", &set, &link, &local).unwrap();
        commit_staged(staged).unwrap();
        assert_eq!(fs::read(real.join("save.sav")).unwrap(), b"remote");
        let (linked, links) = scan_with_skipped_links(&link, &["**".into()], &[]).unwrap();
        assert_eq!(linked.files.len(), 1);
        assert!(links.is_empty());
    }

    #[test]
    fn push_envelope_names_skipped_links() {
        let root = temp("push-envelope");
        let saves = root.join("saves");
        fs::create_dir_all(&saves).unwrap();
        let outside = temp("outside-envelope");
        fs::write(outside.join("secret"), b"secret").unwrap();
        fs::write(saves.join("good.sav"), b"good").unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), saves.join("file-link.sav")).unwrap();
        std::os::unix::fs::symlink(&outside, saves.join("folder-link")).unwrap();
        let manifest = Manifest::from_json(
            r#"{"format":1,"id":"fixture","name":"Fixture",
                "saves_from":"launcher","saves":{},
                "include":["**/*.sav"],"exclude":[]}"#,
        )
        .unwrap();
        let game = Game {
            manifest,
            saves_dir: saves,
        };
        let store = LocalStore::new(AppDirs {
            config: root.join("config"),
            data: root.join("data"),
        });
        let remote = MemoryRemote::new();
        let session = Session {
            remote: &remote,
            layout: Layout::new("save-relay").unwrap(),
            device: "test-device".into(),
            now: 1_793_476_260,
        };
        let report = push(&session, &game, &store, None).unwrap();
        assert!(report.sync.message.contains("file-link.sav"));
        assert!(report.sync.message.contains("folder-link"));
    }
}
