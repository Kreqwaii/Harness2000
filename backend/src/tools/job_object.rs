use base64::Engine as _;
use std::path::{Path, PathBuf};

/// Process creation flag to suppress spawning a visible console window on Windows.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const PS_UTF8_PRELUDE: &str = "$ProgressPreference = 'SilentlyContinue'; $utf8 = [System.Text.UTF8Encoding]::new($false); [Console]::InputEncoding = $utf8; [Console]::OutputEncoding = $utf8; $OutputEncoding = $utf8; $env:PYTHONIOENCODING = 'utf-8'; $env:PYTHONUTF8 = '1';\n";

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::path::Path;
    use std::ptr::null;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, GetExitCodeProcess, WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB,
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
    };

    /// RAII wrapper around a Windows Job Object configured with KILL_ON_JOB_CLOSE.
    pub struct WindowsJobObject {
        handle: HANDLE,
    }

    unsafe impl Send for WindowsJobObject {}
    unsafe impl Sync for WindowsJobObject {}

    impl WindowsJobObject {
        /// Creates a new Job Object that kills all assigned processes when closed.
        pub fn new() -> Result<Self, String> {
            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle == 0 || handle == INVALID_HANDLE_VALUE {
                return Err(format!(
                    "CreateJobObjectW failed: {}",
                    io::Error::last_os_error()
                ));
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            // Only KILL_ON_JOB_CLOSE is set; BREAKAWAY_OK is omitted so child processes cannot escape.
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    CloseHandle(handle);
                }
                return Err(format!("SetInformationJobObject failed: {err}"));
            }

            Ok(Self { handle })
        }

        /// Assigns a running process handle to this Job Object.
        pub fn assign_process(&self, raw_handle: *mut c_void) -> Result<(), String> {
            if raw_handle.is_null() {
                return Err("Cannot assign null process handle to job object".to_string());
            }

            let ok = unsafe { AssignProcessToJobObject(self.handle, raw_handle as HANDLE) };
            if ok == 0 {
                return Err(format!(
                    "AssignProcessToJobObject failed: {}",
                    io::Error::last_os_error()
                ));
            }

            Ok(())
        }

        /// Terminates every process currently assigned to this Job Object.
        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for WindowsJobObject {
        fn drop(&mut self) {
            if self.handle != 0 && self.handle != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    /// Handle wrapper for a detached Windows process spawned outside any Job Object.
    /// Dropping this handle closes OS handles WITHOUT terminating the process.
    pub struct DetachedProcess {
        process_handle: HANDLE,
        thread_handle: HANDLE,
        pid: u32,
    }

    impl DetachedProcess {
        pub fn pid(&self) -> u32 {
            self.pid
        }

        pub fn try_wait_exit(&mut self) -> Result<Option<i32>, String> {
            let wait = unsafe { WaitForSingleObject(self.process_handle, 0) };
            if wait == WAIT_TIMEOUT {
                return Ok(None);
            }
            if wait != WAIT_OBJECT_0 {
                return Err(format!(
                    "WaitForSingleObject failed for detached process: {}",
                    io::Error::last_os_error()
                ));
            }

            let mut code: u32 = 0;
            let ok = unsafe { GetExitCodeProcess(self.process_handle, &mut code) };
            if ok == 0 {
                return Err(format!(
                    "GetExitCodeProcess failed for detached process: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(Some(code as i32))
        }

        pub fn close(mut self) {
            self.close_handles();
        }

        fn close_handles(&mut self) {
            if self.process_handle != 0 && self.process_handle != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.process_handle);
                }
                self.process_handle = 0;
            }
            if self.thread_handle != 0 && self.thread_handle != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.thread_handle);
                }
                self.thread_handle = 0;
            }
        }
    }

    impl Drop for DetachedProcess {
        fn drop(&mut self) {
            self.close_handles();
        }
    }

    /// Spawns `powershell.exe` detached from any Job Object with `Winsta0\Default` desktop access
    /// and zero inherited handles so GUI apps and background daemons survive after return.
    pub fn spawn_detached_powershell(
        resolved_cwd: &Path,
        command_expr: &str,
    ) -> Result<DetachedProcess, String> {
        let quoted_expr = super::quote_windows_arg(command_expr);
        let cmdline = format!(
            "powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command {quoted_expr}"
        );
        let mut cmdline_wide: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();

        let cwd_clean = super::strip_verbatim_prefix(resolved_cwd);
        let cwd_wide: Vec<u16> = cwd_clean
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let mut desktop_wide: Vec<u16> = "Winsta0\\Default\0".encode_utf16().collect();

        let mut si: STARTUPINFOW = unsafe { zeroed() };
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop_wide.as_mut_ptr();

        let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };

        let base_flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        let breakaway_flags = base_flags | CREATE_BREAKAWAY_FROM_JOB;

        let mut ok = unsafe {
            CreateProcessW(
                null(),
                cmdline_wide.as_mut_ptr(),
                null(),
                null(),
                0,
                breakaway_flags,
                null(),
                cwd_wide.as_ptr(),
                &si,
                &mut pi,
            )
        };

        if ok == 0 && unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            // Parent job forbids breakaway; retry without CREATE_BREAKAWAY_FROM_JOB.
            let mut retry_cmdline_wide: Vec<u16> =
                cmdline.encode_utf16().chain(std::iter::once(0)).collect();
            pi = unsafe { zeroed() };
            ok = unsafe {
                CreateProcessW(
                    null(),
                    retry_cmdline_wide.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    base_flags,
                    null(),
                    cwd_wide.as_ptr(),
                    &si,
                    &mut pi,
                )
            };
        }

        if ok == 0 {
            return Err(format!(
                "CreateProcessW failed for detached powershell.exe: {}",
                io::Error::last_os_error()
            ));
        }

        Ok(DetachedProcess {
            process_handle: pi.hProcess,
            thread_handle: pi.hThread,
            pid: pi.dwProcessId,
        })
    }
}

#[cfg(not(windows))]
mod imp {
    use std::ffi::c_void;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};

    /// Cross-platform no-op stub for non-Windows compilation checks.
    pub struct WindowsJobObject {
        _private: (),
    }

    unsafe impl Send for WindowsJobObject {}
    unsafe impl Sync for WindowsJobObject {}

    impl WindowsJobObject {
        pub fn new() -> Result<Self, String> {
            Ok(Self { _private: () })
        }

        pub fn assign_process(&self, _raw_handle: *mut c_void) -> Result<(), String> {
            Ok(())
        }

        pub fn terminate(&self) {}
    }

    impl Drop for WindowsJobObject {
        fn drop(&mut self) {}
    }

    pub struct DetachedProcess {
        child: Child,
    }

    impl DetachedProcess {
        pub fn pid(&self) -> u32 {
            self.child.id()
        }

        pub fn try_wait_exit(&mut self) -> Result<Option<i32>, String> {
            match self.child.try_wait() {
                Ok(Some(status)) => Ok(Some(status.code().unwrap_or(-1))),
                Ok(None) => Ok(None),
                Err(err) => Err(format!("Failed checking detached process status: {err}")),
            }
        }

        pub fn close(self) {}
    }

    pub fn spawn_detached_powershell(
        resolved_cwd: &Path,
        command_expr: &str,
    ) -> Result<DetachedProcess, String> {
        let child = Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                command_expr,
            ])
            .current_dir(resolved_cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("Failed to spawn detached powershell.exe: {err}"))?;
        Ok(DetachedProcess { child })
    }
}

pub use imp::{spawn_detached_powershell, WindowsJobObject};

#[cfg(any(windows, test))]
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"'))
    {
        return arg.to_string();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// Encodes a PowerShell script as Base64 UTF-16LE with UTF-8 console encoding setup prepended.
#[cfg(test)]
pub fn encode_powershell_utf8_command(script: &str) -> String {
    let full_script = format!("{PS_UTF8_PRELUDE}{script}");
    let mut utf16_le = Vec::with_capacity(full_script.len() * 2);
    for unit in full_script.encode_utf16() {
        utf16_le.extend_from_slice(&unit.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(&utf16_le)
}

/// Builds a `-Command` expression wrapping a UTF-8 Base64 ScriptBlock to avoid PowerShell `-EncodedCommand` CLIXML stderr output.
pub fn build_powershell_command_expr(script: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
    format!(
        "{PS_UTF8_PRELUDE}& ([ScriptBlock]::Create([System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{b64}'))))"
    )
}

/// Strips Windows verbatim path prefixes (`\\?\` and `\\?\UNC\`) for readable display.
pub fn strip_verbatim_prefix(p: &Path) -> String {
    let raw = p.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return rest.to_string();
    }
    raw.into_owned()
}

/// Returns the default workspace directory (`USERPROFILE\Desktop`, `USERPROFILE`, or cwd).
pub fn default_workspace_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let profile_dir = PathBuf::from(profile);
        let desktop_dir = profile_dir.join("Desktop");
        if desktop_dir.is_dir() {
            return desktop_dir;
        }
        if profile_dir.is_dir() {
            return profile_dir;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Resolves a user/model-supplied path against `cwd` without path sandbox restrictions.
pub fn resolve_tool_path(cwd: &Path, raw_path: &str) -> PathBuf {
    let trimmed = raw_path.trim();
    let cleaned = if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };

    let candidate = Path::new(cleaned);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_powershell_utf8_command_prepends_prelude_and_encodes_utf16le() {
        let script = "Write-Output 'Привет 🌍'";
        let encoded = encode_powershell_utf8_command(script);

        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&encoded)
            .expect("valid base64");
        assert_eq!(bytes.len() % 2, 0);

        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let decoded = String::from_utf16(&units).expect("valid utf-16");

        assert!(decoded.starts_with(PS_UTF8_PRELUDE));
        assert!(decoded.ends_with(script));
    }

    #[test]
    fn strip_verbatim_prefix_handles_drive_unc_and_plain_paths() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Users\Idris\file.txt")),
            r"C:\Users\Idris\file.txt"
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\dir\file.txt")),
            r"\\server\share\dir\file.txt"
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\plain\path.rs")),
            r"C:\plain\path.rs"
        );
    }

    #[test]
    fn resolve_tool_path_handles_quotes_relative_and_absolute_paths() {
        let cwd = Path::new(r"C:\workspace\project");

        assert_eq!(
            resolve_tool_path(cwd, "  src/main.rs  "),
            cwd.join("src/main.rs")
        );
        assert_eq!(
            resolve_tool_path(cwd, r#" "C:\Windows\System32\drivers\etc\hosts" "#),
            PathBuf::from(r"C:\Windows\System32\drivers\etc\hosts")
        );
        assert_eq!(
            resolve_tool_path(cwd, " '../outside.txt' "),
            cwd.join("../outside.txt")
        );
        assert_eq!(
            resolve_tool_path(cwd, r#""relative\nested.txt'"#),
            cwd.join(r#""relative\nested.txt'"#)
        );
    }

    #[test]
    fn windows_job_object_creates_and_terminates_cleanly() {
        let job = WindowsJobObject::new().expect("create job object");
        #[cfg(windows)]
        {
            let err = job
                .assign_process(std::ptr::null_mut())
                .expect_err("null handle must fail");
            assert!(err.contains("null"));
        }
        job.terminate();
    }

    #[test]
    fn quote_windows_arg_handles_spaces_quotes_and_backslashes() {
        assert_eq!(quote_windows_arg("simple"), "simple");
        assert_eq!(quote_windows_arg("hello world"), "\"hello world\"");
        assert_eq!(
            quote_windows_arg(r#"a "b" c\"#),
            r#""a \"b\" c\\""#
        );
    }
}
