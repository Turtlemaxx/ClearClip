//! Frames of a single window through Windows.Graphics.Capture.
//!
//! The desktop compositor hands over the window's own surface, so nothing that lies on top of it (a
//! notification, a chat window) can ever appear in the recording.

use crate::win::Handle;
use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D11::{ID3D11Device, ID3D11Texture2D},
            Dwm::*,
            Dxgi::IDXGIDevice,
            Gdi::{ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow},
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
        UI::WindowsAndMessaging::*,
    },
    core::{Interface, factory},
};

pub fn handle(hwnd: isize) -> HWND {
    HWND(hwnd as *mut _)
}

/// GDI name of the monitor the window is on, e.g. `\\.\DISPLAY1`.
pub fn monitor_of(hwnd: isize) -> String {
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    unsafe {
        let m = MonitorFromWindow(handle(hwnd), MONITOR_DEFAULTTONEAREST);
        _ = GetMonitorInfoW(m, (&raw mut mi).cast::<MONITORINFO>());
    }
    let n = mi.szDevice.iter().position(|c| *c == 0).unwrap_or(mi.szDevice.len());
    String::from_utf16_lossy(&mi.szDevice[..n])
}

/// The part of the captured picture that is the game itself, without title bar and borders.
fn client_area(hwnd: isize, size: SizeInt32) -> RECT {
    let whole = RECT { left: 0, top: 0, right: size.Width, bottom: size.Height };
    let (mut frame, mut client, mut at) = (RECT::default(), RECT::default(), POINT::default());
    let h = handle(hwnd);
    unsafe {
        if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, (&raw mut frame).cast(), size_of::<RECT>() as u32).is_err()
            || GetClientRect(h, &mut client).is_err()
            || !ClientToScreen(h, &mut at).as_bool()
        {
            return whole;
        }
    }
    let (left, top) = ((at.x - frame.left).clamp(0, size.Width), (at.y - frame.top).clamp(0, size.Height));
    let r = RECT { left, top, right: (left + client.right).min(size.Width), bottom: (top + client.bottom).min(size.Height) };
    if r.right - r.left >= 160 && r.bottom - r.top >= 120 { r } else { whole }
}

pub struct WindowFeed {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    arrived: Arc<Handle>,
    /// Size of the pool's textures.
    pub size: SizeInt32,
    /// The part of them to record.
    pub crop: RECT,
    /// Latest size of the window itself, and since when it has differed from `size`.
    resized: Option<(SizeInt32, i64)>,
}

impl WindowFeed {
    pub fn open(device: &ID3D11Device, hwnd: isize, cursor: bool) -> Result<Self> {
        unsafe {
            let item: GraphicsCaptureItem = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?
                .CreateForWindow(handle(hwnd))
                .context("Windows does not allow capturing this window")?;
            let size = item.Size()?;
            ensure!(size.Width >= 160 && size.Height >= 120, "the game window is not ready yet");
            let dev: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&dev, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
            let arrived = Arc::new(Handle::event(false)?);
            let ev = arrived.clone();
            pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
                ev.set();
                Ok(())
            }))?;
            let session = pool.CreateCaptureSession(&item)?;
            _ = session.SetIsCursorCaptureEnabled(cursor);
            // Windows 11 can drop the yellow frame around the window; older versions always draw it.
            _ = session.SetIsBorderRequired(false);
            // Since 24H2 Windows limits the rate by itself unless told otherwise. 2 ms never gets in the way.
            _ = session.SetMinUpdateInterval(TimeSpan { Duration: 20_000 });
            session.StartCapture().context("cannot start capturing the game window")?;
            Ok(Self { pool, session, arrived, size, crop: client_area(hwnd, size), resized: None })
        }
    }

    /// The newest frame and its time, waiting up to `ms` for one. `use_it` runs before the texture goes back.
    pub fn next(&mut self, ms: u32, mut use_it: impl FnMut(&ID3D11Texture2D)) -> windows::core::Result<Option<i64>> {
        let mut waited = false;
        loop {
            let mut newest = None;
            while let Ok(f) = self.pool.TryGetNextFrame() {
                if let Some(old) = newest.replace(f) {
                    _ = old.Close();
                }
            }
            if let Some(f) = newest {
                let now = f.ContentSize()?;
                if now == self.size {
                    self.resized = None;
                } else if self.resized.is_none_or(|r| r.0 != now) {
                    self.resized = Some((now, crate::win::now_100ns()));
                }
                let tex: ID3D11Texture2D = unsafe { f.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
                use_it(&tex);
                let at = f.SystemRelativeTime()?.Duration;
                _ = f.Close();
                return Ok(Some(at));
            }
            if waited || !self.arrived.wait(ms) {
                return Ok(None);
            }
            waited = true;
        }
    }

    /// True once the window has settled on a new size, so dragging its edge does not restart anything.
    pub fn outgrown(&self) -> bool {
        self.resized.is_some_and(|(_, since)| crate::win::now_100ns() - since > 5_000_000)
    }
}

impl Drop for WindowFeed {
    fn drop(&mut self) {
        _ = self.session.Close();
        _ = self.pool.Close();
    }
}
