//! Click-through AppKit overlay on the helper process main thread.
use crate::cursor::{Pixels, SIZE, TIP};
use objc2::{
    AnyThread, MainThreadMarker, MainThreadOnly,
    rc::{Retained, autoreleasepool},
};
use objc2_app_kit::*;
use objc2_foundation::{NSDate, NSPoint, NSRect, NSRunLoop, NSSize, NSString};
use std::sync::atomic::{AtomicU32, Ordering};

static OVERLAY: AtomicU32 = AtomicU32::new(0);
pub fn set_window_id(id: u32) {
    OVERLAY.store(id, Ordering::Release);
}
pub(super) fn window_id() -> u32 {
    OVERLAY.load(Ordering::Acquire)
}

pub(crate) struct Overlay {
    panel: Retained<NSPanel>,
    view: Retained<NSImageView>,
    mtm: MainThreadMarker,
}

impl Overlay {
    pub(crate) fn new() -> Result<(Self, (i32, i32)), String> {
        let mtm = MainThreadMarker::new().ok_or("cursor_requires_main_thread")?;
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        let size = NSSize::new(SIZE as f64, SIZE as f64);
        let rect = NSRect::new(NSPoint::new(0., 0.), size);
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect,
            NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setTitle(&NSString::from_str("Pie Dive cursor"));
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setIgnoresMouseEvents(true);
        panel.setHidesOnDeactivate(false);
        panel.setHasShadow(false);
        panel.setLevel(1000);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        let view = NSImageView::initWithFrame(NSImageView::alloc(mtm), rect);
        panel.setContentView(Some(&view));
        let top = || NSScreen::screens(mtm).objectAtIndex(0).frame().size.height;
        let mouse = NSEvent::mouseLocation();

        let point = (mouse.x.round() as i32, (top() - mouse.y).round() as i32);
        Ok((Self { panel, view, mtm }, point))
    }

    pub(crate) fn id(&self) -> isize {
        self.panel.windowNumber()
    }

    pub(crate) fn show(&mut self, (x, y): (i32, i32), pixels: &Pixels) -> Result<(), String> {
        autoreleasepool(|_| {
            let top = NSScreen::screens(self.mtm)
                .objectAtIndex(0)
                .frame()
                .size
                .height;
            let size = SIZE as isize;
            // SAFETY: AppKit allocates the backing store for a null plane list.
            // The explicit stride matches the shared premultiplied RGBA buffer.
            let rep = unsafe {
                NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                    NSBitmapImageRep::alloc(), std::ptr::null_mut(), size, size, 8, 4, true, false,
                    NSDeviceRGBColorSpace, 4 * size, 32,
                )
            }
            .ok_or("cursor_bitmap_failed")?;
            let data = rep.bitmapData();
            if data.is_null() {
                return Err("cursor_bitmap_failed".into());
            }
            unsafe {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), data, pixels.len());
            }
            let image =
                NSImage::initWithSize(NSImage::alloc(), NSSize::new(SIZE as f64, SIZE as f64));
            image.addRepresentation(&rep);
            self.view.setImage(Some(&image));
            self.panel.setFrameOrigin(NSPoint::new(
                f64::from(x) - f64::from(TIP),
                top - f64::from(y) - (SIZE as f64 - f64::from(TIP)),
            ));
            if !self.panel.isVisible() {
                self.panel.orderFrontRegardless();
            }
            self.panel.displayIfNeeded();
            Ok(())
        })
    }

    pub(crate) fn pump(&self) {
        autoreleasepool(|_| {
            NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.001))
        });
    }
}
