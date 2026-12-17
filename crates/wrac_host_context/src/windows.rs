use super::HostVersion;
use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};

/// The installation directory only carries the major version. Read the fixed
/// version resource rather than relying on localized product strings. Missing
/// or unreadable metadata leaves the host identifiable without a version.
pub(super) fn file_version(path: &str) -> Option<HostVersion> {
    let path: Vec<_> = path.encode_utf16().chain([0]).collect();
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), std::ptr::null_mut()) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0_u8; size as usize];
    let mut info = std::ptr::null_mut();
    let mut len = 0;
    // The root value points into data. Copy the fixed header while the buffer
    // is alive, without assuming that its byte storage is aligned for the header.
    unsafe {
        if GetFileVersionInfoW(path.as_ptr(), 0, size, data.as_mut_ptr().cast()) == 0
            || VerQueryValueW(
                data.as_ptr().cast(),
                windows_sys::core::w!("\\"),
                &mut info,
                &mut len,
            ) == 0
            || info.is_null()
            || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let version = info.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        let ms = version.dwFileVersionMS;
        Some(HostVersion::major_minor((ms >> 16) as u16, ms as u16))
    }
}
