#[cfg(target_os = "windows")]
mod imp {
    use std::{
        ffi::c_void,
        path::Path,
        ptr::{null, null_mut},
    };

    type HResult = i32;

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const CLSCTX_INPROC_SERVER: u32 = 0x1;
    const FOS_NOCHANGEDIR: u32 = 0x0000_0008;
    const FOS_PICKFOLDERS: u32 = 0x0000_0020;
    const FOS_FORCEFILESYSTEM: u32 = 0x0000_0040;
    const SIGDN_FILESYSPATH: i32 = 0x8005_8000u32 as i32;
    const ERROR_CANCELLED_HRESULT: HResult = 0x8007_04C7u32 as i32;
    const RPC_E_CHANGED_MODE: HResult = 0x8001_0106u32 as i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct Guid {
        pub data1: u32,
        pub data2: u16,
        pub data3: u16,
        pub data4: [u8; 8],
    }

    // {DC1C5A9C-E88A-4DDE-A5A1-60F82A20AEF7}
    pub(super) const CLSID_FILE_OPEN_DIALOG: Guid = Guid {
        data1: 0xDC1C_5A9C,
        data2: 0xE88A,
        data3: 0x4DDE,
        data4: [0xA5, 0xA1, 0x60, 0xF8, 0x2A, 0x20, 0xAE, 0xF7],
    };

    // {D57C7288-D4AD-4768-BE02-9D969532D960}
    pub(super) const IID_I_FILE_OPEN_DIALOG: Guid = Guid {
        data1: 0xD57C_7288,
        data2: 0xD4AD,
        data3: 0x4768,
        data4: [0xBE, 0x02, 0x9D, 0x96, 0x95, 0x32, 0xD9, 0x60],
    };

    // {43826D1E-E718-42EE-BC55-A1E261C37BFE}
    pub(super) const IID_I_SHELL_ITEM: Guid = Guid {
        data1: 0x4382_6D1E,
        data2: 0xE718,
        data3: 0x42EE,
        data4: [0xBC, 0x55, 0xA1, 0xE2, 0x61, 0xC3, 0x7B, 0xFE],
    };

    #[repr(C)]
    struct ComObject {
        vtbl: *const *const c_void,
    }

    #[repr(C)]
    struct IUnknownVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IFileOpenDialogVtbl {
        unknown: IUnknownVtbl,
        show: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HResult,
        set_file_types: usize,
        set_file_type_index: usize,
        get_file_type_index: usize,
        advise: usize,
        unadvise: usize,
        set_options: unsafe extern "system" fn(*mut c_void, u32) -> HResult,
        get_options: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
        set_default_folder: usize,
        set_folder: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HResult,
        get_folder: usize,
        get_current_selection: usize,
        set_file_name: usize,
        get_file_name: usize,
        set_title: unsafe extern "system" fn(*mut c_void, *const u16) -> HResult,
        set_ok_button_label: usize,
        set_file_name_label: usize,
        get_result: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HResult,
        add_place: usize,
        set_default_extension: usize,
        close: usize,
        set_client_guid: usize,
        clear_client_data: usize,
        set_filter: usize,
        get_results: usize,
        get_selected_items: usize,
    }

    #[repr(C)]
    struct IShellItemVtbl {
        unknown: IUnknownVtbl,
        bind_to_handler: usize,
        get_parent: usize,
        get_display_name: unsafe extern "system" fn(*mut c_void, i32, *mut *mut u16) -> HResult,
        get_attributes: usize,
        compare: usize,
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> HResult;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> HResult;
        fn CoTaskMemFree(pv: *mut c_void);
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHCreateItemFromParsingName(
            psz_path: *const u16,
            pbc: *mut c_void,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> HResult;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> *mut c_void;
    }

    struct ComInitGuard {
        should_uninit: bool,
    }

    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct ComPtr(*mut c_void);

    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let vtbl = (*(self.0 as *const ComObject)).vtbl as *const IUnknownVtbl;
                    ((*vtbl).release)(self.0);
                }
            }
        }
    }

    struct CoTaskWide(*mut u16);

    impl Drop for CoTaskWide {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CoTaskMemFree(self.0.cast()) };
            }
        }
    }

    pub(super) fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while unsafe { *ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        String::from_utf16_lossy(slice)
    }

    pub(super) fn pick_folder(initial_dir: &str) -> Result<Option<String>, String> {
        let initial_dir = initial_dir.trim().to_string();
        std::thread::Builder::new()
            .name("shellcrab-folder-picker".to_string())
            .spawn(move || pick_folder_on_sta_thread(&initial_dir))
            .map_err(|e| format!("Gagal memulai thread dialog folder: {e}"))?
            .join()
            .map_err(|_| "Dialog folder terhenti secara tidak terduga.".to_string())?
    }

    fn pick_folder_on_sta_thread(initial_dir: &str) -> Result<Option<String>, String> {
        let hr = unsafe {
            CoInitializeEx(
                null_mut(),
                COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
            )
        };
        if hr < 0 && hr != RPC_E_CHANGED_MODE {
            return Err(format!("Gagal menginisialisasi COM folder picker (0x{hr:08X})."));
        }
        let _com_guard = ComInitGuard {
            should_uninit: hr >= 0,
        };

        let mut dlg_raw: *mut c_void = null_mut();
        let hr = unsafe {
            CoCreateInstance(
                &CLSID_FILE_OPEN_DIALOG,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_I_FILE_OPEN_DIALOG,
                &mut dlg_raw,
            )
        };
        if hr < 0 || dlg_raw.is_null() {
            return Err(format!("Gagal membuka Windows Folder Dialog (0x{hr:08X})."));
        }
        let dlg = ComPtr(dlg_raw);
        let vtbl = unsafe { &*((*(dlg.0 as *const ComObject)).vtbl as *const IFileOpenDialogVtbl) };

        let mut opts: u32 = 0;
        let hr = unsafe { (vtbl.get_options)(dlg.0, &mut opts) };
        if hr >= 0 {
            let _ = unsafe {
                (vtbl.set_options)(
                    dlg.0,
                    opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR,
                )
            };
        }

        let title = to_wide_null("Pilih folder tujuan penyimpanan unduhan ShellCrab");
        let _ = unsafe { (vtbl.set_title)(dlg.0, title.as_ptr()) };

        if !initial_dir.is_empty() && Path::new(&initial_dir).is_dir() {
            let wide_dir = to_wide_null(&initial_dir);
            let mut item_raw: *mut c_void = null_mut();
            let hr_item = unsafe {
                SHCreateItemFromParsingName(
                    wide_dir.as_ptr(),
                    null_mut(),
                    &IID_I_SHELL_ITEM,
                    &mut item_raw,
                )
            };
            if hr_item >= 0 && !item_raw.is_null() {
                let item = ComPtr(item_raw);
                let _ = unsafe { (vtbl.set_folder)(dlg.0, item.0) };
            }
        }

        let owner = unsafe { GetForegroundWindow() };
        let hr = unsafe { (vtbl.show)(dlg.0, owner) };
        if hr == ERROR_CANCELLED_HRESULT {
            return Ok(None);
        }
        if hr < 0 {
            return Err(format!("Dialog pemilihan folder gagal (0x{hr:08X})."));
        }

        let mut res_raw: *mut c_void = null_mut();
        let hr = unsafe { (vtbl.get_result)(dlg.0, &mut res_raw) };
        if hr < 0 || res_raw.is_null() {
            return Err(format!("Gagal membaca folder terpilih (0x{hr:08X})."));
        }
        let result_item = ComPtr(res_raw);
        let item_vtbl =
            unsafe { &*((*(result_item.0 as *const ComObject)).vtbl as *const IShellItemVtbl) };

        let mut path_raw: *mut u16 = null_mut();
        let hr = unsafe { (item_vtbl.get_display_name)(result_item.0, SIGDN_FILESYSPATH, &mut path_raw) };
        if hr < 0 || path_raw.is_null() {
            return Err(format!("Gagal mengambil path folder terpilih (0x{hr:08X})."));
        }
        let _path_guard = CoTaskWide(path_raw);
        let chosen = unsafe { wide_ptr_to_string(path_raw) };
        if chosen.is_empty() {
            let _ = null::<u16>();
            return Ok(None);
        }
        Ok(Some(chosen))
    }

    #[cfg(test)]
    mod tests {
        use super::{
            CLSID_FILE_OPEN_DIALOG, IID_I_FILE_OPEN_DIALOG, IID_I_SHELL_ITEM, to_wide_null,
            wide_ptr_to_string,
        };

        #[test]
        fn wide_encoding_and_com_guids_roundtrip_cleanly() {
            let encoded = to_wide_null("C:\\Users\\USER\\Downloads");
            assert_eq!(*encoded.last().unwrap(), 0);
            let decoded = unsafe { wide_ptr_to_string(encoded.as_ptr()) };
            assert_eq!(decoded, "C:\\Users\\USER\\Downloads");

            assert_eq!(CLSID_FILE_OPEN_DIALOG.data1, 0xDC1C_5A9C);
            assert_eq!(IID_I_FILE_OPEN_DIALOG.data1, 0xD57C_7288);
            assert_eq!(IID_I_SHELL_ITEM.data1, 0x4382_6D1E);
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn pick_folder(initial_dir: &str) -> Result<Option<String>, String> {
    imp::pick_folder(initial_dir)
}
