include!("icon_render.rs");

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, GetDC, ReleaseDC,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, GCLP_HICON, GCLP_HICONSM, GetSystemMetrics, HICON, ICON_BIG, ICON_SMALL,
    ICONINFO, SM_CXSMICON, SendMessageW, SetClassLongPtrW, WM_SETICON,
};

unsafe fn create_hicon_from_bgra(size: i32, pixels: &[u32]) -> HICON {
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size,
        biHeight: -size, // top-down DIB
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };

    unsafe {
        let hdc = GetDC(None);
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(color_bmp) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            let _ = ReleaseDC(None, hdc);
            return HICON::default();
        };

        if !bits.is_null() {
            let dst = std::slice::from_raw_parts_mut(bits as *mut u32, (size * size) as usize);
            dst.copy_from_slice(pixels);
        }

        let mask_bmp = CreateBitmap(size, size, 1, 1, None);
        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let hicon = CreateIconIndirect(&ii).unwrap_or_default();

        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask_bmp.into());
        let _ = ReleaseDC(None, hdc);
        hicon
    }
}

/// Creates the scaled-down high-contrast tray icon sized for the current Windows DPI.
pub unsafe fn create_tray_hicon() -> HICON {
    let sm = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 32);
    let pixels = render_icon_bgra(sm as usize, true);
    unsafe { create_hicon_from_bgra(sm, &pixels) }
}

/// Applies both the large (64x64 taskbar/Alt-Tab) and small (titlebar) icons to a Win32 window
/// and its window class so the Windows taskbar item updates immediately.
pub fn apply_window_icon(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        let big_pixels = render_icon_bgra(64, false);
        let big_icon = create_hicon_from_bgra(64, &big_pixels);
        if !big_icon.0.is_null() {
            let _ = SetClassLongPtrW(hwnd, GCLP_HICON, big_icon.0 as isize);
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(big_icon.0 as isize)),
            );
        }

        let sm = GetSystemMetrics(SM_CXSMICON).clamp(16, 32);
        let small_pixels = render_icon_bgra(sm as usize, true);
        let small_icon = create_hicon_from_bgra(sm, &small_pixels);
        if !small_icon.0.is_null() {
            let _ = SetClassLongPtrW(hwnd, GCLP_HICONSM, small_icon.0 as isize);
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(small_icon.0 as isize)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_main_and_tray_icons_with_transparent_corners_and_green_blades() {
        for (size, compact) in [(64usize, false), (16usize, true)] {
            let px = render_icon_bgra(size, compact);
            assert_eq!(px.len(), size * size);
            assert_eq!(px[0] >> 24, 0);
            let center = px[(size / 2) * size + (size / 2)];
            assert!(center >> 24 > 200);
            let green_count = px
                .iter()
                .filter(|&&c| {
                    let a = (c >> 24) & 0xff;
                    let r = (c >> 16) & 0xff;
                    let g = (c >> 8) & 0xff;
                    let b = c & 0xff;
                    a > 128 && g > r + 20 && g > b + 40
                })
                .count();
            assert!(green_count > 0, "expected green turbine pixels at size {size}");
        }
    }
}
