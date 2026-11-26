use super::{
    DirAcc, Opts, Progress, ScanOut, SubdirEntry, finish_dir, make_file, unreadable_dir,
    update_progress,
};
use crate::tree::SmallStr;
use crate::windows::stat;
use rayon::prelude::*;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_dir(
    parent_path: Option<&Path>,
    path: Option<&Path>,
    name: SmallStr,
    depth: usize,
    keep_depth: usize,
    _need_path: bool,
    pre_stat: Option<(u64, i64, i64)>,
    root_dev: Option<u64>,
    opts: &Opts,
    prog: &Progress,
) -> Option<ScanOut> {
    let path = path.map(Path::to_path_buf).unwrap_or_else(|| {
        parent_path
            .expect("a child directory has a parent path")
            .join(&name)
    });
    let keep_node = depth <= keep_depth;
    let info = match stat(&path, parent_path.is_none()) {
        Ok(st) => st,
        Err(_) => {
            let (dev, mtime, usage) = pre_stat.map_or((None, 0, 0), |(d, m, u)| (Some(d), m, u));
            return Some(unreadable_dir(name, keep_node, dev, mtime, usage));
        }
    };
    if opts.no_cross && root_dev.is_some_and(|d| d != info.dev) {
        return None;
    }
    if !info.is_dir {
        return Some(unreadable_dir(
            name,
            keep_node,
            Some(info.dev),
            info.mtime,
            info.usage,
        ));
    }
    let rd = match fs::read_dir(&path) {
        Ok(rd) => rd,
        Err(_) => {
            return Some(unreadable_dir(
                name,
                keep_node,
                Some(info.dev),
                info.mtime,
                info.usage,
            ));
        }
    };
    let keep_children = depth < keep_depth;
    let mut children = Vec::new();
    let mut subdirs = Vec::new();
    let mut acc = DirAcc::new(Some(info.dev), info.mtime, info.usage);
    for entry in rd {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                acc.flag = '!';
                continue;
            }
        };
        let fname = entry.file_name();
        if opts.ignore.no_hidden {
            if fname.to_string_lossy().starts_with('.') {
                continue;
            }
            match entry.metadata() {
                Ok(md) if md.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0 => continue,
                Ok(_) => {}
                Err(_) => {
                    acc.flag = '!';
                    continue;
                }
            }
        }
        let entry_path = entry.path();
        if opts.ignore.has_path_rules() && opts.ignore.skip_path(&entry_path.to_string_lossy()) {
            continue;
        }
        let st = match stat(&entry_path, false) {
            Ok(st) => st,
            Err(_) => {
                acc.flag = '!';
                continue;
            }
        };
        if st.is_dir {
            subdirs.push(SubdirEntry {
                name: SmallStr::from(fname.as_os_str()),
                path: Some(entry_path),
                pre_stat: Some((st.dev, st.mtime, st.usage)),
            });
            acc.entry_count += 1;
        } else {
            acc.add_file(st.size, st.usage, st.mtime, st.nlink, st.ino);
            if keep_children {
                children.push(make_file(
                    SmallStr::from(fname.as_os_str()),
                    st.special,
                    st.size,
                    st.usage,
                    st.mtime,
                    st.nlink,
                    st.ino,
                ));
            }
        }
    }
    update_progress(&acc, Some(&path), prog);
    let my_dev = root_dev.or(Some(info.dev));
    let scan_sub = |s: SubdirEntry| {
        scan_dir(
            Some(&path),
            s.path.as_deref(),
            s.name,
            depth + 1,
            keep_depth,
            _need_path,
            s.pre_stat,
            my_dev,
            opts,
            prog,
        )
    };
    let subs = match subdirs.len() {
        0 => Vec::new(),
        1 => scan_sub(subdirs.pop().unwrap()).into_iter().collect(),
        _ => subdirs.into_par_iter().filter_map(scan_sub).collect(),
    };
    Some(finish_dir(
        name,
        info.usage,
        keep_node,
        keep_children,
        children,
        acc,
        subs,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ignore::Ignore;
    use crate::scan::scan;
    use std::ffi::OsString;
    use std::io::Write;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::PathBuf;

    fn test_dir(name: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rsdu-windows-{name}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn hardlinks_and_depth_pruning_keep_identical_totals() {
        let d = test_dir("links");
        fs::create_dir(d.join("a")).unwrap();
        fs::create_dir(d.join("b")).unwrap();
        fs::create_dir(d.join("empty")).unwrap();
        fs::write(d.join("a/file"), vec![1u8; 5000]).unwrap();
        fs::hard_link(d.join("a/file"), d.join("b/link")).unwrap();
        let root = scan(&d, &Opts::default(), &Progress::default());
        assert_eq!(root.flag(), ' ');
        assert_eq!(root.items(), 6);
        assert_eq!(root.size, 5000 + crate::tree::EMPTY_DIR_SIZE);
        let a = root.children().iter().find(|c| c.name == "a").unwrap();
        let b = root.children().iter().find(|c| c.name == "b").unwrap();
        let own = root.dir_ext().unwrap().own_usage
            + root
                .children()
                .iter()
                .map(|c| c.dir_ext().unwrap().own_usage)
                .sum::<i64>();
        assert_eq!(a.children()[0].flag(), 'H');
        assert_eq!(b.children()[0].flag(), 'H');
        assert_eq!(root.usage, own + a.children()[0].usage);
        for depth in [0, 1] {
            let pruned = scan(
                &d,
                &Opts {
                    max_depth: Some(depth),
                    ..Default::default()
                },
                &Progress::default(),
            );
            assert_eq!(
                (pruned.size, pruned.usage, pruned.items()),
                (root.size, root.usage, root.items())
            );
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn long_paths_and_unpaired_surrogates_remain_accessible() {
        let d = test_dir("names");
        let mut path = d.clone();
        for _ in 0..12 {
            path.push("a-long-directory-component");
        }
        fs::create_dir_all(&path).unwrap();
        let name = OsString::from_wide(&[b'f' as u16, 0xd800]);
        fs::write(path.join(&name), b"x").unwrap();
        let root = scan(&d, &Opts::default(), &Progress::default());
        assert_eq!((root.size, root.items()), (1, 14));
        let indices = vec![0; 12];
        let real = root.path_of(&indices, 0);
        assert_eq!(real.file_name().unwrap(), name);
        assert_eq!(fs::read(&real).unwrap(), b"x");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn exclusions_handle_native_paths_and_hidden_attributes() {
        let d = test_dir("ignore");
        fs::create_dir(d.join("skip")).unwrap();
        fs::write(d.join("skip/file"), b"ignored").unwrap();
        fs::write(d.join("visible"), b"x").unwrap();
        fs::write(d.join(".dot"), b"ignored").unwrap();
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN)
            .open(d.join("hidden"))
            .unwrap()
            .write_all(b"ignored")
            .unwrap();
        let opts = Opts {
            ignore: Ignore::new(
                &[d.join("skip").to_string_lossy().replace('\\', "/")],
                &[],
                true,
            )
            .unwrap(),
            ..Default::default()
        };
        let root = scan(&d, &opts, &Progress::default());
        assert_eq!(root.flag(), ' ');
        assert_eq!((root.size, root.items()), (1, 2));
        assert_eq!(root.children()[0].name, "visible");
        fs::remove_dir_all(&d).unwrap();
    }
}
