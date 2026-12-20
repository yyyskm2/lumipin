//! 每个会话独占一个暂存目录。只处理自己创建的文件，恢复时绝不扫删目录树。
use std::{
    fs,
    io::{self, ErrorKind, Read, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};
use windows::{
    core::HSTRING,
    Win32::{Storage::FileSystem::*, System::Com::CoCreateGuid},
};

pub(super) fn root() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("LumiPin")
        .join("Recordings")
}

pub(super) fn reserve() -> Result<PathBuf, String> {
    let root = root();
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let id = unsafe { CoCreateGuid() }.map_err(|e| e.to_string())?;
    let dir = root.join(format!("session-{id:?}"));
    fs::create_dir(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("recording.mp4"))
}
pub(super) fn available(path: &Path) -> windows::core::Result<u64> {
    let mut bytes = 0;
    unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(path.parent().unwrap_or(path).as_os_str()),
            Some(&mut bytes),
            None,
            None,
        )?;
    }
    Ok(bytes)
}
pub(super) fn discard(path: &Path) {
    if path.file_name() != Some("recording.mp4".as_ref()) {
        return;
    }
    if let Some(dir) = path.parent() {
        if dir.parent() != Some(root().as_path()) || !owned(dir) {
            return;
        }
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir(dir);
    }
}
fn owned(dir: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    let Some(name) = dir
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("session-"))
    else {
        return false;
    };
    name.len() == 36
        && name.chars().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
        && fs::symlink_metadata(dir)
            .is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
}
pub fn pending() -> Vec<PathBuf> {
    use std::os::windows::fs::MetadataExt;
    let mut files = Vec::new();
    if let Ok(items) = fs::read_dir(root()) {
        for item in items.flatten() {
            let dir = item.path();
            if !owned(&dir) {
                continue;
            }
            let path = dir.join("recording.mp4");
            if let Ok(m) = fs::symlink_metadata(&path) {
                if !m.is_file() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    continue;
                }
                if m.len() == 0 {
                    discard(&path)
                } else {
                    files.push(path)
                }
            } else {
                let _ = fs::remove_dir(dir);
            }
        }
    }
    files.sort_by_key(|p| std::cmp::Reverse(fs::metadata(p).and_then(|m| m.modified()).ok()));
    files
}

pub(super) fn default_name() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "LumiPin_{:04}{:02}{:02}_{:02}{:02}{:02}_{:03}.mp4",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}
#[derive(Default)]
pub(super) struct Transfer {
    pub cancelled: AtomicBool,
    pub percent: AtomicU32,
}
impl Transfer {
    pub fn progress(&self, done: u64, total: u64) {
        self.percent.fetch_max(
            (done.saturating_mul(100) / total.max(1)).min(99) as u32,
            Ordering::Relaxed,
        );
    }
    pub fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::other("导出已取消"));
        }
        Ok(())
    }
}

#[derive(PartialEq, Debug)]
struct Stamp {
    volume: u32,
    index: u64,
    written: u64,
    len: u64,
}
fn stamp(file: &fs::File) -> io::Result<Stamp> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(
            windows::Win32::Foundation::HANDLE(file.as_raw_handle()),
            &mut info,
        )
    }
    .map_err(io::Error::other)?;
    let pair = |hi: u32, lo: u32| (u64::from(hi) << 32) | u64::from(lo);
    let len = pair(info.nFileSizeHigh, info.nFileSizeLow);
    if len == 0
        || info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0)
            != 0
    {
        return Err(io::Error::other("视频文件为空或已被替换"));
    }
    Ok(Stamp {
        volume: info.dwVolumeSerialNumber,
        index: pair(info.nFileIndexHigh, info.nFileIndexLow),
        written: pair(
            info.ftLastWriteTime.dwHighDateTime,
            info.ftLastWriteTime.dwLowDateTime,
        ),
        len,
    })
}

#[derive(Debug)]
pub(super) struct Published {
    pub path: PathBuf,
    stamp: Stamp,
}
impl Published {
    pub fn pending_file(path: PathBuf) -> io::Result<Self> {
        let file = fs::File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&path)?;
        Ok(Self {
            path,
            stamp: stamp(&file)?,
        })
    }
    /// 仅允许删除刚才用户选中的受管原片，确认期间若文件被换掉则拒绝。
    pub fn delete_pending(self) -> io::Result<()> {
        let dir = self.path.parent().ok_or(ErrorKind::InvalidInput)?;
        if self.path.file_name() != Some("recording.mp4".as_ref())
            || dir.parent() != Some(root().as_path())
            || !owned(dir)
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let file = fs::File::options()
            .access_mode(DELETE.0 | FILE_READ_ATTRIBUTES.0)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&self.path)?;
        if stamp(&file)? != self.stamp {
            return Err(io::Error::other("文件已变化，请刷新后重试"));
        }
        let disposition = FILE_DISPOSITION_INFO {
            DeleteFile: true.into(),
        };
        unsafe {
            SetFileInformationByHandle(
                windows::Win32::Foundation::HANDLE(file.as_raw_handle()),
                FileDispositionInfo,
                std::ptr::from_ref(&disposition).cast(),
                std::mem::size_of_val(&disposition) as u32,
            )
        }
        .map_err(io::Error::other)?;
        drop(file);
        let _ = fs::remove_dir(dir);
        Ok(())
    }
    /// 检查时拒绝并发写入和替换，调用方持有句柄直到复制、拖放或清理完成。
    pub fn verified(&self) -> Option<fs::File> {
        let file = fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&self.path)
            .ok()?;
        (stamp(&file).ok()? == self.stamp).then_some(file)
    }
}
pub(super) fn publish(
    temp: &Path,
    dst: &Path,
    overwrite: bool,
    transfer: &Transfer,
) -> io::Result<Published> {
    let file = fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(temp)?;
    let stamp = stamp(&file)?;
    transfer.check()?;
    let flags = if overwrite {
        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
    } else {
        MOVEFILE_WRITE_THROUGH
    };
    unsafe {
        MoveFileExW(
            &HSTRING::from(temp.as_os_str()),
            &HSTRING::from(dst.as_os_str()),
            flags,
        )
    }
    .map_err(io::Error::other)?;
    Ok(Published {
        path: dst.to_owned(),
        stamp,
    })
}
pub(super) fn check_space(path: &Path, required: u64) -> io::Result<()> {
    if available(path).map_err(io::Error::other)? < required {
        return Err(io::Error::other(format!(
            "保存盘空间不足，至少需要 {} MiB",
            required.div_ceil(1024 * 1024)
        )));
    }
    Ok(())
}
pub(super) fn save(
    src: &Path,
    dst: &Path,
    overwrite: bool,
    transfer: &Transfer,
) -> io::Result<Published> {
    transfer.check()?;
    let folder = dst.parent().ok_or(ErrorKind::InvalidInput)?;
    fs::create_dir_all(folder)?;
    // 暂存目录永远不能充当成片目录。
    if let Ok(staging) = root().canonicalize() {
        if folder.canonicalize()?.starts_with(staging) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "请选择暂存目录以外的位置",
            ));
        }
    }
    let temp = folder.join(format!(
        ".lumipin-{:?}.part",
        unsafe { CoCreateGuid() }.map_err(io::Error::other)?
    ));
    let mut input = fs::File::open(src)?;
    let len = input.metadata()?.len();
    check_space(dst, len)?;
    let output = fs::File::create_new(&temp)?;
    let result = (|| {
        let mut output = output;
        let mut buffer = vec![0; 256 * 1024];
        let mut copied = 0;
        loop {
            transfer.check()?;
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            output.write_all(&buffer[..n])?;
            copied += n as u64;
            transfer.progress(copied, len);
        }
        if len == 0 || copied != len {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        output.sync_all()?;
        drop(output);
        publish(&temp, dst, overwrite, transfer)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[test]
fn cleanup_checks_identity_and_only_deletes_selected_file() {
    let path = reserve().unwrap();
    let sibling = path.with_file_name("keep.txt");
    fs::write(&path, b"old").unwrap();
    fs::write(&sibling, b"keep").unwrap();
    let old = Published::pending_file(path.clone()).unwrap();
    fs::write(&path, b"changed").unwrap();
    assert!(old.delete_pending().is_err());
    assert_eq!(fs::read(&path).unwrap(), b"changed");
    Published::pending_file(path.clone())
        .unwrap()
        .delete_pending()
        .unwrap();
    assert!(!path.exists());
    assert_eq!(fs::read(&sibling).unwrap(), b"keep");
    fs::remove_file(sibling).unwrap();
    fs::remove_dir(path.parent().unwrap()).unwrap();
}
#[test]
fn failed_publish_preserves_both_files() {
    let dir = std::env::temp_dir().join(format!(
        "lumipin-record-test-{:?}",
        unsafe { CoCreateGuid() }.unwrap()
    ));
    fs::create_dir(&dir).unwrap();
    let (src, dst) = (dir.join("源.mp4"), dir.join("成片.mp4"));
    fs::write(&src, b"source").unwrap();
    fs::write(&dst, b"prior").unwrap();
    let job = Transfer::default();
    assert!(save(&src, &dst, false, &job).is_err());
    assert_eq!(fs::read(&src).unwrap(), b"source");
    assert_eq!(fs::read(&dst).unwrap(), b"prior");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    let saved = save(&src, &dst, true, &job).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"source");
    assert!(Published::pending_file(dst.clone())
        .unwrap()
        .delete_pending()
        .is_err());
    assert!(saved.verified().is_some());
    let locked = fs::File::options()
        .write(true)
        .share_mode(0)
        .open(&dst)
        .unwrap();
    assert!(saved.verified().is_none());
    drop(locked);
    assert!(saved.verified().is_some());
    let replacement = dir.join("替代.mp4");
    fs::write(&replacement, b"second").unwrap();
    fs::rename(&replacement, &dst).unwrap();
    assert!(saved.verified().is_none());
    let saved = save(&src, &dst, true, &job).unwrap();
    fs::write(&dst, []).unwrap();
    assert!(saved.verified().is_none());
    job.cancelled.store(true, Ordering::Release);
    assert!(save(&src, &dst, true, &job).is_err());
    assert_eq!(fs::metadata(&dst).unwrap().len(), 0);
    assert_eq!(fs::read(&src).unwrap(), b"source");
    fs::remove_file(src).unwrap();
    fs::remove_file(&dst).unwrap();
    assert!(saved.verified().is_none());
    fs::remove_dir(dir).unwrap();
}
