//! One macOS window stream. Never enqueue frames behind slow consumers.
use super::cursor;
use super::{CGPreflightScreenCaptureAccess, Result, Window, window_number};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::{
    AnyThread, DefinedClass, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyObject, ProtocolObject},
};
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGImage;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::CVImageBuffer;
use objc2_foundation::{NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCFrameStatus, SCScreenshotManager, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamDelegate, SCStreamFrameInfoStatus, SCStreamOutput,
    SCStreamOutputType, SCWindow,
};
use objc2_video_toolbox::VTCreateCGImageFromCVPixelBuffer;
use std::{
    ptr::NonNull,
    sync::{Condvar, Mutex},
    time::Duration,
};

// SAFETY: SCContentFilter is immutable after creation here. Transfer one
// retained reference from ScreenCaptureKit's callback to the calling thread.
struct Selected(Retained<SCContentFilter>);
unsafe impl Send for Selected {}

fn configuration(
    w: &Window,
    (width, height): (i32, i32),
) -> Result<(Retained<SCContentFilter>, Retained<SCStreamConfiguration>)> {
    if !objc2::available!(macos = 14.0) {
        return Err("capture_unsupported".into());
    }
    if !unsafe { CGPreflightScreenCaptureAccess() } {
        return Err("screen_capture_permission_required".into());
    }
    let id = window_number(w)?;
    let is_display = w.id.starts_with("display:");
    let pid = w.pid;
    let (tx, rx) = std::sync::mpsc::channel();
    // SAFETY: ScreenCaptureKit supplies borrowed callback arguments. Check
    // nullability and consume them synchronously. The API copies the block.
    unsafe {
        let content = RcBlock::new(move |list: *mut SCShareableContent, error: *mut NSError| {
            let Some(list) = list.as_ref() else {
                let _ = tx.send(Err(format!(
                    "shareable_content_failed: {:?}",
                    error.as_ref().map(|e| e.code())
                )));
                return;
            };
            if is_display {
                let overlay = cursor::window_id();
                let panel = super::panel_pid();
                let windows = list.windows();
                let excluded: Vec<_> = (0..windows.count())
                    .map(|i| windows.objectAtIndex(i))
                    .filter(|win| {
                        win.windowID() == overlay
                            || panel.is_some_and(|pid| {
                                win.owningApplication()
                                    .is_some_and(|app| app.processID() as u32 == pid)
                            })
                    })
                    .collect();
                let displays = list.displays();
                let result = (0..displays.count())
                    .map(|i| displays.objectAtIndex(i))
                    .find(|d| d.displayID() == id)
                    .map(|d| {
                        Selected(SCContentFilter::initWithDisplay_excludingWindows(
                            SCContentFilter::alloc(),
                            &d,
                            &objc2_foundation::NSArray::<SCWindow>::from_retained_slice(&excluded),
                        ))
                    })
                    .ok_or_else(|| "display_changed".to_string());
                let _ = tx.send(result);
                return;
            }
            let windows = list.windows();
            let Some(window) = (0..windows.count())
                .map(|i| windows.objectAtIndex(i))
                .find(|v| {
                    v.windowID() == id
                        && v.owningApplication()
                            .is_some_and(|a| a.processID() as u32 == pid)
                })
            else {
                let _ = tx.send(Err("window_not_capturable".into()));
                return;
            };
            let _ = tx.send(Ok(Selected(
                SCContentFilter::initWithDesktopIndependentWindow(
                    SCContentFilter::alloc(),
                    &window,
                ),
            )));
        });
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &content,
        );
        let window = rx
            .recv_timeout(std::time::Duration::from_secs(8))
            .map_err(|_| "capture_timeout")??;
        let filter = window.0;
        let config = SCStreamConfiguration::new();
        config.setWidth(width as usize);
        config.setHeight(height as usize);
        config.setScalesToFit(true);
        config.setIgnoreShadowsSingleWindow(true);
        config.setShowsCursor(false);
        if objc2::available!(macos = 14.2) {
            config.setIncludeChildWindows(false)
        }
        Ok((filter, config))
    }
}

fn encode_png(img: &CGImage, (width, height): (i32, i32)) -> Result<Vec<u8>> {
    if CGImage::width(Some(img)) != width as usize || CGImage::height(Some(img)) != height as usize
    {
        return Err("capture_size_changed".into());
    }
    let bitmap = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), img);
    // SAFETY: The empty properties dictionary has no keys of an invalid type.
    unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
    .map(|v| v.to_vec())
    .ok_or_else(|| "png_encoding_failed".into())
}

pub fn capture(w: &Window, pixels: (i32, i32)) -> Result<Vec<u8>> {
    let (filter, config) = configuration(w, pixels)?;
    let (tx, rx) = std::sync::mpsc::channel();
    // SAFETY: The framework copies the block. Consume the borrowed image in
    // the callback and send owned bytes, even if the caller already timed out.
    unsafe {
        let image = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
            let result = match image.as_ref() {
                None => Err(format!(
                    "capture_failed: {:?}",
                    error.as_ref().map(|e| e.code())
                )),
                Some(img) => encode_png(img, pixels),
            };
            let _ = tx.send(result);
        });
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            &filter,
            &config,
            Some(&image),
        );
    }
    rx.recv_timeout(std::time::Duration::from_secs(8))
        .map_err(|_| "capture_timeout")?
}

// SAFETY: Retaining the read-only screen buffer keeps its IOSurface out of
// the pool. We never mutate or lock its bytes and only encode on the consumer.
struct Pixels(CFRetained<CVImageBuffer>);
unsafe impl Send for Pixels {}

#[derive(Default)]
struct State {
    seq: u64,
    latest: Option<Pixels>,
    stopped: Option<String>,
}
#[derive(Default)]
struct Slot {
    state: Mutex<State>,
    changed: Condvar,
}

impl Slot {
    fn stop(&self, reason: String) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.latest = None;
        state.stopped = Some(reason);
        self.changed.notify_all();
    }
    fn update(&self, sample: &CMSampleBuffer) {
        // SAFETY: SCStream supplies a borrowed CMSampleBuffer. Its first
        // attachment is a dictionary keyed by SCStreamFrameInfo. Only the
        // status field is read, which ScreenCaptureKit defines as NSNumber.
        unsafe {
            if !sample.is_valid() {
                return;
            }
            let Some(attachments) = sample.sample_attachments_array(false) else {
                return;
            };
            if attachments.count() == 0 {
                return;
            }
            let Some(info) = attachments
                .value_at_index(0)
                .cast::<NSDictionary<NSString, AnyObject>>()
                .as_ref()
            else {
                return;
            };
            let Some(status) = info.objectForKey(SCStreamFrameInfoStatus) else {
                return;
            };
            let Some(status) = status.downcast_ref::<NSNumber>() else {
                return;
            };
            match SCFrameStatus(status.integerValue()) {
                SCFrameStatus::Complete => {}
                SCFrameStatus::Stopped => return self.stop("stream_stopped".into()),
                SCFrameStatus::Blank | SCFrameStatus::Suspended => {
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).latest = None;
                    return;
                }
                _ => return, // Idle and Started carry no new pixels.
            }
            let Some(buffer) = sample.image_buffer() else {
                return;
            };
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.stopped.is_none() {
                state.seq += 1;
                state.latest = Some(Pixels(buffer));
                self.changed.notify_all();
            }
        }
    }
    fn read(&self, after: u64, timeout: Duration) -> Result<(u64, Pixels)> {
        let state = self.state.lock().map_err(|_| "stream_unavailable")?;
        let (state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |s| {
                s.stopped.is_none() && (s.latest.is_none() || s.seq <= after)
            })
            .map_err(|_| "stream_unavailable")?;
        if let Some(reason) = &state.stopped {
            return Err(reason.clone());
        }
        // A blank/suspended stream invalidated a previously complete
        // frame. Never let consumers mistake this for an idle desktop.
        if state.latest.is_none() && state.seq != 0 {
            return Err("stream_suspended".into());
        }
        let buffer = state
            .latest
            .as_ref()
            .filter(|_| state.seq > after)
            .ok_or("frame_timeout")?;
        Ok((state.seq, Pixels(buffer.0.clone())))
    }
}

define_class!(
    #[unsafe(super=NSObject)]
    #[name = "PieCUStreamOutput"]
    #[ivars=Slot]
    struct Sink;
    unsafe impl NSObjectProtocol for Sink {}
    unsafe impl SCStreamOutput for Sink {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen {
                self.ivars().update(sample)
            }
        }
    }
    unsafe impl SCStreamDelegate for Sink {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            self.ivars()
                .stop(format!("stream_stopped: {}", error.code()));
        }
    }
);

pub(crate) struct Capture {
    stream: Retained<SCStream>,
    sink: Retained<Sink>,
    pixels: (i32, i32),
}

impl Capture {
    pub(crate) fn start(window: &Window, pixels: (i32, i32)) -> Result<Self> {
        let (filter, config) = configuration(window, pixels)?;
        let queue = DispatchQueue::new("pie.cu.frames", None);
        // SAFETY: All output callbacks run on a serial queue. The delegate
        // and output stay alive until the stream is stopped and detached.
        unsafe {
            config.setMinimumFrameInterval(CMTime::new(1, 8));
            config.setQueueDepth(4);
            config.setPixelFormat(u32::from_be_bytes(*b"BGRA"));
            let sink = Sink::alloc().set_ivars(Slot::default());
            let sink: Retained<Sink> = msg_send![super(sink), init];
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(ProtocolObject::from_ref(&*sink)),
            );
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*sink),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| format!("stream_output_failed: {}", e.code()))?;
            let capture = Self {
                stream,
                sink,
                pixels,
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let started = RcBlock::new(move |err: *mut NSError| {
                let _ = tx.send(err.as_ref().map(|e| e.code()));
            });
            capture
                .stream
                .startCaptureWithCompletionHandler(Some(&started));
            if let Some(code) = rx
                .recv_timeout(Duration::from_secs(8))
                .map_err(|_| "stream_start_timeout")?
            {
                return Err(format!("stream_start_failed: {code}"));
            }
            capture.sink.ivars().read(0, Duration::from_secs(5))?;
            Ok(capture)
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        let s = self
            .sink
            .ivars()
            .state
            .lock()
            .map_err(|_| "stream_unavailable")?;
        if let Some(e) = &s.stopped {
            return Err(e.clone());
        }
        if s.latest.is_none() {
            return Err("stream_suspended".into());
        }
        Ok(())
    }

    pub(crate) fn screenshot(&self, after: u64, timeout: Duration) -> Result<(u64, Vec<u8>)> {
        let (seq, pixels) = self.sink.ivars().read(after, timeout)?;
        // The consumer may be a long-lived Rust thread without an AppKit
        // run loop. Drain temporary image objects on every conversion so
        // their IOSurfaces return to ScreenCaptureKit's bounded queue.
        autoreleasepool(|_| {
            let mut raw = std::ptr::null_mut();
            // SAFETY: VideoToolbox writes a +1 retained CGImage. Keep the pixel
            // buffer alive through conversion, outside the slot lock.
            let img = unsafe {
                let code =
                    VTCreateCGImageFromCVPixelBuffer(&pixels.0, None, NonNull::from(&mut raw));
                if code != 0 {
                    return Err(format!("frame_conversion_failed: {code}"));
                }
                CFRetained::from_raw(NonNull::new(raw).ok_or("frame_conversion_failed")?)
            };
            Ok((seq, encode_png(&img, self.pixels)?))
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: The asynchronous completion owns only its sender. Bound
        // shutdown even when the window was closed or sharing already ended.
        unsafe {
            let (tx, rx) = std::sync::mpsc::channel();
            let stopped = RcBlock::new(move |_: *mut NSError| {
                let _ = tx.send(());
            });
            self.stream.stopCaptureWithCompletionHandler(Some(&stopped));
            let _ = rx.recv_timeout(Duration::from_secs(1));
            let _ = self.stream.removeStreamOutput_type_error(
                ProtocolObject::from_ref(&*self.sink),
                SCStreamOutputType::Screen,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspended_is_not_an_idle_frame() {
        let slot = Slot::default();
        slot.state.lock().unwrap().seq = 1;
        assert_eq!(
            slot.read(1, Duration::ZERO).err().as_deref(),
            Some("stream_suspended")
        );
    }

    #[test]
    fn stop_interrupts_frame_wait_and_remains_terminal() {
        let slot = Slot::default();
        assert_eq!(
            slot.read(0, Duration::ZERO).err().as_deref(),
            Some("frame_timeout")
        );
        std::thread::scope(|s| {
            let waiting = s.spawn(|| slot.read(1, Duration::from_secs(2)).err());
            slot.stop("stream_stopped".into());
            assert_eq!(waiting.join().unwrap().as_deref(), Some("stream_stopped"));
        });
        assert_eq!(
            slot.read(0, Duration::ZERO).err().as_deref(),
            Some("stream_stopped")
        );
    }
}
