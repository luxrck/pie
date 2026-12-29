//! Non-activating, click-through layered window. Keep it invisible until
//! Windows accepts the capture exclusion and the first frame is ready.
use super::Dpi;
use crate::cursor::{Pixels, SIZE, TIP};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, POINT, SIZE as Extent},
        Graphics::Gdi::*,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

pub(crate) struct Overlay {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    _dpi: Dpi,
}

impl Overlay {
    pub(crate) fn new() -> Result<(Self, (i32, i32)), String> {
        let dpi = Dpi::enter()?;
        let mut pos = POINT::default();
        // SAFETY: All handles belong to this thread. Drop cleans up even
        // partially initialized resources if any setup step fails.
        unsafe {
            GetPhysicalCursorPos(&mut pos).map_err(|e| e.to_string())?;
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Pie Dive cursor"),
                WS_POPUP,
                0,
                0,
                SIZE as i32,
                SIZE as i32,
                None,
                None,
                None,
                None,
            )
            .map_err(|e| e.to_string())?;
            let mut overlay = Self {
                hwnd,
                dc: CreateCompatibleDC(None),
                bitmap: HBITMAP::default(),
                old: HGDIOBJ::default(),
                bits: std::ptr::null_mut(),
                _dpi: dpi,
            };
            if overlay.dc.is_invalid() {
                return Err("cursor_dc_failed".into());
            }
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).map_err(|e| e.to_string())?;
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: SIZE as i32,
                    biHeight: -(SIZE as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            overlay.bitmap =
                CreateDIBSection(Some(overlay.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
                    .map_err(|e| e.to_string())?;
            overlay.bits = bits.cast();
            overlay.old = SelectObject(overlay.dc, overlay.bitmap.into());
            if bits.is_null() || overlay.old.is_invalid() {
                return Err("cursor_bitmap_failed".into());
            }
            Ok((overlay, (pos.x, pos.y)))
        }
    }

    pub(crate) fn id(&self) -> isize {
        self.hwnd.0 as isize
    }

    pub(crate) fn show(&mut self, (x, y): (i32, i32), pixels: &Pixels) -> Result<(), String> {
        let dest = POINT {
            x: x.saturating_sub(TIP),
            y: y.saturating_sub(TIP),
        };
        let size = Extent {
            cx: SIZE as i32,
            cy: SIZE as i32,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: Top-down 32-bit DIB with SIZE * SIZE pixels, owned for
        // the lifetime of self. UpdateLayeredWindow copies the bitmap.
        unsafe {
            let dst = std::slice::from_raw_parts_mut(self.bits, pixels.len());
            dst.copy_from_slice(pixels);
            for px in dst.as_chunks_mut::<4>().0.iter_mut() {
                px.swap(0, 2);
            }
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&dest),
                Some(&size),
                Some(self.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .map_err(|e| e.to_string())?;
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
            .map_err(|e| e.to_string())
        }
    }

    pub(crate) fn pump(&self) {
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            if !self.old.is_invalid() {
                SelectObject(self.dc, self.old);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
            if !self.dc.is_invalid() {
                let _ = DeleteDC(self.dc);
            }
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
