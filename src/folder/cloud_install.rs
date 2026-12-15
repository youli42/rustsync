//! A complete, verified replacement is already staged. Remove only the
//! unmodified placeholder for this exact path, via the same exclusive handle.
use anyhow::{Result, ensure};
use std::{
    io,
    mem::{offset_of, size_of_val},
    os::windows::ffi::OsStrExt,
    path::Path,
};
use windows_sys::Win32::{
    Foundation::HANDLE,
    Storage::{CloudFilters::*, FileSystem::*},
};

struct Guard(HANDLE);
impl Drop for Guard {
    fn drop(&mut self) {
        unsafe { CfCloseHandle(self.0) }
    }
}

pub(super) fn retire(path: &Path, relative: &str) -> Result<()> {
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut raw = std::ptr::null_mut();
    // SAFETY: the path is terminated, the aligned buffer and output lengths
    // remain live for the synchronous calls, and the guard owns the oplock.
    unsafe {
        let hr = CfOpenFileWithOplock(
            wide.as_ptr(),
            CF_OPEN_FILE_FLAG_EXCLUSIVE | CF_OPEN_FILE_FLAG_DELETE_ACCESS,
            &mut raw,
        );
        ensure!(hr >= 0, "云文件正在使用，稍后重试 ({hr:#x})");
        let handle = Guard(raw);
        let mut buf = [0u64; 540];
        let mut len = 0;
        let hr = CfGetPlaceholderInfo(
            handle.0,
            CF_PLACEHOLDER_INFO_STANDARD,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut len,
        );
        let offset = offset_of!(CF_PLACEHOLDER_STANDARD_INFO, FileIdentity);
        ensure!(
            hr >= 0 && len as usize >= offset + 64,
            "无法确认占位文件身份"
        );
        let info = buf.as_ptr().cast::<CF_PLACEHOLDER_STANDARD_INFO>().read();
        let key = buf
            .as_ptr()
            .cast::<u8>()
            .add(offset)
            .cast::<[u8; 32]>()
            .read_unaligned();
        ensure!(
            info.FileIdentityLength == 64
                && key == *blake3::hash(relative.as_bytes()).as_bytes()
                && info.InSyncState == CF_IN_SYNC_STATE_IN_SYNC
                && info.ModifiedDataSize == 0,
            "占位文件已修改或移动，保留本地内容"
        );
        let disposition = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE,
        };
        if SetFileInformationByHandle(
            CfGetWin32HandleFromProtectedHandle(handle.0),
            FileDispositionInfoEx,
            (&raw const disposition).cast(),
            size_of_val(&disposition) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}
