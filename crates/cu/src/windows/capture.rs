//! Window-scoped Windows Graphics Capture. Keep one GPU frame, read back on demand.
use super::{Dpi, Window, handle};
use crate::Result;
use std::{
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        Imaging::SoftwareBitmap,
    },
    Storage::Streams::{Buffer, DataReader},
    Win32::{
        Foundation::HMODULE,
        Graphics::{Direct3D::D3D_DRIVER_TYPE_HARDWARE, Direct3D11::*, Dxgi::IDXGIDevice},
        System::{
            Com::CoIncrementMTAUsage,
            WinRT::{
                Direct3D11::CreateDirect3D11DeviceFromDXGIDevice,
                Graphics::Capture::IGraphicsCaptureItemInterop,
            },
        },
    },
    core::{IInspectable, Interface, factory},
};

// windows-rs caches WinRT factories across threads and capture sessions.
// Keep one MTA reference until process exit, including between the status
// probe and the first screenshot. A per-Capture guard can invalidate those
// factories when the last sampler exits (Freefall e264420, win::init).
pub(super) fn ensure_mta() -> Result<()> {
    static MTA: std::sync::OnceLock<Result<()>> = std::sync::OnceLock::new();
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage() }.map(|_| ()).map_err(error))
        .clone()
}

fn error(e: windows::core::Error) -> String {
    format!("capture_failed: {e}")
}

pub(super) fn supported() -> bool {
    ensure_mta().is_ok()
        && GraphicsCaptureSession::IsSupported().unwrap_or(false)
        && device().is_ok()
}

fn device() -> windows::core::Result<IDirect3DDevice> {
    let mut d = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut d),
            None,
            None,
        )?;
        let dxgi: IDXGIDevice = d.ok_or_else(windows::core::Error::empty)?.cast()?;
        CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()
    }
}

struct Frame(Direct3D11CaptureFrame);
impl Drop for Frame {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

#[derive(Default)]
struct State {
    seq: u64,
    latest: Option<Arc<Frame>>,
    stopped: Option<String>,
    suspended: bool,
}
#[derive(Default)]
struct Slot {
    hwnd: Option<usize>,
    state: Mutex<State>,
    changed: Condvar,
}
impl Slot {
    fn minimized(&self) -> bool {
        self.hwnd
            .is_some_and(|h| unsafe { super::IsIconic(super::HWND(h as *mut _)).as_bool() })
    }

    fn arrived(&self, pool: &Direct3D11CaptureFramePool, size: windows::Graphics::SizeInt32) {
        match pool.TryGetNextFrame() {
            Ok(f) => {
                let frame = Frame(f);
                self.update(match frame.0.ContentSize() {
                    Ok(s) if s.Width <= 0 || s.Height <= 0 || self.minimized() => {
                        Err("stream_suspended".into())
                    }
                    Ok(s) if s == size => Ok(frame),
                    // WGC emits intermediate nonzero sizes on minimize/restore.
                    // Session::target checks actual geometry for real resizes.
                    Ok(_) if self.hwnd.is_some() => Err("stream_suspended".into()),
                    Ok(_) => Err("stale_frame".into()),
                    Err(e) => Err(error(e)),
                });
            }
            Err(e) if e.code() == windows::core::Error::empty().code() => (),
            Err(e) => self.update(Err(error(e))),
        }
    }

    fn update(&self, next: Result<Frame>) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.stopped.is_some() {
            return;
        }
        let old = s.latest.take();
        match next {
            Ok(f) => {
                s.suspended = false;
                s.seq += 1;
                s.latest = Some(Arc::new(f));
            }
            Err(e) if e == "stream_suspended" => s.suspended = true,
            Err(e) => s.stopped = Some(e),
        }
        drop(s);
        self.changed.notify_all();
        drop(old);
    }
    fn read(&self, after: u64, wait: Duration) -> Result<(u64, Arc<Frame>)> {
        let s = self.state.lock().map_err(|_| "stream_unavailable")?;
        let (s, _) = self
            .changed
            .wait_timeout_while(s, wait, |s| {
                s.stopped.is_none() && (s.suspended || s.seq <= after)
            })
            .map_err(|_| "stream_unavailable")?;
        if let Some(e) = &s.stopped {
            return Err(e.clone());
        }
        if s.suspended {
            return Err("stream_suspended".into());
        }
        let frame = s
            .latest
            .as_ref()
            .filter(|_| s.seq > after)
            .ok_or("frame_timeout")?;
        Ok((s.seq, frame.clone()))
    }
}

pub struct Capture {
    slot: Arc<Slot>,
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    arrived: Option<i64>,
    closed: Option<i64>,
    pixels: (i32, i32),
}
impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(t) = self.arrived {
            let _ = self.pool.RemoveFrameArrived(t);
        }
        if let Some(t) = self.closed {
            let _ = self.item.RemoveClosed(t);
        }
        self.slot.update(Err("stream_stopped".into()));
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
impl Capture {
    pub fn start(w: &Window, pixels: (i32, i32)) -> Result<Self> {
        let _dpi = Dpi::enter()?;
        ensure_mta()?;
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err("capture_unsupported".into());
        }
        let interop =
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(error)?;
        let mut slot = Slot::default();
        let item: GraphicsCaptureItem = if let Some(id) = w.id.strip_prefix("display:") {
            use windows::Win32::Graphics::Gdi::HMONITOR;
            let id = id.parse::<usize>().map_err(|_| "invalid_display")?;
            unsafe { interop.CreateForMonitor(HMONITOR(id as *mut _)) }
        } else {
            let hwnd = handle(w)?;
            slot.hwnd = Some(hwnd.0 as usize);
            unsafe { interop.CreateForWindow(hwnd) }
        }
        .map_err(error)?;
        let size = item.Size().map_err(error)?;
        if (size.Width, size.Height) != (w.bounds.width, w.bounds.height) {
            return Err("window_changed".into());
        }
        super::super::dimensions(w.bounds, None)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device().map_err(error)?,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            3,
            size,
        )
        .map_err(error)?;
        let session = pool.CreateCaptureSession(&item).map_err(error)?;
        let mut c = Self {
            slot: Arc::new(slot),
            item,
            pool,
            session,
            arrived: None,
            closed: None,
            pixels,
        };
        let slot = c.slot.clone();
        c.closed = Some(
            c.item
                .Closed(
                    &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                        slot.update(Err("stream_stopped".into()));
                        Ok(())
                    }),
                )
                .map_err(error)?,
        );
        let slot = c.slot.clone();
        c.arrived = Some(
            c.pool
                .FrameArrived(
                    &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                        move |sender, _| {
                            if let Some(pool) = sender.as_ref() {
                                slot.arrived(pool, size);
                            }
                            Ok(())
                        },
                    ),
                )
                .map_err(error)?,
        );
        let _ = c.session.SetIsCursorCaptureEnabled(false);
        c.session.StartCapture().map_err(error)?;
        c.slot.read(0, Duration::from_secs(5))?;
        Ok(c)
    }
    // Minimized windows disappear from enumeration and WGC can silently
    // stop delivering frames. Invalidate pixels even without a callback.
    pub fn check_visibility(&self) -> Result<()> {
        if self.slot.minimized() {
            self.slot.update(Err("stream_suspended".into()));
            return Err("window_minimized".into());
        }
        Ok(())
    }

    pub fn check(&self) -> Result<()> {
        self.check_visibility()?;
        self.slot.read(0, Duration::ZERO).map(|_| ())
    }
    pub fn screenshot(&self, after: u64, wait: Duration) -> Result<(u64, Vec<u8>)> {
        let (seq, frame) = self.slot.read(after, wait)?;
        let surface = frame.0.Surface().map_err(error)?;
        let bitmap = SoftwareBitmap::CreateCopyFromSurfaceAsync(&surface)
            .map_err(error)?
            .join()
            .map_err(error)?;
        let width = bitmap.PixelWidth().map_err(error)? as u32;
        let height = bitmap.PixelHeight().map_err(error)? as u32;
        let len = width
            .checked_mul(height)
            .filter(|&n| n > 0 && n <= 32_000_000)
            .ok_or("invalid_capture_size")?
            * 4;
        let buf = Buffer::Create(len).map_err(error)?;
        bitmap.CopyToBuffer(&buf).map_err(error)?;
        let mut bytes = vec![0u8; len as usize];
        DataReader::FromBuffer(&buf)
            .and_then(|r| r.ReadBytes(&mut bytes))
            .map_err(error)?;
        for px in bytes.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        let img = image::RgbaImage::from_raw(width, height, bytes).ok_or("invalid_capture_size")?;
        let (w, h) = (self.pixels.0 as u32, self.pixels.1 as u32);
        let img = if img.dimensions() == (w, h) {
            img
        } else {
            image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle)
        };
        let mut png = std::io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok((seq, png.into_inner()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an interactive Windows desktop with WGC and D3D11"]
    fn winrt_factories_survive_sampler_thread_exit() {
        // Probe and allocate a frame pool without capturing user pixels.
        for _ in 0..3 {
            std::thread::spawn(|| {
                assert!(supported());
                let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                    &device().unwrap(),
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    windows::Graphics::SizeInt32 {
                        Width: 32,
                        Height: 32,
                    },
                )
                .unwrap();
                pool.Close().unwrap();
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    fn suspension_discards_pixels_without_ending_stream() {
        let slot = Slot::default();
        slot.state.lock().unwrap().seq = 4;
        slot.update(Err("stream_suspended".into()));
        assert_eq!(
            slot.read(0, Duration::ZERO).err().as_deref(),
            Some("stream_suspended")
        );
        slot.update(Err("stream_stopped".into()));
        slot.update(Err("stream_suspended".into()));
        assert_eq!(
            slot.read(0, Duration::ZERO).err().as_deref(),
            Some("stream_stopped")
        );
    }

    #[test]
    fn stop_wakes_readers_and_is_terminal() {
        let slot = Slot::default();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| slot.read(0, Duration::from_secs(3)).err());
            slot.update(Err("stream_stopped".into()));
            slot.update(Err("stale_frame".into()));
            assert_eq!(waiter.join().unwrap().as_deref(), Some("stream_stopped"));
        });
    }
}
