use anyhow::{ensure, Result};
use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
        Graphics::Gdi::{
            GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
            DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
        },
        Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS},
        System::{
            Com::CoTaskMemFree,
            DataExchange::*,
            Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
        },
        UI::{
            Shell::{
                DragQueryFileW, FOLDERID_Downloads, SHGetKnownFolderPath, HDROP,
                KF_FLAG_DONT_VERIFY,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, PeekMessageW, HWND_MESSAGE, MSG, PM_REMOVE,
                WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLIPBOARDUPDATE,
            },
        },
    },
};

use super::{
    ClipboardInput, ClipboardUpdate, CLIPBOARD_IMAGE_FILE_LIMIT, CLIPBOARD_IMAGE_PIXEL_LIMIT,
    FILE_LIMIT, TEXT_LIMIT,
};

pub(super) fn publish(
    partial: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let source: Vec<_> = partial.as_os_str().encode_wide().chain([0]).collect();
    let target: Vec<_> = destination.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
        .map_err(|error| std::io::Error::from_raw_os_error(error.code().0 & 0xffff))
    }
}

const UNICODE_TEXT: u32 = 13;
const FILE_DROP: u32 = 15;
const BITMAP_FORMAT: u32 = 2;

pub(super) fn downloads() -> Result<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DONT_VERIFY, None)?;
        let directory = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Ok(directory.join("yo-desk"))
    }
}

pub(super) fn spawn(
    input: watch::Receiver<ClipboardInput>,
    output: mpsc::Sender<ClipboardUpdate>,
    setting: Arc<Mutex<(bool, u64)>>,
) {
    let error = output.clone();
    if thread::Builder::new()
        .name("yo-desk-clipboard".into())
        .spawn(move || {
            if work(input, &output, setting).is_err() {
                let _ = output.try_send(ClipboardUpdate::Unavailable);
            }
        })
        .is_err()
    {
        let _ = error.try_send(ClipboardUpdate::Unavailable);
    }
}

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = RemoveClipboardFormatListener(self.0);
            let _ = DestroyWindow(self.0);
        }
    }
}

fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

fn work(
    mut input: watch::Receiver<ClipboardInput>,
    output: &mpsc::Sender<ClipboardUpdate>,
    setting: Arc<Mutex<(bool, u64)>>,
) -> Result<()> {
    let window = Window(unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("yo-desk clipboard"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )?
    });
    unsafe { AddClipboardFormatListener(window.0)? };
    let mut gate = None;
    let mut seen = sequence();
    let mut pending = false;
    let mut applied = None;
    let mut failures = 0;
    loop {
        if input.has_changed().is_err() {
            return Ok(());
        }
        let request = input.borrow_and_update().clone();
        let mut message = MSG::default();
        while unsafe {
            PeekMessageW(
                &mut message,
                Some(window.0),
                WM_CLIPBOARDUPDATE,
                WM_CLIPBOARDUPDATE,
                PM_REMOVE,
            )
            .as_bool()
        } {
            pending = true;
        }
        {
            let current = *setting.lock().unwrap();
            let next_gate = request.gate.filter(|(local, _)| current == (true, *local));
            if gate != next_gate {
                gate = next_gate;
                seen = sequence();
                pending = false;
                applied = None;
                failures = 0;
            }
            if let Some(gate) = gate {
                if pending {
                    if let Ok((number, update)) = read(window.0) {
                        let changed = number != seen;
                        seen = number;
                        pending = false;
                        if let Some(update) = update.filter(|_| changed) {
                            let _ = output.try_send(match update {
                                Text::Value(text) => ClipboardUpdate::Text { gate, text },
                                Text::TooLarge => ClipboardUpdate::TooLarge,
                            });
                        }
                    }
                }
                if let Some((serial, text)) = &request.text {
                    if applied != Some(*serial)
                        && !pending
                        && matches!(input.has_changed(), Ok(false))
                        && *setting.lock().unwrap() == current
                    {
                        match write(window.0, text, seen) {
                            Ok(None) => pending = true,
                            Ok(Some(number)) => {
                                seen = number;
                                applied = Some(*serial);
                                failures = 0;
                            }
                            Err(_) => {
                                failures += 1;
                                if failures >= 40 {
                                    applied = Some(*serial);
                                    failures = 0;
                                    let _ = output.try_send(ClipboardUpdate::Unavailable);
                                }
                            }
                        }
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct Open;
impl Open {
    fn new(hwnd: Option<HWND>) -> Result<Self> {
        unsafe { OpenClipboard(hwnd)? };
        Ok(Self)
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

enum Text {
    Value(String),
    TooLarge,
}

pub enum TransferClipboard {
    Text(String),
    Paths(Vec<PathBuf>),
    Image(ClipboardImage),
    Unsupported,
    TextTooLarge,
    ImageTooLarge,
    TooManyPaths,
}

pub enum ClipboardImage {
    Png(Vec<u8>),
    Bgrx { width: u32, height: u32, pixels: Vec<u8> },
}

pub fn read_transfer_clipboard() -> Result<TransferClipboard> {
    let mut open = Open::new(None);
    for _ in 0..4 {
        if open.is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
        open = Open::new(None);
    }
    let _open = open?;
    if unsafe { IsClipboardFormatAvailable(FILE_DROP) }.is_ok() {
        let handle = unsafe { GetClipboardData(FILE_DROP)? };
        // The clipboard owns this handle. Copy the paths before releasing the clipboard.
        return read_drop_paths(HDROP(handle.0));
    }
    if let Some(image) = unsafe { read_image_open()? } {
        return Ok(image);
    }
    Ok(match unsafe { read_open()? } {
        Some(Text::Value(text)) if !text.is_empty() => TransferClipboard::Text(text),
        Some(Text::TooLarge) => TransferClipboard::TextTooLarge,
        _ => TransferClipboard::Unsupported,
    })
}

unsafe fn read_image_open() -> Result<Option<TransferClipboard>> {
    for name in [w!("PNG"), w!("image/png")] {
        let format = RegisterClipboardFormatW(name);
        if format == 0 || IsClipboardFormatAvailable(format).is_err() {
            continue;
        }
        let memory = HGLOBAL(GetClipboardData(format)?.0);
        let size = GlobalSize(memory);
        if size > CLIPBOARD_IMAGE_FILE_LIMIT {
            return Ok(Some(TransferClipboard::ImageTooLarge));
        }
        ensure!(size > 0, "Empty clipboard image memory");
        let data = GlobalLock(memory).cast::<u8>();
        ensure!(!data.is_null(), "Cannot lock clipboard image");
        let bytes = std::slice::from_raw_parts(data, size).to_vec();
        let _ = GlobalUnlock(memory);
        return Ok(Some(TransferClipboard::Image(ClipboardImage::Png(bytes))));
    }
    // Windows synthesizes CF_BITMAP when only CF_DIB or CF_DIBV5 is present.
    if IsClipboardFormatAvailable(BITMAP_FORMAT).is_err() {
        return Ok(None);
    }
    let bitmap = HBITMAP(GetClipboardData(BITMAP_FORMAT)?.0);
    read_bitmap(bitmap).map(Some)
}

unsafe fn read_bitmap(bitmap: HBITMAP) -> Result<TransferClipboard> {
    let mut properties = BITMAP::default();
    let size = std::mem::size_of::<BITMAP>() as i32;
    ensure!(
        GetObjectW(HGDIOBJ(bitmap.0), size, Some((&mut properties as *mut BITMAP).cast())) == size,
        "Cannot read clipboard bitmap dimensions"
    );
    let width = u32::try_from(properties.bmWidth)?;
    let height = properties.bmHeight.unsigned_abs();
    let count = u64::from(width) * u64::from(height);
    ensure!(count != 0, "Empty clipboard bitmap");
    if count > CLIPBOARD_IMAGE_PIXEL_LIMIT {
        return Ok(TransferClipboard::ImageTooLarge);
    }
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: properties.bmWidth,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; count as usize * 4];
    let dc = GetDC(None);
    ensure!(!dc.is_invalid(), "Cannot get a screen device context");
    let copied = GetDIBits(dc, bitmap, 0, height, Some(pixels.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
    let _ = ReleaseDC(None, dc);
    ensure!(copied == height as i32, "Cannot copy clipboard bitmap pixels");
    Ok(TransferClipboard::Image(ClipboardImage::Bgrx { width, height, pixels }))
}

fn read_drop_paths(drop: HDROP) -> Result<TransferClipboard> {
    let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
    if count as usize > FILE_LIMIT {
        return Ok(TransferClipboard::TooManyPaths);
    }
    if count == 0 {
        return Ok(TransferClipboard::Unsupported);
    }
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        let length = unsafe { DragQueryFileW(drop, index, None) } as usize;
        ensure!(
            (1..32_768).contains(&length),
            "Invalid clipboard path length"
        );
        let mut buffer = vec![0; length + 1];
        let read = unsafe { DragQueryFileW(drop, index, Some(&mut buffer)) } as usize;
        ensure!(read == length, "Could not read clipboard path");
        paths.push(PathBuf::from(OsString::from_wide(&buffer[..read])));
    }
    Ok(TransferClipboard::Paths(paths))
}

fn read(hwnd: HWND) -> Result<(u32, Option<Text>)> {
    let _open = Open::new(Some(hwnd))?;
    let text = unsafe {
        if GetClipboardOwner().is_ok_and(|owner| owner == hwnd) {
            None
        } else {
            read_open()?
        }
    };
    Ok((sequence(), text))
}

unsafe fn read_open() -> Result<Option<Text>> {
    if IsClipboardFormatAvailable(FILE_DROP).is_ok()
        || IsClipboardFormatAvailable(UNICODE_TEXT).is_err()
    {
        return Ok(None);
    }
    let memory = HGLOBAL(GetClipboardData(UNICODE_TEXT)?.0);
    let size = (GlobalSize(memory) / 2).min(TEXT_LIMIT + 1);
    let data = GlobalLock(memory).cast::<u16>();
    ensure!(!data.is_null(), "Cannot lock clipboard text");
    let units = std::slice::from_raw_parts(data, size);
    let text = match units.iter().position(|unit| *unit == 0) {
        Some(end) => match String::from_utf16(&units[..end]) {
            Ok(text) if text.len() <= TEXT_LIMIT => Some(Text::Value(text)),
            Ok(_) => Some(Text::TooLarge),
            Err(_) => None,
        },
        None if size > TEXT_LIMIT => Some(Text::TooLarge),
        None => None,
    };
    let _ = GlobalUnlock(memory);
    Ok(text)
}

fn write(hwnd: HWND, text: &str, seen: u32) -> Result<Option<u32>> {
    let _open = Open::new(Some(hwnd))?;
    if sequence() != seen {
        return Ok(None);
    }
    unsafe {
        if matches!(read_open(), Ok(Some(Text::Value(ref current))) if current == text) {
            return Ok(Some(sequence()));
        }
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
        let data = GlobalLock(memory).cast::<u16>();
        if data.is_null() {
            let _ = GlobalFree(Some(memory));
            anyhow::bail!("Cannot allocate clipboard text");
        }
        ptr::copy_nonoverlapping(units.as_ptr(), data, units.len());
        let _ = GlobalUnlock(memory);
        if let Err(error) =
            EmptyClipboard().and_then(|()| SetClipboardData(UNICODE_TEXT, Some(HANDLE(memory.0))))
        {
            let _ = GlobalFree(Some(memory));
            return Err(error.into());
        }
        Ok(Some(sequence()))
    }
}

#[cfg(test)]
mod transfer_clipboard_tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{CreateDIBSection, DeleteObject};

    #[test]
    fn copies_bitmap_rows_in_screen_order() {
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 1,
                    biHeight: -2,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = ptr::null_mut();
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let fixture = [1u8, 2, 3, 0, 10, 20, 30, 0];
            ptr::copy_nonoverlapping(fixture.as_ptr(), bits.cast::<u8>(), fixture.len());
            let result = read_bitmap(bitmap);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let TransferClipboard::Image(ClipboardImage::Bgrx { width, height, pixels }) = result.unwrap() else {
                panic!("Expected bitmap pixels");
            };
            assert_eq!((width, height), (1, 2));
            assert_eq!(pixels[..3], fixture[..3]);
            assert_eq!(pixels[4..7], fixture[4..7]);
        }
    }

    #[test]
    fn decodes_explorer_file_and_folder_paths_with_batch_limit() {
        let decode = |paths: &[&str]| unsafe {
            // DROPFILES header followed by a double-NUL-terminated UTF-16 list.
            let mut data = [20u32, 0, 0, 0, 1].map(u32::to_le_bytes).concat();
            let units = paths
                .iter()
                .flat_map(|path| path.encode_utf16().chain([0]))
                .chain([0]);
            data.extend(units.flat_map(u16::to_le_bytes));
            let memory = GlobalAlloc(GMEM_MOVEABLE, data.len()).unwrap();
            let pointer = GlobalLock(memory).cast::<u8>();
            assert!(!pointer.is_null());
            ptr::copy_nonoverlapping(data.as_ptr(), pointer, data.len());
            let _ = GlobalUnlock(memory);
            let result = read_drop_paths(HDROP(memory.0));
            let _ = GlobalFree(Some(memory));
            result.unwrap()
        };

        let examples = [r"C:\资料\示例.txt", r"C:\资料\文件夹"];
        let TransferClipboard::Paths(paths) = decode(&examples) else {
            panic!("Expected copied paths")
        };
        assert_eq!(paths, examples.map(PathBuf::from));
        assert!(matches!(
            decode(&[examples[0]; FILE_LIMIT + 1]),
            TransferClipboard::TooManyPaths
        ));
    }
}
