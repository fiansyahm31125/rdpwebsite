use std::sync::Arc;

use anyhow::Result;

#[derive(Debug, Clone)]
pub struct VirtualClipboardEntry {
    pub rel_path: String,
    pub size: u64,
    pub last_modified_ms: u64,
    pub is_directory: bool,
}

#[derive(Debug)]
pub enum StreamChunk {
    Data(Vec<u8>),
    Eof,
    Error(String),
}

pub struct VirtualFileStreamHandle {
    pub rx: tokio::sync::mpsc::Receiver<StreamChunk>,
    pub cancel: Option<Box<dyn FnOnce() + Send>>,
}

pub trait VirtualFileProvider: Send + Sync {
    fn open_stream(&self, index: usize) -> Result<VirtualFileStreamHandle>;
}

const FILETIME_UNIX_EPOCH_DIFF_MS: u64 = 11_644_473_600_000;
const FD_ATTRIBUTES: u32 = 0x0000_0004;
const FD_WRITESTIME: u32 = 0x0000_0020;
const FD_FILESIZE: u32 = 0x0000_0040;
const FD_PROGRESSUI: u32 = 0x0000_4000;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;

pub fn unix_ms_to_filetime(unix_ms: u64) -> (u32, u32) {
    let ticks = unix_ms.saturating_add(FILETIME_UNIX_EPOCH_DIFF_MS).saturating_mul(10_000);
    ((ticks & 0xFFFF_FFFF) as u32, (ticks >> 32) as u32)
}

pub fn build_file_group_descriptor_w(entries: &[VirtualClipboardEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + entries.len() * 592);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());

    for entry in entries {
        let mut desc = [0u8; 592];
        let mut flags = FD_ATTRIBUTES | FD_PROGRESSUI;
        if !entry.is_directory {
            flags |= FD_FILESIZE;
        }
        if entry.last_modified_ms > 0 {
            flags |= FD_WRITESTIME;
        }
        desc[0..4].copy_from_slice(&flags.to_le_bytes());

        let attrs = if entry.is_directory {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        desc[36..40].copy_from_slice(&attrs.to_le_bytes());

        if entry.last_modified_ms > 0 {
            let (low, high) = unix_ms_to_filetime(entry.last_modified_ms);
            desc[56..60].copy_from_slice(&low.to_le_bytes());
            desc[60..64].copy_from_slice(&high.to_le_bytes());
        }

        if !entry.is_directory {
            let size_high = (entry.size >> 32) as u32;
            let size_low = (entry.size & 0xFFFF_FFFF) as u32;
            desc[64..68].copy_from_slice(&size_high.to_le_bytes());
            desc[68..72].copy_from_slice(&size_low.to_le_bytes());
        }

        let win_name = entry.rel_path.replace('/', "\\");
        let mut utf16_units = win_name.encode_utf16().take(259);
        let mut slot = 0usize;
        for unit in &mut utf16_units {
            let offset = 72 + slot * 2;
            desc[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
            slot += 1;
        }
        // Remaining bytes in desc[72..592] are already zero-initialized (NUL terminator included).
        out.extend_from_slice(&desc);
    }

    out
}

pub struct StreamReaderCore {
    rx: tokio::sync::mpsc::Receiver<StreamChunk>,
    cancel: Option<Box<dyn FnOnce() + Send>>,
    total_size: u64,
    buffer: Vec<u8>,
    buf_pos: usize,
    bytes_consumed: u64,
    eof: bool,
    error: Option<String>,
}

impl StreamReaderCore {
    pub fn new(handle: VirtualFileStreamHandle, total_size: u64) -> Self {
        Self {
            rx: handle.rx,
            cancel: handle.cancel,
            total_size,
            buffer: Vec::new(),
            buf_pos: 0,
            bytes_consumed: 0,
            eof: false,
            error: None,
        }
    }

    pub fn seek_position(&self, offset: i64, origin: u32) -> std::result::Result<u64, ()> {
        const STREAM_SEEK_SET: u32 = 0;
        const STREAM_SEEK_CUR: u32 = 1;
        const STREAM_SEEK_END: u32 = 2;

        let target = match origin {
            STREAM_SEEK_SET => i128::from(offset),
            STREAM_SEEK_CUR => i128::from(self.bytes_consumed) + i128::from(offset),
            STREAM_SEEK_END => i128::from(self.total_size) + i128::from(offset),
            _ => return Err(()),
        };
        if target < 0 {
            return Err(());
        }
        let target_u64 = u64::try_from(target).map_err(|_| ())?;
        if target_u64 == self.bytes_consumed {
            return Ok(self.bytes_consumed);
        }
        if self.bytes_consumed == 0 && target_u64 == self.total_size {
            // Allow Windows Explorer pre-read size probe via Seek(0, END) without advancing stream.
            return Ok(self.total_size);
        }
        Err(())
    }

    pub fn read_into(&mut self, dest: &mut [u8]) -> std::result::Result<usize, String> {
        if let Some(err) = &self.error {
            return Err(err.clone());
        }
        if dest.is_empty() || self.eof {
            return Ok(0);
        }

        let mut written = 0usize;
        while written < dest.len() {
            if self.buf_pos < self.buffer.len() {
                let avail = self.buffer.len() - self.buf_pos;
                let take = avail.min(dest.len() - written);
                dest[written..written + take]
                    .copy_from_slice(&self.buffer[self.buf_pos..self.buf_pos + take]);
                self.buf_pos += take;
                written += take;
                self.bytes_consumed = self.bytes_consumed.saturating_add(take as u64);
                if self.buf_pos >= self.buffer.len() {
                    self.buffer.clear();
                    self.buf_pos = 0;
                }
                continue;
            }

            if written > 0 {
                // Return buffered bytes immediately; next Read() pulls remaining chunks cleanly.
                break;
            }

            match self.rx.blocking_recv() {
                Some(StreamChunk::Data(chunk)) => {
                    if !chunk.is_empty() {
                        self.buffer = chunk;
                        self.buf_pos = 0;
                    }
                }
                Some(StreamChunk::Eof) => {
                    self.eof = true;
                    break;
                }
                Some(StreamChunk::Error(message)) => {
                    self.error = Some(message.clone());
                    return Err(message);
                }
                None => {
                    if self.bytes_consumed < self.total_size {
                        let msg = "Stream file terputus sebelum selesai.".to_string();
                        self.error = Some(msg.clone());
                        return Err(msg);
                    }
                    self.eof = true;
                    break;
                }
            }
        }

        Ok(written)
    }
}

impl Drop for StreamReaderCore {
    fn drop(&mut self) {
        if !self.eof
            && self.error.is_none()
            && let Some(cancel) = self.cancel.take()
        {
            cancel();
        }
    }
}

#[cfg(target_os = "windows")]
mod win_ole {
    use std::{
        ffi::c_void,
        ptr::null_mut,
        sync::{
            Arc, OnceLock,
            atomic::{AtomicU32, Ordering},
            mpsc,
        },
        thread,
    };

    use anyhow::{Context, Result, ensure};

    use super::{
        StreamReaderCore, VirtualClipboardEntry, VirtualFileProvider, build_file_group_descriptor_w,
        unix_ms_to_filetime,
    };

    type HResult = i32;

    const S_OK: HResult = 0;
    const S_FALSE: HResult = 1;
    const DATA_S_SAMEFORMATETC: HResult = 0x0004_0130;
    const E_NOTIMPL: HResult = -2147467263; // 0x80004001
    const E_NOINTERFACE: HResult = -2147467262; // 0x80004002
    const E_POINTER: HResult = -2147467261; // 0x80004003
    const E_FAIL: HResult = -2147467259; // 0x80004005
    const E_INVALIDARG: HResult = -2147024809; // 0x80070057
    const E_OUTOFMEMORY: HResult = -2147024882; // 0x8007000E
    const DV_E_FORMATETC: HResult = -2147221404; // 0x80040064
    const DV_E_LINDEX: HResult = -2147221400; // 0x80040068
    const DV_E_TYMED: HResult = -2147221399; // 0x80040069
    const OLE_E_ADVISENOTSUPPORTED: HResult = -2147221501; // 0x80040003
    const STG_E_INVALIDFUNCTION: HResult = -2147287039; // 0x80030001
    const STG_E_INVALIDPOINTER: HResult = -2147287031; // 0x80030009

    const TYMED_HGLOBAL: u32 = 1;
    const TYMED_ISTREAM: u32 = 4;
    const DVASPECT_CONTENT: u32 = 1;
    const GHND: u32 = 0x0042;
    const DROPEFFECT_COPY: u32 = 1;
    const STATFLAG_NONAME: u32 = 1;
    const STGTY_STREAM: u32 = 2;
    const WM_APP_SET_VIRTUAL_CLIPBOARD: u32 = 0x8001;
    const HWND_MESSAGE: *mut c_void = (-3isize) as *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct Guid {
        pub data1: u32,
        pub data2: u16,
        pub data3: u16,
        pub data4: [u8; 8],
    }

    const IID_IUNKNOWN: Guid = Guid {
        data1: 0x0000_0000,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_IDATAOBJECT: Guid = Guid {
        data1: 0x0000_010E,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_IENUMFORMATETC: Guid = Guid {
        data1: 0x0000_0103,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_ISEQUENTIALSTREAM: Guid = Guid {
        data1: 0x0C73_3A30,
        data2: 0x2A1C,
        data3: 0x11CE,
        data4: [0xAD, 0xE5, 0x00, 0xAA, 0x00, 0x44, 0x77, 0x3D],
    };
    const IID_ISTREAM: Guid = Guid {
        data1: 0x0000_000C,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct FormatEtc {
        pub cf_format: u16,
        pub ptd: *mut c_void,
        pub dw_aspect: u32,
        pub lindex: i32,
        pub tymed: u32,
    }

    #[repr(C)]
    pub struct StgMedium {
        pub tymed: u32,
        pub data: *mut c_void,
        pub p_unk_for_release: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct FileTime {
        pub dw_low_date_time: u32,
        pub dw_high_date_time: u32,
    }

    #[repr(C)]
    pub struct StatStg {
        pub pwcs_name: *mut u16,
        pub type_: u32,
        pub cb_size: u64,
        pub mtime: FileTime,
        pub ctime: FileTime,
        pub atime: FileTime,
        pub grf_mode: u32,
        pub grf_locks_supported: u32,
        pub clsid: Guid,
        pub grf_state_bits: u32,
        pub reserved: u32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: *mut c_void,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt_x: i32,
        pt_y: i32,
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleInitialize(pv_reserved: *mut c_void) -> HResult;
        fn OleSetClipboard(p_data_obj: *mut c_void) -> HResult;
        fn CoTaskMemAlloc(cb: usize) -> *mut c_void;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
        fn GetClipboardSequenceNumber() -> u32;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: *mut c_void,
            h_menu: *mut c_void,
            h_instance: *mut c_void,
            lp_param: *mut c_void,
        ) -> *mut c_void;
        fn GetMessageW(
            lp_msg: *mut Msg,
            h_wnd: *mut c_void,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> i32;
        fn TranslateMessage(lp_msg: *const Msg) -> i32;
        fn DispatchMessageW(lp_msg: *const Msg) -> isize;
        fn PostMessageW(hwnd: *mut c_void, msg: u32, w_param: usize, l_param: isize) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        pub(super) fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
    }

    fn alloc_hglobal(bytes: &[u8]) -> Result<*mut c_void> {
        let len = bytes.len().max(1);
        let h_mem = unsafe { GlobalAlloc(GHND, len) };
        ensure!(!h_mem.is_null(), "GlobalAlloc gagal untuk virtual clipboard.");
        if !bytes.is_empty() {
            let ptr = unsafe { GlobalLock(h_mem) } as *mut u8;
            if ptr.is_null() {
                unsafe {
                    GlobalFree(h_mem);
                }
                anyhow::bail!("GlobalLock gagal untuk virtual clipboard.");
            }
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                GlobalUnlock(h_mem);
            }
        }
        Ok(h_mem)
    }

    fn register_wide_format(name: &str) -> u16 {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        unsafe { RegisterClipboardFormatW(wide.as_ptr()) as u16 }
    }

    #[repr(C)]
    pub struct IDataObjectVtbl {
        pub query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
        pub add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        pub release: unsafe extern "system" fn(*mut c_void) -> u32,
        pub get_data: unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut StgMedium) -> HResult,
        pub get_data_here: unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut StgMedium) -> HResult,
        pub query_get_data: unsafe extern "system" fn(*mut c_void, *const FormatEtc) -> HResult,
        pub get_canonical_format_etc:
            unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut FormatEtc) -> HResult,
        pub set_data: unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut StgMedium, i32) -> HResult,
        pub enum_format_etc: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HResult,
        pub d_advise:
            unsafe extern "system" fn(*mut c_void, *const FormatEtc, u32, *mut c_void, *mut u32) -> HResult,
        pub d_unadvise: unsafe extern "system" fn(*mut c_void, u32) -> HResult,
        pub enum_d_advise: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HResult,
    }

    #[repr(C)]
    pub struct VirtualDataObject {
        pub vtbl: *const IDataObjectVtbl,
        ref_count: AtomicU32,
        entries: Vec<VirtualClipboardEntry>,
        provider: Arc<dyn VirtualFileProvider>,
        cf_file_descriptor_w: u16,
        cf_file_contents: u16,
        cf_drop_effect: u16,
    }

    static DATA_OBJECT_VTBL: IDataObjectVtbl = IDataObjectVtbl {
        query_interface: data_obj_query_interface,
        add_ref: data_obj_add_ref,
        release: data_obj_release,
        get_data: data_obj_get_data,
        get_data_here: data_obj_get_data_here,
        query_get_data: data_obj_query_get_data,
        get_canonical_format_etc: data_obj_get_canonical_format_etc,
        set_data: data_obj_set_data,
        enum_format_etc: data_obj_enum_format_etc,
        d_advise: data_obj_d_advise,
        d_unadvise: data_obj_d_unadvise,
        enum_d_advise: data_obj_enum_d_advise,
    };

    impl VirtualDataObject {
        pub fn new_raw(
            entries: Vec<VirtualClipboardEntry>,
            provider: Arc<dyn VirtualFileProvider>,
        ) -> *mut Self {
            let cf_file_descriptor_w = register_wide_format("FileGroupDescriptorW");
            let cf_file_contents = register_wide_format("FileContents");
            let cf_drop_effect = register_wide_format("Preferred DropEffect");
            Box::into_raw(Box::new(Self {
                vtbl: &DATA_OBJECT_VTBL,
                ref_count: AtomicU32::new(1),
                entries,
                provider,
                cf_file_descriptor_w,
                cf_file_contents,
                cf_drop_effect,
            }))
        }

        fn supported_formats(&self) -> [FormatEtc; 3] {
            [
                FormatEtc {
                    cf_format: self.cf_file_descriptor_w,
                    ptd: null_mut(),
                    dw_aspect: DVASPECT_CONTENT,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL,
                },
                FormatEtc {
                    cf_format: self.cf_file_contents,
                    ptd: null_mut(),
                    dw_aspect: DVASPECT_CONTENT,
                    lindex: -1,
                    tymed: TYMED_ISTREAM,
                },
                FormatEtc {
                    cf_format: self.cf_drop_effect,
                    ptd: null_mut(),
                    dw_aspect: DVASPECT_CONTENT,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL,
                },
            ]
        }

        fn validate_format_etc(&self, pfc: &FormatEtc, require_concrete_index: bool) -> HResult {
            if pfc.dw_aspect != DVASPECT_CONTENT {
                return DV_E_FORMATETC;
            }
            if pfc.cf_format == self.cf_file_descriptor_w || pfc.cf_format == self.cf_drop_effect {
                if pfc.tymed & TYMED_HGLOBAL == 0 {
                    return DV_E_TYMED;
                }
                if pfc.lindex != -1 {
                    return DV_E_LINDEX;
                }
                return S_OK;
            }
            if pfc.cf_format == self.cf_file_contents {
                if pfc.tymed & TYMED_ISTREAM == 0 {
                    return DV_E_TYMED;
                }
                if pfc.lindex == -1 && !require_concrete_index {
                    return S_OK;
                }
                if pfc.lindex < 0 || (pfc.lindex as usize) >= self.entries.len() {
                    return DV_E_LINDEX;
                }
                if require_concrete_index && self.entries[pfc.lindex as usize].is_directory {
                    return DV_E_LINDEX;
                }
                return S_OK;
            }
            DV_E_FORMATETC
        }
    }

    unsafe extern "system" fn data_obj_query_interface(
        this: *mut c_void,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> HResult {
        if ppv.is_null() || riid.is_null() {
            return E_POINTER;
        }
        let iid = unsafe { *riid };
        if iid == IID_IUNKNOWN || iid == IID_IDATAOBJECT {
            unsafe {
                *ppv = this;
                data_obj_add_ref(this);
            }
            S_OK
        } else {
            unsafe {
                *ppv = null_mut();
            }
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn data_obj_add_ref(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const VirtualDataObject) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn data_obj_release(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const VirtualDataObject) };
        let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            unsafe {
                drop(Box::from_raw(this as *mut VirtualDataObject));
            }
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn data_obj_query_get_data(
        this: *mut c_void,
        pfc: *const FormatEtc,
    ) -> HResult {
        if pfc.is_null() {
            return E_INVALIDARG;
        }
        let obj = unsafe { &*(this as *const VirtualDataObject) };
        let fmt = unsafe { &*pfc };
        obj.validate_format_etc(fmt, false)
    }

    unsafe extern "system" fn data_obj_get_data(
        this: *mut c_void,
        pfc: *const FormatEtc,
        pmedium: *mut StgMedium,
    ) -> HResult {
        if pfc.is_null() || pmedium.is_null() {
            return E_INVALIDARG;
        }
        unsafe {
            *pmedium = StgMedium {
                tymed: 0,
                data: null_mut(),
                p_unk_for_release: null_mut(),
            };
        }
        let obj = unsafe { &*(this as *const VirtualDataObject) };
        let fmt = unsafe { &*pfc };
        let check = obj.validate_format_etc(fmt, true);
        if check != S_OK {
            return check;
        }

        if fmt.cf_format == obj.cf_file_descriptor_w {
            let payload = build_file_group_descriptor_w(&obj.entries);
            let Ok(h_global) = alloc_hglobal(&payload) else {
                return E_OUTOFMEMORY;
            };
            unsafe {
                *pmedium = StgMedium {
                    tymed: TYMED_HGLOBAL,
                    data: h_global,
                    p_unk_for_release: null_mut(),
                };
            }
            return S_OK;
        }

        if fmt.cf_format == obj.cf_drop_effect {
            let Ok(h_global) = alloc_hglobal(&DROPEFFECT_COPY.to_le_bytes()) else {
                return E_OUTOFMEMORY;
            };
            unsafe {
                *pmedium = StgMedium {
                    tymed: TYMED_HGLOBAL,
                    data: h_global,
                    p_unk_for_release: null_mut(),
                };
            }
            return S_OK;
        }

        if fmt.cf_format == obj.cf_file_contents {
            let index = fmt.lindex as usize;
            let entry = obj.entries[index].clone();
            let Ok(handle) = obj.provider.open_stream(index) else {
                return E_FAIL;
            };
            let stream_ptr = RemoteFileStream::new_raw(entry, handle);
            unsafe {
                *pmedium = StgMedium {
                    tymed: TYMED_ISTREAM,
                    data: stream_ptr as *mut c_void,
                    p_unk_for_release: null_mut(),
                };
            }
            return S_OK;
        }

        DV_E_FORMATETC
    }

    unsafe extern "system" fn data_obj_get_data_here(
        _this: *mut c_void,
        _pfc: *const FormatEtc,
        _pmedium: *mut StgMedium,
    ) -> HResult {
        E_NOTIMPL
    }

    unsafe extern "system" fn data_obj_get_canonical_format_etc(
        _this: *mut c_void,
        pformatect_in: *const FormatEtc,
        pformatetc_out: *mut FormatEtc,
    ) -> HResult {
        if pformatetc_out.is_null() {
            return E_INVALIDARG;
        }
        if !pformatect_in.is_null() {
            unsafe {
                *pformatetc_out = *pformatect_in;
                (*pformatetc_out).ptd = null_mut();
            }
        }
        DATA_S_SAMEFORMATETC
    }

    unsafe extern "system" fn data_obj_set_data(
        _this: *mut c_void,
        _pfc: *const FormatEtc,
        _pmedium: *mut StgMedium,
        _f_release: i32,
    ) -> HResult {
        E_NOTIMPL
    }

    unsafe extern "system" fn data_obj_enum_format_etc(
        this: *mut c_void,
        dw_direction: u32,
        ppenum: *mut *mut c_void,
    ) -> HResult {
        if ppenum.is_null() {
            return E_POINTER;
        }
        if dw_direction != 1 {
            unsafe {
                *ppenum = null_mut();
            }
            return E_NOTIMPL;
        }
        let obj = unsafe { &*(this as *const VirtualDataObject) };
        let formats = obj.supported_formats().to_vec();
        let enum_ptr = FormatEtcEnumerator::new_raw(formats, 0);
        unsafe {
            *ppenum = enum_ptr as *mut c_void;
        }
        S_OK
    }

    unsafe extern "system" fn data_obj_d_advise(
        _this: *mut c_void,
        _pfc: *const FormatEtc,
        _advf: u32,
        _padv_sink: *mut c_void,
        _pdw_connection: *mut u32,
    ) -> HResult {
        OLE_E_ADVISENOTSUPPORTED
    }

    unsafe extern "system" fn data_obj_d_unadvise(_this: *mut c_void, _dw_connection: u32) -> HResult {
        OLE_E_ADVISENOTSUPPORTED
    }

    unsafe extern "system" fn data_obj_enum_d_advise(
        _this: *mut c_void,
        ppenum: *mut *mut c_void,
    ) -> HResult {
        if !ppenum.is_null() {
            unsafe {
                *ppenum = null_mut();
            }
        }
        OLE_E_ADVISENOTSUPPORTED
    }

    #[repr(C)]
    struct IEnumFormatEtcVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        next: unsafe extern "system" fn(*mut c_void, u32, *mut FormatEtc, *mut u32) -> HResult,
        skip: unsafe extern "system" fn(*mut c_void, u32) -> HResult,
        reset: unsafe extern "system" fn(*mut c_void) -> HResult,
        clone: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HResult,
    }

    #[repr(C)]
    struct FormatEtcEnumerator {
        vtbl: *const IEnumFormatEtcVtbl,
        ref_count: AtomicU32,
        formats: Vec<FormatEtc>,
        pos: std::sync::atomic::AtomicUsize,
    }

    static ENUM_FORMAT_ETC_VTBL: IEnumFormatEtcVtbl = IEnumFormatEtcVtbl {
        query_interface: enum_query_interface,
        add_ref: enum_add_ref,
        release: enum_release,
        next: enum_next,
        skip: enum_skip,
        reset: enum_reset,
        clone: enum_clone,
    };

    impl FormatEtcEnumerator {
        fn new_raw(formats: Vec<FormatEtc>, pos: usize) -> *mut Self {
            Box::into_raw(Box::new(Self {
                vtbl: &ENUM_FORMAT_ETC_VTBL,
                ref_count: AtomicU32::new(1),
                formats,
                pos: std::sync::atomic::AtomicUsize::new(pos),
            }))
        }
    }

    unsafe extern "system" fn enum_query_interface(
        this: *mut c_void,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> HResult {
        if ppv.is_null() || riid.is_null() {
            return E_POINTER;
        }
        let iid = unsafe { *riid };
        if iid == IID_IUNKNOWN || iid == IID_IENUMFORMATETC {
            unsafe {
                *ppv = this;
                enum_add_ref(this);
            }
            S_OK
        } else {
            unsafe {
                *ppv = null_mut();
            }
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn enum_add_ref(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn enum_release(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            unsafe {
                drop(Box::from_raw(this as *mut FormatEtcEnumerator));
            }
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn enum_next(
        this: *mut c_void,
        celt: u32,
        rgelt: *mut FormatEtc,
        pcelt_fetched: *mut u32,
    ) -> HResult {
        if rgelt.is_null() {
            return E_INVALIDARG;
        }
        if celt != 1 && pcelt_fetched.is_null() {
            return E_INVALIDARG;
        }
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        let mut copied = 0u32;
        while copied < celt {
            let idx = obj.pos.load(Ordering::Relaxed);
            if idx >= obj.formats.len() {
                break;
            }
            obj.pos.store(idx + 1, Ordering::Relaxed);
            unsafe {
                *rgelt.add(copied as usize) = obj.formats[idx];
            }
            copied += 1;
        }
        if !pcelt_fetched.is_null() {
            unsafe {
                *pcelt_fetched = copied;
            }
        }
        if copied == celt { S_OK } else { S_FALSE }
    }

    unsafe extern "system" fn enum_skip(this: *mut c_void, celt: u32) -> HResult {
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        let cur = obj.pos.load(Ordering::Relaxed);
        let next = cur.saturating_add(celt as usize);
        if next <= obj.formats.len() {
            obj.pos.store(next, Ordering::Relaxed);
            S_OK
        } else {
            obj.pos.store(obj.formats.len(), Ordering::Relaxed);
            S_FALSE
        }
    }

    unsafe extern "system" fn enum_reset(this: *mut c_void) -> HResult {
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        obj.pos.store(0, Ordering::Relaxed);
        S_OK
    }

    unsafe extern "system" fn enum_clone(this: *mut c_void, ppenum: *mut *mut c_void) -> HResult {
        if ppenum.is_null() {
            return E_POINTER;
        }
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        let cloned = FormatEtcEnumerator::new_raw(
            obj.formats.clone(),
            obj.pos.load(Ordering::Relaxed),
        );
        unsafe {
            *ppenum = cloned as *mut c_void;
        }
        S_OK
    }

    #[repr(C)]
    struct IStreamVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        read: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32) -> HResult,
        write: unsafe extern "system" fn(*mut c_void, *const c_void, u32, *mut u32) -> HResult,
        seek: unsafe extern "system" fn(*mut c_void, i64, u32, *mut u64) -> HResult,
        set_size: unsafe extern "system" fn(*mut c_void, u64) -> HResult,
        copy_to:
            unsafe extern "system" fn(*mut c_void, *mut c_void, u64, *mut u64, *mut u64) -> HResult,
        commit: unsafe extern "system" fn(*mut c_void, u32) -> HResult,
        revert: unsafe extern "system" fn(*mut c_void) -> HResult,
        lock_region: unsafe extern "system" fn(*mut c_void, u64, u64, u32) -> HResult,
        unlock_region: unsafe extern "system" fn(*mut c_void, u64, u64, u32) -> HResult,
        stat: unsafe extern "system" fn(*mut c_void, *mut StatStg, u32) -> HResult,
        clone: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HResult,
    }

    #[repr(C)]
    struct RemoteFileStream {
        vtbl: *const IStreamVtbl,
        ref_count: AtomicU32,
        entry: VirtualClipboardEntry,
        core: std::sync::Mutex<StreamReaderCore>,
    }

    static STREAM_VTBL: IStreamVtbl = IStreamVtbl {
        query_interface: stream_query_interface,
        add_ref: stream_add_ref,
        release: stream_release,
        read: stream_read,
        write: stream_write,
        seek: stream_seek,
        set_size: stream_set_size,
        copy_to: stream_copy_to,
        commit: stream_commit,
        revert: stream_revert,
        lock_region: stream_lock_region,
        unlock_region: stream_unlock_region,
        stat: stream_stat,
        clone: stream_clone,
    };

    impl RemoteFileStream {
        fn new_raw(
            entry: VirtualClipboardEntry,
            handle: super::VirtualFileStreamHandle,
        ) -> *mut Self {
            let total_size = entry.size;
            Box::into_raw(Box::new(Self {
                vtbl: &STREAM_VTBL,
                ref_count: AtomicU32::new(1),
                entry,
                core: std::sync::Mutex::new(StreamReaderCore::new(handle, total_size)),
            }))
        }
    }

    unsafe extern "system" fn stream_query_interface(
        this: *mut c_void,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> HResult {
        if ppv.is_null() || riid.is_null() {
            return E_POINTER;
        }
        let iid = unsafe { *riid };
        if iid == IID_IUNKNOWN || iid == IID_ISEQUENTIALSTREAM || iid == IID_ISTREAM {
            unsafe {
                *ppv = this;
                stream_add_ref(this);
            }
            S_OK
        } else {
            unsafe {
                *ppv = null_mut();
            }
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn stream_add_ref(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const RemoteFileStream) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn stream_release(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const RemoteFileStream) };
        let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            unsafe {
                drop(Box::from_raw(this as *mut RemoteFileStream));
            }
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn stream_read(
        this: *mut c_void,
        pv: *mut c_void,
        cb: u32,
        pcb_read: *mut u32,
    ) -> HResult {
        if pv.is_null() && cb > 0 {
            return STG_E_INVALIDPOINTER;
        }
        if !pcb_read.is_null() {
            unsafe {
                *pcb_read = 0;
            }
        }
        if cb == 0 {
            return S_OK;
        }
        let obj = unsafe { &*(this as *const RemoteFileStream) };
        let Ok(mut core) = obj.core.lock() else {
            return E_FAIL;
        };
        let dest = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        match core.read_into(dest) {
            Ok(n) => {
                if !pcb_read.is_null() {
                    unsafe {
                        *pcb_read = n as u32;
                    }
                }
                if n == 0 { S_FALSE } else { S_OK }
            }
            Err(_) => E_FAIL,
        }
    }

    unsafe extern "system" fn stream_write(
        _this: *mut c_void,
        _pv: *const c_void,
        _cb: u32,
        _pcb_written: *mut u32,
    ) -> HResult {
        STG_E_INVALIDFUNCTION
    }

    unsafe extern "system" fn stream_seek(
        this: *mut c_void,
        dlib_move: i64,
        dw_origin: u32,
        plib_new_position: *mut u64,
    ) -> HResult {
        let obj = unsafe { &*(this as *const RemoteFileStream) };
        let Ok(core) = obj.core.lock() else {
            return E_FAIL;
        };
        match core.seek_position(dlib_move, dw_origin) {
            Ok(pos) => {
                if !plib_new_position.is_null() {
                    unsafe {
                        *plib_new_position = pos;
                    }
                }
                S_OK
            }
            Err(()) => STG_E_INVALIDFUNCTION,
        }
    }

    unsafe extern "system" fn stream_set_size(_this: *mut c_void, _lib_new_size: u64) -> HResult {
        STG_E_INVALIDFUNCTION
    }

    unsafe extern "system" fn stream_copy_to(
        _this: *mut c_void,
        _pstm: *mut c_void,
        _cb: u64,
        _pcb_read: *mut u64,
        _pcb_written: *mut u64,
    ) -> HResult {
        E_NOTIMPL
    }

    unsafe extern "system" fn stream_commit(_this: *mut c_void, _grf_commit_flags: u32) -> HResult {
        S_OK
    }

    unsafe extern "system" fn stream_revert(_this: *mut c_void) -> HResult {
        E_NOTIMPL
    }

    unsafe extern "system" fn stream_lock_region(
        _this: *mut c_void,
        _lib_offset: u64,
        _cb: u64,
        _dw_lock_type: u32,
    ) -> HResult {
        STG_E_INVALIDFUNCTION
    }

    unsafe extern "system" fn stream_unlock_region(
        _this: *mut c_void,
        _lib_offset: u64,
        _cb: u64,
        _dw_lock_type: u32,
    ) -> HResult {
        STG_E_INVALIDFUNCTION
    }

    unsafe extern "system" fn stream_stat(
        this: *mut c_void,
        pstatstg: *mut StatStg,
        grf_stat_flag: u32,
    ) -> HResult {
        if pstatstg.is_null() {
            return STG_E_INVALIDPOINTER;
        }
        let obj = unsafe { &*(this as *const RemoteFileStream) };
        let mtime = if obj.entry.last_modified_ms > 0 {
            let (low, high) = unix_ms_to_filetime(obj.entry.last_modified_ms);
            FileTime {
                dw_low_date_time: low,
                dw_high_date_time: high,
            }
        } else {
            FileTime::default()
        };

        let mut pwcs_name = null_mut();
        if grf_stat_flag & STATFLAG_NONAME == 0 {
            let base = obj
                .entry
                .rel_path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("file");
            let mut wide: Vec<u16> = base.encode_utf16().collect();
            wide.push(0);
            let byte_len = wide.len() * 2;
            let mem = unsafe { CoTaskMemAlloc(byte_len) } as *mut u16;
            if !mem.is_null() {
                unsafe {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), mem, wide.len());
                }
                pwcs_name = mem;
            }
        }

        unsafe {
            *pstatstg = StatStg {
                pwcs_name,
                type_: STGTY_STREAM,
                cb_size: obj.entry.size,
                mtime,
                ctime: FileTime::default(),
                atime: FileTime::default(),
                grf_mode: 0,
                grf_locks_supported: 0,
                clsid: Guid {
                    data1: 0,
                    data2: 0,
                    data3: 0,
                    data4: [0; 8],
                },
                grf_state_bits: 0,
                reserved: 0,
            };
        }
        S_OK
    }

    unsafe extern "system" fn stream_clone(_this: *mut c_void, _ppstm: *mut *mut c_void) -> HResult {
        E_NOTIMPL
    }

    struct SetClipboardRequest {
        entries: Vec<VirtualClipboardEntry>,
        provider: Arc<dyn VirtualFileProvider>,
        reply: mpsc::SyncSender<Result<String>>,
    }

    struct StaClipboardClient {
        hwnd: usize,
    }

    static STA_CLIPBOARD: OnceLock<Result<StaClipboardClient, String>> = OnceLock::new();

    fn apply_virtual_clipboard(
        entries: Vec<VirtualClipboardEntry>,
        provider: Arc<dyn VirtualFileProvider>,
    ) -> Result<String> {
        let data_obj = VirtualDataObject::new_raw(entries, provider);
        let hr = unsafe { OleSetClipboard(data_obj as *mut c_void) };
        // OleSetClipboard AddRefs on success; release our initial creation reference either way.
        unsafe {
            data_obj_release(data_obj as *mut c_void);
        }
        ensure!(
            hr == S_OK,
            "OleSetClipboard gagal (HRESULT 0x{:08X}).",
            hr as u32
        );
        Ok(unsafe { GetClipboardSequenceNumber() }.to_string())
    }

    fn get_sta_client() -> Result<&'static StaClipboardClient> {
        let state = STA_CLIPBOARD.get_or_init(|| {
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize, String>>(1);
            thread::Builder::new()
                .name("rdp-ole-clipboard".to_string())
                .spawn(move || {
                    let ole_hr = unsafe { OleInitialize(null_mut()) };
                    if ole_hr < 0 {
                        let _ = ready_tx.send(Err(format!(
                            "OleInitialize gagal (HRESULT 0x{:08X}).",
                            ole_hr as u32
                        )));
                        return;
                    }
                    let cls: Vec<u16> = "STATIC\0".encode_utf16().collect();
                    let title: Vec<u16> = "RdpVirtualClipboard\0".encode_utf16().collect();
                    let hwnd = unsafe {
                        CreateWindowExW(
                            0,
                            cls.as_ptr(),
                            title.as_ptr(),
                            0,
                            0,
                            0,
                            0,
                            0,
                            HWND_MESSAGE,
                            null_mut(),
                            null_mut(),
                            null_mut(),
                        )
                    };
                    if hwnd.is_null() {
                        let _ = ready_tx
                            .send(Err("Gagal membuat hidden window untuk OLE clipboard.".to_string()));
                        return;
                    }
                    let _ = ready_tx.send(Ok(hwnd as usize));

                    let mut msg = Msg {
                        hwnd: null_mut(),
                        message: 0,
                        w_param: 0,
                        l_param: 0,
                        time: 0,
                        pt_x: 0,
                        pt_y: 0,
                    };
                    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                        if msg.message == WM_APP_SET_VIRTUAL_CLIPBOARD {
                            let req_ptr = msg.l_param as *mut SetClipboardRequest;
                            if !req_ptr.is_null() {
                                let req = unsafe { Box::from_raw(req_ptr) };
                                let result = apply_virtual_clipboard(req.entries, req.provider);
                                let _ = req.reply.send(result);
                            }
                            continue;
                        }
                        unsafe {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                })
                .map_err(|error| format!("Gagal membuat thread clipboard OLE: {error}"))?;

            let hwnd = ready_rx
                .recv()
                .map_err(|_| "Thread clipboard OLE berhenti sebelum siap.".to_string())??;
            Ok(StaClipboardClient { hwnd })
        });
        state.as_ref().map_err(|msg| anyhow::anyhow!("{msg}"))
    }

    pub fn set_virtual_clipboard_files(
        entries: Vec<VirtualClipboardEntry>,
        provider: Arc<dyn VirtualFileProvider>,
    ) -> Result<String> {
        ensure!(!entries.is_empty(), "Tidak ada item untuk disalin ke clipboard.");
        let client = get_sta_client()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<String>>(1);
        let req_ptr = Box::into_raw(Box::new(SetClipboardRequest {
            entries,
            provider,
            reply: reply_tx,
        }));
        let posted = unsafe {
            PostMessageW(
                client.hwnd as *mut c_void,
                WM_APP_SET_VIRTUAL_CLIPBOARD,
                0,
                req_ptr as isize,
            )
        };
        if posted == 0 {
            unsafe {
                drop(Box::from_raw(req_ptr));
            }
            anyhow::bail!("Gagal mengirim pesan ke thread clipboard OLE.");
        }
        reply_rx
            .recv()
            .context("Thread clipboard OLE tidak merespons.")?
    }
}

pub fn is_supported() -> bool {
    cfg!(target_os = "windows")
}

#[cfg(target_os = "windows")]
pub fn set_virtual_clipboard_files(
    entries: Vec<VirtualClipboardEntry>,
    provider: Arc<dyn VirtualFileProvider>,
) -> Result<String> {
    win_ole::set_virtual_clipboard_files(entries, provider)
}

#[cfg(not(target_os = "windows"))]
pub fn set_virtual_clipboard_files(
    _entries: Vec<VirtualClipboardEntry>,
    _provider: Arc<dyn VirtualFileProvider>,
) -> Result<String> {
    anyhow::bail!("Virtual clipboard hanya didukung di Windows.")
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::{
        StreamChunk, StreamReaderCore, VirtualClipboardEntry, VirtualFileProvider,
        VirtualFileStreamHandle, build_file_group_descriptor_w, unix_ms_to_filetime,
    };

    #[test]
    fn file_group_descriptor_w_encodes_exact_592_byte_entries_and_backslashes() {
        assert_eq!(unix_ms_to_filetime(0), (0xD53E_8000, 0x019D_B1DE));

        let entries = vec![
            VirtualClipboardEntry {
                rel_path: "backup/sub".to_string(),
                size: 0,
                last_modified_ms: 0,
                is_directory: true,
            },
            VirtualClipboardEntry {
                rel_path: "backup/sub/dump.sql".to_string(),
                size: 0x0000_0002_0000_0040, // > 8 GiB test for high/low split
                last_modified_ms: 1_700_000_000_000,
                is_directory: false,
            },
        ];

        let raw = build_file_group_descriptor_w(&entries);
        assert_eq!(raw.len(), 4 + 2 * 592);
        assert_eq!(u32::from_le_bytes(raw[0..4].try_into().unwrap()), 2);

        let d0 = &raw[4..4 + 592];
        let attr0 = u32::from_le_bytes(d0[36..40].try_into().unwrap());
        assert_eq!(attr0, 0x10);

        let d1 = &raw[4 + 592..4 + 2 * 592];
        let attr1 = u32::from_le_bytes(d1[36..40].try_into().unwrap());
        let size_hi = u32::from_le_bytes(d1[64..68].try_into().unwrap());
        let size_lo = u32::from_le_bytes(d1[68..72].try_into().unwrap());
        assert_eq!(attr1, 0x80);
        assert_eq!(size_hi, 2);
        assert_eq!(size_lo, 0x40);

        let utf16: Vec<u16> = d1[72..72 + 38]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let name = String::from_utf16(&utf16).unwrap();
        assert_eq!(name, "backup\\sub\\dump.sql");
    }

    #[test]
    fn stream_reader_core_streams_chunks_handles_pre_read_seek_and_cancels_on_drop() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tx.try_send(StreamChunk::Data(b"hello ".to_vec())).unwrap();
        tx.try_send(StreamChunk::Data(b"world!".to_vec())).unwrap();
        tx.try_send(StreamChunk::Eof).unwrap();

        let mut core = StreamReaderCore::new(
            VirtualFileStreamHandle {
                rx,
                cancel: Some(Box::new(move || {
                    flag.store(true, Ordering::SeqCst);
                })),
            },
            12,
        );

        assert_eq!(core.seek_position(0, 2), Ok(12)); // SEEK_END probe before reading
        assert_eq!(core.seek_position(0, 0), Ok(0));  // SEEK_SET rewind

        let mut out = [0u8; 4];
        assert_eq!(core.read_into(&mut out).unwrap(), 4);
        assert_eq!(&out, b"hell");
        assert_eq!(core.read_into(&mut out).unwrap(), 2);
        assert_eq!(&out[..2], b"o ");
        assert_eq!(core.read_into(&mut out).unwrap(), 4);
        assert_eq!(&out, b"worl");
        assert_eq!(core.read_into(&mut out).unwrap(), 2);
        assert_eq!(&out[..2], b"d!");
        assert_eq!(core.read_into(&mut out).unwrap(), 0);
        drop(core);
        assert!(!cancelled.load(Ordering::SeqCst)); // completed cleanly -> cancel not fired

        // Aborted before EOF triggers cancel on Drop
        let aborted = Arc::new(AtomicBool::new(false));
        let abort_flag = Arc::clone(&aborted);
        let (_tx2, rx2) = tokio::sync::mpsc::channel(4);
        let core2 = StreamReaderCore::new(
            VirtualFileStreamHandle {
                rx: rx2,
                cancel: Some(Box::new(move || {
                    abort_flag.store(true, Ordering::SeqCst);
                })),
            },
            100,
        );
        drop(core2);
        assert!(aborted.load(Ordering::SeqCst));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_com_idataobject_and_istream_roundtrip() {
        use std::ffi::c_void;
        use std::ptr::null_mut;
        use super::win_ole::{FormatEtc, Guid, StatStg, StgMedium, VirtualDataObject};

        struct MockProvider;
        impl VirtualFileProvider for MockProvider {
            fn open_stream(&self, index: usize) -> anyhow::Result<VirtualFileStreamHandle> {
                assert_eq!(index, 0);
                let (tx, rx) = tokio::sync::mpsc::channel(8);
                tx.try_send(StreamChunk::Data(b"SQL-CHUNK-1;".to_vec())).unwrap();
                tx.try_send(StreamChunk::Data(b"SQL-CHUNK-2".to_vec())).unwrap();
                tx.try_send(StreamChunk::Eof).unwrap();
                Ok(VirtualFileStreamHandle { rx, cancel: None })
            }
        }

        let entries = vec![VirtualClipboardEntry {
            rel_path: "backup/test.sql".to_string(),
            size: 23,
            last_modified_ms: 1_700_000_000_000,
            is_directory: false,
        }];
        let data_obj = VirtualDataObject::new_raw(entries, Arc::new(MockProvider));
        let vtbl = unsafe { &*(*data_obj).vtbl };

        // 1. EnumFormatEtc lists 3 formats
        let mut enum_ptr: *mut c_void = null_mut();
        assert_eq!(unsafe { (vtbl.enum_format_etc)(data_obj as *mut c_void, 1, &mut enum_ptr) }, 0);
        assert!(!enum_ptr.is_null());

        #[repr(C)]
        struct VtblHead {
            qi: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
            add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
            next: unsafe extern "system" fn(*mut c_void, u32, *mut FormatEtc, *mut u32) -> i32,
        }
        let enum_vtbl = unsafe { &*(*(enum_ptr as *const *const VtblHead)) };
        let mut fetched_fmt = [FormatEtc {
            cf_format: 0,
            ptd: null_mut(),
            dw_aspect: 0,
            lindex: 0,
            tymed: 0,
        }; 3];
        let mut count = 0u32;
        assert_eq!(unsafe { (enum_vtbl.next)(enum_ptr, 3, fetched_fmt.as_mut_ptr(), &mut count) }, 0);
        assert_eq!(count, 3);
        unsafe {
            (enum_vtbl.release)(enum_ptr);
        }

        // 2. QueryGetData allows lindex = -1 and lindex = 0 for FileContents
        let mut fc_probe = fetched_fmt[1];
        fc_probe.lindex = -1;
        assert_eq!(unsafe { (vtbl.query_get_data)(data_obj as *mut c_void, &fc_probe) }, 0);
        fc_probe.lindex = 0;
        assert_eq!(unsafe { (vtbl.query_get_data)(data_obj as *mut c_void, &fc_probe) }, 0);

        // 3. GetData for FileGroupDescriptorW
        let mut med_fgd = StgMedium { tymed: 0, data: null_mut(), p_unk_for_release: null_mut() };
        assert_eq!(unsafe { (vtbl.get_data)(data_obj as *mut c_void, &fetched_fmt[0], &mut med_fgd) }, 0);
        assert_eq!(med_fgd.tymed, 1);
        unsafe {
            super::win_ole::GlobalFree(med_fgd.data);
        }

        // 4. GetData for Preferred DropEffect
        let mut med_eff = StgMedium { tymed: 0, data: null_mut(), p_unk_for_release: null_mut() };
        assert_eq!(unsafe { (vtbl.get_data)(data_obj as *mut c_void, &fetched_fmt[2], &mut med_eff) }, 0);
        assert_eq!(med_eff.tymed, 1);
        unsafe {
            super::win_ole::GlobalFree(med_eff.data);
        }

        // 5. GetData for FileContents -> IStream Stat, Seek, Read, Release
        let mut med_stm = StgMedium { tymed: 0, data: null_mut(), p_unk_for_release: null_mut() };
        assert_eq!(unsafe { (vtbl.get_data)(data_obj as *mut c_void, &fc_probe, &mut med_stm) }, 0);
        assert_eq!(med_stm.tymed, 4);
        assert!(!med_stm.data.is_null());

        #[repr(C)]
        struct IStreamHead {
            qi: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
            add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
            read: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32) -> i32,
            write: unsafe extern "system" fn(*mut c_void, *const c_void, u32, *mut u32) -> i32,
            seek: unsafe extern "system" fn(*mut c_void, i64, u32, *mut u64) -> i32,
            set_size: unsafe extern "system" fn(*mut c_void, u64) -> i32,
            copy_to: unsafe extern "system" fn(*mut c_void, *mut c_void, u64, *mut u64, *mut u64) -> i32,
            commit: unsafe extern "system" fn(*mut c_void, u32) -> i32,
            revert: unsafe extern "system" fn(*mut c_void) -> i32,
            lock: unsafe extern "system" fn(*mut c_void, u64, u64, u32) -> i32,
            unlock: unsafe extern "system" fn(*mut c_void, u64, u64, u32) -> i32,
            stat: unsafe extern "system" fn(*mut c_void, *mut StatStg, u32) -> i32,
        }
        let stm = med_stm.data;
        let stm_vtbl = unsafe { &*(*(stm as *const *const IStreamHead)) };

        let mut stat: StatStg = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { (stm_vtbl.stat)(stm, &mut stat, 1) }, 0);
        assert_eq!(stat.cb_size, 23);

        let mut end_pos = 0u64;
        assert_eq!(unsafe { (stm_vtbl.seek)(stm, 0, 2, &mut end_pos) }, 0);
        assert_eq!(end_pos, 23);
        let mut start_pos = 99u64;
        assert_eq!(unsafe { (stm_vtbl.seek)(stm, 0, 0, &mut start_pos) }, 0);
        assert_eq!(start_pos, 0);

        let mut collected = Vec::new();
        let mut buf = [0u8; 8];
        loop {
            let mut got = 0u32;
            let hr = unsafe { (stm_vtbl.read)(stm, buf.as_mut_ptr() as *mut c_void, buf.len() as u32, &mut got) };
            assert!(hr == 0 || hr == 1);
            if got == 0 {
                break;
            }
            collected.extend_from_slice(&buf[..got as usize]);
        }
        assert_eq!(collected, b"SQL-CHUNK-1;SQL-CHUNK-2");

        assert_eq!(unsafe { (stm_vtbl.release)(stm) }, 0);
        assert_eq!(unsafe { (vtbl.release)(data_obj as *mut c_void) }, 0);
    }
}
