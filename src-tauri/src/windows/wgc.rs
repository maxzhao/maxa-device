// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
// Adapted for Maxa Device (Apache-2.0) from trycua/cua libs/cua-driver
// rust/crates/platform-windows/src/wgc.rs @ ad1db71136ee4dcdf7e3e1b9b1ba4393582befe5.

use super::cua_compat::checked_bgra_byte_len;
use image::RgbaImage;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use windows::{
    core::Interface,
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
                D3D_FEATURE_LEVEL_11_0,
            },
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
                D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            },
            Dxgi::IDXGIDevice,
        },
        System::Com::CoIncrementMTAUsage,
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
    },
};

const FRAME_WAIT: Duration = Duration::from_millis(1500);
const MISSED_FRAME: Duration = Duration::from_millis(250);

#[derive(Default)]
struct FrameSignal {
    arrived: Mutex<bool>,
    wake: Condvar,
}

impl FrameSignal {
    fn raise(&self) {
        *self.arrived.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.wake.notify_one();
    }

    fn wait(&self, left: Duration) -> bool {
        let arrived = self.arrived.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut arrived, _) = self
            .wake
            .wait_timeout_while(arrived, left, |arrived| !*arrived)
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *arrived)
    }

    fn frame<T>(&self, limit: Duration, mut next: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(v) = next() {
                return Some(v);
            }
            let now = Instant::now();
            if now >= deadline {
                return next();
            }
            self.wait((deadline - now).min(MISSED_FRAME));
        }
    }
}

struct WindowCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub fn capture_window_rgba(hwnd_raw: usize) -> Result<RgbaImage, String> {
    match capture_once(hwnd_raw, D3D_DRIVER_TYPE_HARDWARE) {
        Ok(img) => Ok(img),
        Err(hw_err) => capture_once(hwnd_raw, D3D_DRIVER_TYPE_WARP)
            .map_err(|warp_err| format!("WGC capture failed (hw: {hw_err}; warp: {warp_err})")),
    }
}

fn capture_once(hwnd_raw: usize, driver_type: D3D_DRIVER_TYPE) -> Result<RgbaImage, String> {
    static MTA: OnceLock<bool> = OnceLock::new();
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage() }.is_ok());
    std::thread::Builder::new()
        .name("maxa-wgc-capture".into())
        .spawn(move || unsafe {
            let _ = super::dpi::use_per_monitor_v2_for_current_thread();
            wgc_capture_impl(HWND(hwnd_raw as *mut _), driver_type)
        })
        .map_err(|e| format!("spawn WGC capture thread failed: {e}"))?
        .join()
        .map_err(|_| "WGC capture thread panicked".to_string())?
}

unsafe fn wgc_capture_impl(hwnd: HWND, driver_type: D3D_DRIVER_TYPE) -> Result<RgbaImage, String> {
    if windows_sys::Win32::UI::WindowsAndMessaging::IsIconic(hwnd.0) != 0 {
        return Err("WGC cannot capture a minimized window".into());
    }
    let interop_factory: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;
    let item: GraphicsCaptureItem = interop_factory
        .CreateForWindow(hwnd)
        .map_err(|e| format!("CreateForWindow failed: {e}"))?;
    let item_size = item
        .Size()
        .map_err(|e| format!("GraphicsCaptureItem::Size failed: {e}"))?;
    if item_size.Width <= 0 || item_size.Height <= 0 {
        return Err(format!(
            "WGC item size is {}x{} (hidden/cloaked)",
            item_size.Width, item_size.Height
        ));
    }
    checked_bgra_byte_len(item_size.Width, item_size.Height)
        .ok_or("WGC capture exceeds 1 GiB BGRA buffer guard")?;

    let mut d3d_device: Option<ID3D11Device> = None;
    let mut d3d_context: Option<ID3D11DeviceContext> = None;
    D3D11CreateDevice(
        None,
        driver_type,
        windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        Some(&[D3D_FEATURE_LEVEL_11_0]),
        D3D11_SDK_VERSION,
        Some(&mut d3d_device),
        None,
        Some(&mut d3d_context),
    )
    .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
    let d3d_device = d3d_device.ok_or("D3D11CreateDevice returned None device")?;
    let d3d_context = d3d_context.ok_or("D3D11CreateDevice returned None context")?;
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .map_err(|e| format!("IDXGIDevice cast failed: {e}"))?;
    let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
        .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))?;
    let direct3d_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|e| format!("IDirect3DDevice cast failed: {e}"))?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &direct3d_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        item_size,
    )
    .map_err(|e| format!("CreateFreeThreaded failed: {e}"))?;
    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(false);

    let capture = WindowCapture {
        device: d3d_device,
        context: d3d_context,
        pool,
        session,
    };
    let signal = Arc::new(FrameSignal::default());
    let raised = signal.clone();
    let handler = TypedEventHandler::<Direct3D11CaptureFramePool, _>::new(move |_, _| {
        raised.raise();
        Ok(())
    });
    let arrived = capture
        .pool
        .FrameArrived(&handler)
        .map_err(|e| format!("FrameArrived failed: {e}"))?;
    capture
        .session
        .StartCapture()
        .map_err(|e| format!("StartCapture failed: {e}"))?;
    let frame = signal.frame(FRAME_WAIT, || capture.pool.TryGetNextFrame().ok());
    let _ = capture.pool.RemoveFrameArrived(arrived);
    let frame = frame.ok_or("WGC TryGetNextFrame timed out after 1500ms")?;

    let surface = frame.Surface().map_err(|e| format!("frame.Surface failed: {e}"))?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .map_err(|e| format!("IDirect3DDxgiInterfaceAccess cast failed: {e}"))?;
    let frame_texture: ID3D11Texture2D = access
        .GetInterface()
        .map_err(|e| format!("GetInterface(ID3D11Texture2D) failed: {e}"))?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    frame_texture.GetDesc(&mut desc);
    checked_bgra_byte_len(desc.Width as i32, desc.Height as i32)
        .ok_or("WGC frame exceeds 1 GiB BGRA buffer guard")?;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging: Option<ID3D11Texture2D> = None;
    capture
        .device
        .CreateTexture2D(&desc, None, Some(&mut staging))
        .map_err(|e| format!("CreateTexture2D(staging) failed: {e}"))?;
    let staging = staging.ok_or("CreateTexture2D returned None")?;
    capture.context.CopyResource(&staging, &frame_texture);

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    capture
        .context
        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        .map_err(|e| format!("Map staging failed: {e}"))?;
    let width = desc.Width as usize;
    let height = desc.Height as usize;
    let stride = mapped.RowPitch as usize;
    let mut rgba = vec![0u8; width * height * 4];
    let src_base = mapped.pData as *const u8;
    for row in 0..height {
        let src = std::slice::from_raw_parts(src_base.add(row * stride), width * 4);
        let dst = &mut rgba[row * width * 4..(row + 1) * width * 4];
        for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
    }
    capture.context.Unmap(&staging, 0);
    RgbaImage::from_raw(desc.Width, desc.Height, rgba).ok_or("Invalid WGC RGBA frame".into())
}
