use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

use crate::{
    db,
    error::AppError,
    models::{CreateProjectRequest, GlobalEvent, ProjectDto, UpdateProjectRequest},
    state::AppState,
};

/// Lists all registered projects ordered by creation time and name.
pub async fn list_projects(State(state): State<AppState>) -> Result<Json<Vec<ProjectDto>>, AppError> {
    let projects = db::projects::list_projects(&state.db).await?;
    Ok(Json(projects))
}

/// Registers a project directory (or returns the existing record for that path).
pub async fn create_project(
    State(state): State<AppState>,
    Json(req): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<ProjectDto>), AppError> {
    let project =
        db::projects::create_or_get_project(&state.db, &req.path, req.name.as_deref()).await?;
    state.broadcast_event(GlobalEvent::ProjectsChanged);
    tracing::info!(project_id = %project.id, path = %project.path, "Created or retrieved project");
    Ok((StatusCode::CREATED, Json(project)))
}

/// Renames an existing project by ID.
pub async fn update_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProjectRequest>,
) -> Result<Json<ProjectDto>, AppError> {
    let project = db::projects::update_project(&state.db, &id, &req.name).await?;
    state.broadcast_event(GlobalEvent::ProjectsChanged);
    tracing::info!(project_id = %project.id, name = %project.name, "Updated project");
    Ok(Json(project))
}

/// Deletes a project by ID without touching files on disk.
pub async fn delete_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    db::projects::delete_project(&state.db, &id).await?;
    state.snapshots.cleanup_project_artifacts(&id).await;
    state.broadcast_event(GlobalEvent::ProjectsChanged);
    tracing::info!(project_id = %id, "Deleted project");
    Ok(Json(json!({ "ok": true })))
}

/// Opens a native Windows folder browser dialog and returns the selected path or null if cancelled.
pub async fn pick_project_folder() -> Result<Json<Value>, AppError> {
    let selected = tokio::task::spawn_blocking(|| {
        run_native_open_picker(true, "Select Project Folder", "folder-picker")
    })
    .await
    .map_err(|err| AppError::Internal(format!("Folder picker task failed: {err}")))??;

    Ok(Json(json!({ "path": selected })))
}

/// Opens a native Windows file open dialog and returns the selected rule/prompt file path or null if cancelled.
pub async fn pick_rule_file() -> Result<Json<Value>, AppError> {
    let selected = tokio::task::spawn_blocking(|| {
        run_native_open_picker(false, "Select Rule or Prompt File", "rule-file-picker")
    })
    .await
    .map_err(|err| AppError::Internal(format!("File picker task failed: {err}")))??;

    Ok(Json(json!({ "path": selected })))
}

#[cfg(windows)]
fn run_native_open_picker(
    pick_folders: bool,
    title: &'static str,
    thread_name: &'static str,
) -> Result<Option<String>, AppError> {
    // Dedicated OS thread guarantees an isolated STA COM apartment separate from Tokio workers.
    let handle = std::thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || native_picker::show_open_dialog(pick_folders, title))
        .map_err(|err| AppError::Internal(format!("Failed to spawn picker thread: {err}")))?;

    handle
        .join()
        .map_err(|_| AppError::Internal("Picker thread panicked".to_string()))?
}

#[cfg(windows)]
mod native_picker {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut, NonNull};
    use std::sync::Once;
    use windows_sys::Win32::Foundation::{BOOL, HWND};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const CLSCTX_INPROC_SERVER: u32 = 0x1;

    const FOS_NOCHANGEDIR: u32 = 0x0000_0008;
    const FOS_PICKFOLDERS: u32 = 0x0000_0020;
    const FOS_FORCEFILESYSTEM: u32 = 0x0000_0040;
    const FOS_PATHMUSTEXIST: u32 = 0x0000_0800;
    const FOS_FILEMUSTEXIST: u32 = 0x0000_1000;

    const SIGDN_FILESYSPATH: u32 = 0x8005_8000;
    const HRESULT_ERROR_CANCELLED: i32 = 0x8007_04C7_u32 as i32;
    const S_FALSE: i32 = 1;

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const LWA_ALPHA: u32 = 0x0000_0002;
    const SW_SHOW: i32 = 5;
    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    const CLSID_FILE_OPEN_DIALOG: Guid = Guid {
        data1: 0xDC1C_5A9C,
        data2: 0xE88A,
        data3: 0x4DDE,
        data4: [0xA5, 0xA1, 0x60, 0xF8, 0x2A, 0x20, 0xAE, 0xF7],
    };

    const IID_FILE_OPEN_DIALOG: Guid = Guid {
        data1: 0xD57C_7288,
        data2: 0xD4AD,
        data3: 0x4768,
        data4: [0xBE, 0x02, 0x9D, 0x96, 0x95, 0x32, 0xD9, 0x60],
    };

    #[repr(C)]
    struct ComObject {
        vtbl: *const *const c_void,
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_coinit: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CoTaskMemFree(pv: *mut c_void);
    }

    #[link(name = "user32")]
    extern "system" {
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: HWND,
            menu: isize,
            instance: isize,
            param: *mut c_void,
        ) -> HWND;
        fn DestroyWindow(hwnd: HWND) -> BOOL;
        fn SetLayeredWindowAttributes(hwnd: HWND, cr_key: u32, b_alpha: u8, flags: u32) -> BOOL;
        fn ShowWindow(hwnd: HWND, cmd_show: i32) -> BOOL;
        fn GetForegroundWindow() -> HWND;
        fn SetForegroundWindow(hwnd: HWND) -> BOOL;
        fn GetWindowThreadProcessId(hwnd: HWND, process_id: *mut u32) -> u32;
        fn AttachThreadInput(id_attach: u32, id_attach_to: u32, attach: BOOL) -> BOOL;
        fn GetWindowRect(hwnd: HWND, rect: *mut Rect) -> BOOL;
        fn GetSystemMetrics(index: i32) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lib_file_name: *const u16) -> isize;
        fn GetProcAddress(module: isize, proc_name: *const u8) -> *const c_void;
    }

    static DARK_MODE_ONCE: Once = Once::new();

    /// Enables Windows 10/11 dark theme for in-process Explorer common dialogs.
    fn enable_dark_dialog_theme() {
        DARK_MODE_ONCE.call_once(|| unsafe {
            let lib_name: Vec<u16> = "uxtheme.dll\0".encode_utf16().collect();
            let uxtheme = LoadLibraryW(lib_name.as_ptr());
            if uxtheme == 0 {
                return;
            }

            // Ordinal 135: SetPreferredAppMode(AllowDark = 1)
            let set_mode = GetProcAddress(uxtheme, 135usize as *const u8);
            if !set_mode.is_null() {
                let func: extern "system" fn(i32) -> i32 = std::mem::transmute(set_mode);
                func(1);
            }

            // Ordinal 136: FlushMenuThemes()
            let flush_themes = GetProcAddress(uxtheme, 136usize as *const u8);
            if !flush_themes.is_null() {
                let func: extern "system" fn() = std::mem::transmute(flush_themes);
                func();
            }
        });
    }

    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init() -> Result<Self, crate::error::AppError> {
            let hr = unsafe {
                CoInitializeEx(
                    null_mut(),
                    COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
                )
            };
            if hr < 0 {
                return Err(crate::error::AppError::Internal(format!(
                    "CoInitializeEx failed: 0x{:08X}",
                    hr as u32
                )));
            }
            Ok(Self {
                should_uninit: hr == 0 || hr == S_FALSE,
            })
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct ComPtr {
        ptr: NonNull<ComObject>,
    }

    impl ComPtr {
        unsafe fn from_raw(raw: *mut c_void) -> Option<Self> {
            NonNull::new(raw.cast::<ComObject>()).map(|ptr| Self { ptr })
        }

        unsafe fn vtable_slot(&self, index: usize) -> *const c_void {
            *(*self.ptr.as_ptr()).vtbl.add(index)
        }

        fn as_ptr(&self) -> *mut ComObject {
            self.ptr.as_ptr()
        }
    }

    impl Drop for ComPtr {
        fn drop(&mut self) {
            unsafe {
                let release: extern "system" fn(*mut ComObject) -> u32 =
                    std::mem::transmute(self.vtable_slot(2));
                release(self.ptr.as_ptr());
            }
        }
    }

    struct CoTaskMemPwstr(*mut u16);

    impl CoTaskMemPwstr {
        fn to_string_lossy(&self) -> String {
            if self.0.is_null() {
                return String::new();
            }
            unsafe {
                let mut len = 0usize;
                while *self.0.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(self.0, len);
                String::from_utf16_lossy(slice)
            }
        }
    }

    impl Drop for CoTaskMemPwstr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CoTaskMemFree(self.0.cast::<c_void>()) };
            }
        }
    }

    struct OwnerWindowGuard {
        hwnd: HWND,
    }

    impl OwnerWindowGuard {
        fn new() -> Self {
            unsafe {
                let fg_hwnd = GetForegroundWindow();
                let (cx, cy) = center_of_foreground_or_screen(fg_hwnd);
                let class_name: Vec<u16> = "STATIC\0".encode_utf16().collect();
                let hwnd = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                    class_name.as_ptr(),
                    null(),
                    WS_POPUP,
                    cx,
                    cy,
                    1,
                    1,
                    0,
                    0,
                    0,
                    null_mut(),
                );
                if hwnd != 0 {
                    SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
                    let fg_tid = if fg_hwnd != 0 {
                        GetWindowThreadProcessId(fg_hwnd, null_mut())
                    } else {
                        0
                    };
                    let cur_tid = GetCurrentThreadId();
                    let attached = fg_tid != 0
                        && fg_tid != cur_tid
                        && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
                    ShowWindow(hwnd, SW_SHOW);
                    SetForegroundWindow(hwnd);
                    if attached {
                        AttachThreadInput(cur_tid, fg_tid, 0);
                    }
                }
                Self { hwnd }
            }
        }
    }

    impl Drop for OwnerWindowGuard {
        fn drop(&mut self) {
            if self.hwnd != 0 {
                unsafe { DestroyWindow(self.hwnd) };
            }
        }
    }

    unsafe fn center_of_foreground_or_screen(fg_hwnd: HWND) -> (i32, i32) {
        if fg_hwnd != 0 {
            let mut rect = Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(fg_hwnd, &mut rect) != 0 && rect.right > rect.left {
                return ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
            }
        }
        (
            GetSystemMetrics(SM_CXSCREEN) / 2,
            GetSystemMetrics(SM_CYSCREEN) / 2,
        )
    }

    pub fn show_open_dialog(
        pick_folders: bool,
        dialog_title: &str,
    ) -> Result<Option<String>, crate::error::AppError> {
        enable_dark_dialog_theme();
        let _com = ComGuard::init()?;

        let mut raw_dialog: *mut c_void = null_mut();
        let hr = unsafe {
            CoCreateInstance(
                &CLSID_FILE_OPEN_DIALOG,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_FILE_OPEN_DIALOG,
                &mut raw_dialog,
            )
        };
        if hr < 0 {
            return Err(crate::error::AppError::Internal(format!(
                "CoCreateInstance(FileOpenDialog) failed: 0x{:08X}",
                hr as u32
            )));
        }
        let dialog = unsafe { ComPtr::from_raw(raw_dialog) }.ok_or_else(|| {
            crate::error::AppError::Internal("FileOpenDialog returned null pointer".to_string())
        })?;

        unsafe {
            // IFileDialog::GetOptions (slot 10) & SetOptions (slot 9)
            let get_options: extern "system" fn(*mut ComObject, *mut u32) -> i32 =
                std::mem::transmute(dialog.vtable_slot(10));
            let set_options: extern "system" fn(*mut ComObject, u32) -> i32 =
                std::mem::transmute(dialog.vtable_slot(9));
            let mut opts: u32 = 0;
            let hr = get_options(dialog.as_ptr(), &mut opts);
            if hr < 0 {
                return Err(crate::error::AppError::Internal(format!(
                    "IFileDialog::GetOptions failed: 0x{:08X}",
                    hr as u32
                )));
            }
            let target_opts = if pick_folders {
                opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_PATHMUSTEXIST
            } else {
                (opts & !FOS_PICKFOLDERS)
                    | FOS_FORCEFILESYSTEM
                    | FOS_NOCHANGEDIR
                    | FOS_PATHMUSTEXIST
                    | FOS_FILEMUSTEXIST
            };
            let hr = set_options(dialog.as_ptr(), target_opts);
            if hr < 0 {
                return Err(crate::error::AppError::Internal(format!(
                    "IFileDialog::SetOptions failed: 0x{:08X}",
                    hr as u32
                )));
            }

            // IFileDialog::SetTitle (slot 17)
            let set_title: extern "system" fn(*mut ComObject, *const u16) -> i32 =
                std::mem::transmute(dialog.vtable_slot(17));
            let title: Vec<u16> = format!("{dialog_title}\0").encode_utf16().collect();
            let hr = set_title(dialog.as_ptr(), title.as_ptr());
            if hr < 0 {
                return Err(crate::error::AppError::Internal(format!(
                    "IFileDialog::SetTitle failed: 0x{:08X}",
                    hr as u32
                )));
            }

            // IModalWindow::Show (slot 3)
            let owner = OwnerWindowGuard::new();
            let show: extern "system" fn(*mut ComObject, HWND) -> i32 =
                std::mem::transmute(dialog.vtable_slot(3));
            let hr = show(dialog.as_ptr(), owner.hwnd);
            if hr == HRESULT_ERROR_CANCELLED {
                return Ok(None);
            }
            if hr < 0 {
                return Err(crate::error::AppError::Internal(format!(
                    "IModalWindow::Show failed: 0x{:08X}",
                    hr as u32
                )));
            }

            // IFileDialog::GetResult (slot 20)
            let get_result: extern "system" fn(*mut ComObject, *mut *mut c_void) -> i32 =
                std::mem::transmute(dialog.vtable_slot(20));
            let mut raw_item: *mut c_void = null_mut();
            let hr = get_result(dialog.as_ptr(), &mut raw_item);
            if hr < 0 {
                return Err(crate::error::AppError::Internal(format!(
                    "IFileDialog::GetResult failed: 0x{:08X}",
                    hr as u32
                )));
            }
            let item = ComPtr::from_raw(raw_item).ok_or_else(|| {
                crate::error::AppError::Internal("IShellItem returned null pointer".to_string())
            })?;

            // IShellItem::GetDisplayName (slot 5)
            let get_display_name: extern "system" fn(*mut ComObject, u32, *mut *mut u16) -> i32 =
                std::mem::transmute(item.vtable_slot(5));
            let mut raw_path: *mut u16 = null_mut();
            let hr = get_display_name(item.as_ptr(), SIGDN_FILESYSPATH, &mut raw_path);
            if hr < 0 {
                return Err(crate::error::AppError::Internal(format!(
                    "IShellItem::GetDisplayName failed: 0x{:08X}",
                    hr as u32
                )));
            }
            let path = CoTaskMemPwstr(raw_path).to_string_lossy();
            if path.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(path))
            }
        }
    }
}

#[cfg(not(windows))]
fn run_native_open_picker(
    _pick_folders: bool,
    _title: &'static str,
    _thread_name: &'static str,
) -> Result<Option<String>, AppError> {
    Err(AppError::BadRequest(
        "Native file/folder picker is only supported on Windows".to_string(),
    ))
}
