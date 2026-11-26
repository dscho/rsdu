pub struct Device {
    pub name: String,
    pub mount: String,
    pub size: i64,
    /// Blocks in use (reserved-for-root blocks count as used, like `df`).
    pub used: i64,
    /// Blocks available to unprivileged users.
    pub free: i64,
}

/// Mounted block/zfs/nfs filesystems from /proc/self/mountinfo (snap mounts skipped).
#[cfg(target_os = "linux")]
pub fn list() -> std::io::Result<Vec<Device>> {
    let text = std::fs::read_to_string("/proc/self/mountinfo")?;
    let mut out = Vec::new();
    for line in text.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        let Some(sep) = p.iter().position(|x| *x == "-") else {
            continue;
        };
        if sep < 6 || p.len() < sep + 3 {
            continue;
        }
        let (fstype, name, mount) = (p[sep + 1], p[sep + 2], unescape(p[4]));
        if mount.contains("/snap/")
            || !(name.starts_with("/dev") || ["zfs", "nfs", "nfs4"].contains(&fstype))
        {
            continue;
        }
        let Ok(st) = rustix::fs::statvfs(mount.as_str()) else {
            continue;
        };
        let bs = st.f_frsize as i64;
        out.push(Device {
            name: name.into(),
            mount,
            size: bs * st.f_blocks as i64,
            used: bs * (st.f_blocks as i64 - st.f_bfree as i64),
            free: bs * st.f_bavail as i64,
        });
    }
    Ok(out)
}

/// Assigned Windows drive letters, with capacity and free space visible to the caller.
#[cfg(windows)]
pub fn list() -> std::io::Result<Vec<Device>> {
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetLogicalDrives};
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut out = Vec::new();
    for letter in b'A'..=b'Z' {
        if mask & (1 << (letter - b'A')) == 0 {
            continue;
        }
        let name = format!("{}:", char::from(letter));
        let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
        let (mut free, mut size) = (0u64, 0u64);
        // The NUL-terminated root and both output buffers stay live for the call.
        if unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut free, &mut size, std::ptr::null_mut()) }
            == 0
        {
            let e = std::io::Error::last_os_error();
            return Err(std::io::Error::new(
                e.kind(),
                format!("cannot read {name}\\: {e}"),
            ));
        }
        out.push(from_space(name, size, free)?);
    }
    Ok(out)
}

#[cfg(windows)]
fn from_space(name: String, size: u64, free: u64) -> std::io::Result<Device> {
    if size > i64::MAX as u64 || free > size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid disk space returned for {name}\\"),
        ));
    }
    Ok(Device {
        mount: format!("{name}\\"),
        name,
        size: size as i64,
        used: (size - free) as i64,
        free: free as i64,
    })
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn list() -> std::io::Result<Vec<Device>> {
    Err(std::io::Error::other(
        "device listing is only supported on Linux and Windows",
    ))
}

/// mountinfo escapes space, tab, newline and backslash as `\NNN` (octal).
#[cfg(any(target_os = "linux", test))]
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') as u32 * 64
                + (b[i + 2] - b'0') as u32 * 8
                + (b[i + 3] - b'0') as u32;
            out.push(v as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::unescape;

    #[test]
    fn decodes_octal_escapes() {
        assert_eq!(unescape("/mnt/my\\040disk"), "/mnt/my disk");
        assert_eq!(unescape("/a\\011b\\134c"), "/a\tb\\c");
        assert_eq!(unescape("/plain"), "/plain");
        assert_eq!(unescape("/trail\\04"), "/trail\\04");
    }

    #[cfg(windows)]
    #[test]
    fn space_accounting_preserves_64_bit_values() {
        let size = 8u64 << 40;
        let free = 3u64 << 40;
        let d = super::from_space("C:".into(), size, free).unwrap();
        assert_eq!(
            (d.size, d.used, d.free),
            (8i64 << 40, 5i64 << 40, 3i64 << 40)
        );
        assert_eq!(d.mount, "C:\\");
    }

    #[cfg(windows)]
    #[test]
    fn invalid_disk_space_is_rejected() {
        for (size, free) in [(10, 11), (i64::MAX as u64 + 1, 0)] {
            let e = super::from_space("C:".into(), size, free).err().unwrap();
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
            assert!(e.to_string().contains("C:\\"));
        }
        let d = super::from_space("C:".into(), i64::MAX as u64, i64::MAX as u64).unwrap();
        assert_eq!((d.size, d.used, d.free), (i64::MAX, 0, i64::MAX));
    }
}
