//! SSH 程序所有權：Windows 以 Job Object 管理整棵程序樹，Unix 以程序群組管理。

use std::path::Path;

/// 建立不顯示主控台視窗的指令
pub fn command(program: &Path) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// 建立通道用的 ssh 指令。Windows 以暫停狀態啟動，放進 Job 之後再以 [`resume`] 繼續，
/// 確保 ProxyJump／ProxyCommand 等子程序一定在 Job 內；Unix 的程序群組在 spawn 時即已建立。
pub fn tunnel_command(program: &Path) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut cmd = command(program);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000 | 0x0000_0004); // CREATE_NO_WINDOW | CREATE_SUSPENDED
    cmd
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::*;

    /// 每個通道一個 Job；關閉 handle（包含 App 異常結束）時系統會終止其中所有程序
    pub struct ProcGuard {
        job: HANDLE,
    }

    unsafe impl Send for ProcGuard {}
    unsafe impl Sync for ProcGuard {}

    impl ProcGuard {
        pub fn attach(child: &tokio::process::Child) -> std::io::Result<Self> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                let handle = child.raw_handle().unwrap_or(std::ptr::null_mut());
                if ok == 0 || handle.is_null() || AssignProcessToJobObject(job, handle as HANDLE) == 0 {
                    let e = std::io::Error::last_os_error();
                    CloseHandle(job);
                    return Err(e);
                }
                Ok(Self { job })
            }
        }

        pub fn id(&self) -> i32 {
            0
        }

        pub fn kill(&self) {
            unsafe {
                TerminateJobObject(self.job, 1);
            }
        }
    }

    impl Drop for ProcGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.job);
            }
        }
    }

    pub fn kill_group(_pgid: i32) {}

    /// 繼續執行以 CREATE_SUSPENDED 啟動的程序（恢復其所有執行緒）
    pub fn resume(child: &tokio::process::Child) -> std::io::Result<()> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        };
        use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

        let pid = child.id().ok_or_else(|| std::io::Error::other(crate::tr!("proc.exited")))?;
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error());
            }
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut resumed = 0;
            let mut ok = Thread32First(snap, &mut entry);
            while ok != 0 {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        if ResumeThread(thread) != u32::MAX {
                            resumed += 1;
                        }
                        CloseHandle(thread);
                    }
                }
                ok = Thread32Next(snap, &mut entry);
            }
            CloseHandle(snap);
            if resumed == 0 {
                return Err(std::io::Error::other("no thread resumed"));
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
mod imp {
    /// 以程序群組追蹤 ssh 及其 ProxyJump 子程序
    pub struct ProcGuard {
        pgid: i32,
    }

    impl ProcGuard {
        pub fn attach(child: &tokio::process::Child) -> std::io::Result<Self> {
            let pid = child.id().ok_or_else(|| std::io::Error::other(crate::tr!("proc.exited")))?;
            Ok(Self { pgid: pid as i32 })
        }

        pub fn id(&self) -> i32 {
            self.pgid
        }

        pub fn kill(&self) {
            kill_group(self.pgid);
        }
    }

    impl Drop for ProcGuard {
        fn drop(&mut self) {
            kill_group(self.pgid);
        }
    }

    pub fn resume(_child: &tokio::process::Child) -> std::io::Result<()> {
        Ok(())
    }

    pub fn kill_group(pgid: i32) {
        if pgid > 1 {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

pub use imp::*;

/// macOS：清理上次異常結束後殘留、且確認仍為 ssh 的程序群組
#[cfg(unix)]
pub fn cleanup_stale(pid_file: &Path) -> Vec<i32> {
    let mut killed = vec![];
    let Ok(text) = std::fs::read_to_string(pid_file) else { return killed };
    for pgid in text.lines().filter_map(|l| l.trim().parse::<i32>().ok()) {
        let out = std::process::Command::new("ps").args(["-o", "comm=", "-p", &pgid.to_string()]).output();
        if let Ok(out) = out {
            let comm = String::from_utf8_lossy(&out.stdout);
            if comm.trim().ends_with("ssh") {
                kill_group(pgid);
                killed.push(pgid);
            }
        }
    }
    let _ = std::fs::remove_file(pid_file);
    killed
}

#[cfg(windows)]
pub fn cleanup_stale(_pid_file: &Path) -> Vec<i32> {
    // Job Object 已保證 App 結束時終止所有受管理程序
    vec![]
}

/// 以系統 ANSI 字碼頁解碼（例如繁體中文 Windows 的 CP950）
#[cfg(windows)]
pub fn decode_system(bytes: &[u8]) -> String {
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_ACP};
    if bytes.is_empty() {
        return String::new();
    }
    unsafe {
        let len = MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), bytes.len() as i32, std::ptr::null_mut(), 0);
        if len <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; len as usize];
        MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), bytes.len() as i32, wide.as_mut_ptr(), len);
        String::from_utf16_lossy(&wide)
    }
}

#[cfg(unix)]
pub fn decode_system(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
