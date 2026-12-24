//! 大图立即交给系统 DIB，只有读取 PNG、退出或需要回收时才编码 PNG。
//! 使用长寿命宿主持有剪贴板，截屏和贴图窗口可随时销毁。
use super::*;
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use windows::Win32::System::DataExchange::GetClipboardOwner;
use windows::Win32::UI::WindowsAndMessaging::{
    WM_DESTROYCLIPBOARD, WM_RENDERALLFORMATS, WM_RENDERFORMAT,
};

thread_local! {
    static HOST:Cell<HWND>=const{Cell::new(HWND(std::ptr::null_mut()))};
    static PENDING:RefCell<Option<(u32,Arc<BgraImage>)>>=const{RefCell::new(None)};
}
pub fn bind_clipboard_owner(hwnd: HWND) {
    HOST.set(hwnd);
}
fn should_delay(host: HWND, size: usize) -> bool {
    !host.0.is_null() && size >= 4 * 1024 * 1024
}

pub fn copy_owned_image(owner: HWND, image: impl Into<Arc<BgraImage>>) -> Result<(), String> {
    let image = image.into();
    let host = HOST.get();
    if !should_delay(host, image.pixels.len()) {
        return copy_image_to_clipboard(owner, &image);
    }
    let format = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    if format == 0 {
        return copy_image_to_clipboard(owner, &image);
    }
    let dib = make_dib(&image)?;
    let _clipboard = begin_write(host)?;
    dib.publish(CF_DIB.0 as u32)?;
    PENDING.with(|slot| slot.replace(Some((format, image))));
    // 延迟提供格式时 Win32 约定传入和返回的句柄均可为空，使用可用性查询核实。
    unsafe {
        let _ = SetClipboardData(format, HANDLE::default());
        if IsClipboardFormatAvailable(format).is_err() {
            PENDING.with(|s| s.take());
        }
    }
    Ok(())
}
fn render(request: Option<u32>) {
    let pending = PENDING.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|(f, _)| request.is_none_or(|r| r == *f))
        {
            slot.take()
        } else {
            None
        }
    });
    if let Some((format, image)) = pending {
        if let Ok(bytes) = encode_png_wic(&image) {
            let _ = OwnedGlobal::fill(bytes.len(), |dst| dst.copy_from_slice(&bytes))
                .and_then(|mem| mem.publish(format));
        }
    }
}
pub fn handle_clipboard_message(hwnd: HWND, msg: u32, format: u32) {
    match msg {
        WM_DESTROYCLIPBOARD => {
            PENDING.with(|s| s.take());
        }
        WM_RENDERFORMAT => render(Some(format)),
        WM_RENDERALLFORMATS => unsafe {
            if PENDING.with(|slot| slot.borrow().is_some()) && OpenClipboard(hwnd).is_ok() {
                let _guard = ClipboardGuard;
                if GetClipboardOwner().ok() == Some(hwnd) {
                    render(None);
                }
            }
        },
        _ => {}
    }
}
#[test]
fn delayed_owner_and_invalidation() {
    let host = HWND(std::ptr::dangling_mut());
    assert!(!should_delay(HWND::default(), usize::MAX));
    assert!(!should_delay(host, 4096));
    assert!(should_delay(host, 8 << 20));
    PENDING.with(|s| s.replace(Some((42, BgraImage::new_solid(5, 5, 0, 0, 0, 255).into()))));
    handle_clipboard_message(host, WM_RENDERFORMAT, 41);
    assert!(PENDING.with(|s| s.borrow().is_some()));
    handle_clipboard_message(host, WM_DESTROYCLIPBOARD, 0);
    assert!(PENDING.with(|s| s.borrow().is_none()));
}
