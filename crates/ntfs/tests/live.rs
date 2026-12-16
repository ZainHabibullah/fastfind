//! End-to-end live update test on a real volume.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code

#[cfg(windows)]
mod windows_only {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use fastfind_core::{search, LivePolicy, LiveVolume, Mode, Query, SearchOptions, Updater};
    use fastfind_ntfs::{scan_volume, UsnFeed};

    const LIMIT: Duration = Duration::from_secs(1);

    /// Paths of entries matching `q`, lower-cased.
    fn find(live: &LiveVolume, q: &str) -> Vec<String> {
        let snap = live.snapshot();
        let q = Query::parse(q, Mode::Substring, false).unwrap();
        let r = search(&[&snap], &q, &SearchOptions::default());
        r.hits
            .iter()
            .map(|h| snap.path(h.idx).to_lowercase())
            .collect()
    }

    /// Polls until `ok` holds; returns how long it took (panics after 5 s).
    fn wait(what: &str, mut ok: impl FnMut() -> bool) -> Duration {
        let t = Instant::now();
        while !ok() {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "{what}: not visible after 5 s"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let d = t.elapsed();
        eprintln!("{what}: visible after {:.0} ms", d.as_secs_f64() * 1000.0);
        d
    }

    fn display(p: &Path) -> String {
        let s = std::fs::canonicalize(p).unwrap().display().to_string();
        s.trim_start_matches(r"\\?\").to_lowercase()
    }

    /// Requires admin (elevated terminal): scans the volume holding %TEMP%,
    /// keeps it live from the USN journal, and checks that a create, rename,
    /// folder rename and delete inside a fresh temp directory show up in
    /// search within 1 s. Writes only inside that temp directory and does not
    /// touch the saved index.
    #[test]
    #[ignore = "requires admin"]
    fn create_rename_delete_visible_within_one_second() {
        let tmp = tempfile::tempdir().unwrap();
        let drive = display(tmp.path()).chars().next().unwrap();
        let t = Instant::now();
        let (ix, _) = scan_volume(drive).unwrap();
        eprintln!(
            "scanned {drive}: {} entries in {:.2} s",
            ix.len(),
            t.elapsed().as_secs_f64()
        );
        let feed = UsnFeed::open(ix.meta()).unwrap();
        let live = LiveVolume::start(Updater::new(ix, feed), LivePolicy::default(), |_| {});
        let tag = format!(
            "fflive{}x{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        );
        let mut worst = Duration::ZERO;

        // Create.
        let a = tmp.path().join(format!("{tag}_created.txt"));
        std::fs::write(&a, b"x").unwrap();
        let want = display(&a);
        worst = worst.max(wait("create", || {
            find(&live, &format!("{tag}_created")) == [want.clone()]
        }));

        // Rename.
        let b = tmp.path().join(format!("{tag}_renamed.txt"));
        std::fs::rename(&a, &b).unwrap();
        let want = display(&b);
        worst = worst.max(wait("rename", || find(&live, &tag) == [want.clone()]));

        // Folder with a file, then rename the folder: the file's path changes.
        let d = tmp.path().join(format!("{tag}_dir"));
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join(format!("{tag}_inner.txt")), b"y").unwrap();
        worst = worst.max(wait("folder + file create", || {
            find(&live, &format!("{tag}_inner")).len() == 1
        }));
        let d2 = tmp.path().join(format!("{tag}_moved"));
        std::fs::rename(&d, &d2).unwrap();
        let want = display(&d2.join(format!("{tag}_inner.txt")));
        worst = worst.max(wait("folder rename (path query)", || {
            find(&live, &format!("{tag}_moved\\{tag}_inner")) == [want.clone()]
        }));

        // Delete.
        std::fs::remove_file(&b).unwrap();
        worst = worst.max(wait("delete", || {
            find(&live, &format!("{tag}_renamed")).is_empty()
        }));

        let st = live.status();
        eprintln!(
            "worst {:.0} ms; {} records, {} changes, {} publishes",
            worst.as_secs_f64() * 1000.0,
            st.records,
            st.applied,
            st.publishes
        );
        live.stop().unwrap();
        assert!(
            worst <= LIMIT,
            "worst visibility {worst:?} exceeds {LIMIT:?}"
        );
    }
    /// Requires admin (elevated terminal): a file with several hard links is
    /// found under every name after a scan, and stays right when links are
    /// added, removed and renamed and when the file is deleted. Writes only
    /// inside a fresh temp directory and does not touch the saved index.
    #[test]
    #[ignore = "requires admin"]
    fn hard_links_are_listed_and_follow_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let drive = display(tmp.path()).chars().next().unwrap();
        let tag = format!(
            "ffhl{}x{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        );
        let sub = tmp.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let one = tmp.path().join(format!("{tag}_one.txt"));
        let two = tmp.path().join(format!("{tag}_two.txt"));
        let three = sub.join(format!("{tag}_three.txt"));
        std::fs::write(&one, b"x").unwrap();
        std::fs::hard_link(&one, &two).unwrap();
        std::fs::hard_link(&one, &three).unwrap();
        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };
        let want = |paths: &[&Path]| sorted(paths.iter().map(|p| display(p)).collect());

        let (ix, report) = scan_volume(drive).unwrap();
        let links = report.links.expect("link scan");
        eprintln!(
            "scanned {drive}: {} entries, {} extra link names; link scan {} records in {:.2} s on {} threads",
            ix.len(),
            ix.link_count(),
            links.records,
            links.time.as_secs_f64(),
            links.threads
        );
        let feed = UsnFeed::open(ix.meta()).unwrap();
        let live = LiveVolume::start(Updater::new(ix, feed), LivePolicy::default(), |_| {});
        assert_eq!(
            sorted(find(&live, &tag)),
            want(&[&one, &two, &three]),
            "every name is listed after the scan"
        );

        // Add a link.
        let four = sub.join(format!("{tag}_four.txt"));
        std::fs::hard_link(&two, &four).unwrap();
        let w = want(&[&one, &two, &three, &four]);
        wait("link added", || sorted(find(&live, &tag)) == w);

        // Remove one name; the file and its other names stay.
        std::fs::remove_file(&two).unwrap();
        let w = want(&[&one, &three, &four]);
        wait("link removed", || sorted(find(&live, &tag)) == w);

        // Rename one name, then write through another: nothing else moves.
        let five = tmp.path().join(format!("{tag}_five.txt"));
        std::fs::rename(&three, &five).unwrap();
        std::fs::write(&four, b"changed").unwrap();
        let w = want(&[&one, &four, &five]);
        wait("link renamed", || sorted(find(&live, &tag)) == w);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(sorted(find(&live, &tag)), w, "stable after the write");

        // Remove the first name (the index promotes another), then the rest.
        std::fs::remove_file(&one).unwrap();
        let w = want(&[&four, &five]);
        wait("first name removed", || sorted(find(&live, &tag)) == w);
        std::fs::remove_file(&four).unwrap();
        std::fs::remove_file(&five).unwrap();
        wait("file deleted", || find(&live, &tag).is_empty());
        live.stop().unwrap();
    }
}
