use crate::tree::Inode;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE, FILE_ATTRIBUTE_TAG_INFO,
    FILE_COMPRESSION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    FILE_INFO_BY_HANDLE_CLASS, FILE_READ_ATTRIBUTES, FILE_STANDARD_INFO, FileAttributeTagInfo,
    FileCompressionInfo, FileIdInfo, FileStandardInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx, SECURITY_IDENTIFICATION,
};

pub struct Stat {
    pub dev: u64,
    pub ino: Inode,
    pub size: i64,
    pub usage: i64,
    pub mtime: i64,
    pub nlink: u64,
    pub is_dir: bool,
    pub special: bool,
    pub attributes: u32,
}

/// `T` must be the Win32 structure corresponding to `class`.
unsafe fn file_info<T>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut info = MaybeUninit::<T>::uninit();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            info.as_mut_ptr().cast(),
            size_of::<T>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

pub fn stat(path: &Path, follow: bool) -> io::Result<Stat> {
    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if follow {
            0
        } else {
            FILE_FLAG_OPEN_REPARSE_POINT
        };
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(flags)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)?;
    let mut basic = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // The handle stays live and every buffer matches its requested information class.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), basic.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let basic = unsafe { basic.assume_init() };
    let standard = unsafe { file_info::<FILE_STANDARD_INFO>(&file, FileStandardInfo)? };
    let (dev, ino) = match unsafe { file_info::<FILE_ID_INFO>(&file, FileIdInfo) } {
        Ok(id) => (
            id.VolumeSerialNumber,
            u128::from_le_bytes(id.FileId.Identifier),
        ),
        Err(e)
            if standard.NumberOfLinks <= 1
                && matches!(
                    e.raw_os_error().map(|n| n as u32),
                    Some(ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
                ) =>
        {
            // A full ID is required for hardlinks; single-link files need no deduplication.
            (
                u64::from(basic.dwVolumeSerialNumber),
                u128::from(basic.nFileIndexHigh) << 32 | u128::from(basic.nFileIndexLow),
            )
        }
        Err(e) => return Err(e),
    };
    let mut usage = standard.AllocationSize;
    if !standard.Directory
        && basic.dwFileAttributes & (FILE_ATTRIBUTE_COMPRESSED | FILE_ATTRIBUTE_SPARSE_FILE) != 0
    {
        usage = unsafe { file_info::<FILE_COMPRESSION_INFO>(&file, FileCompressionInfo)? }
            .CompressedFileSize;
    }
    let special = if basic.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        let tag = unsafe { file_info::<FILE_ATTRIBUTE_TAG_INFO>(&file, FileAttributeTagInfo)? };
        // Name-surrogate reparse points (including junctions) redirect to another object.
        tag.ReparseTag & 0x2000_0000 != 0
    } else {
        false
    };
    if usage < 0 || standard.EndOfFile < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "negative file size returned by Windows",
        ));
    }
    let time = u64::from(basic.ftLastWriteTime.dwHighDateTime) << 32
        | u64::from(basic.ftLastWriteTime.dwLowDateTime);
    Ok(Stat {
        dev,
        ino,
        size: standard.EndOfFile,
        usage,
        mtime: (time / 10_000_000) as i64 - 11_644_473_600,
        nlink: u64::from(standard.NumberOfLinks),
        is_dir: basic.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 && !special,
        special,
        attributes: basic.dwFileAttributes,
    })
}
