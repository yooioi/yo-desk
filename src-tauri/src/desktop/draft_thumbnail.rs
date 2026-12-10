use std::{io::Cursor, path::Path, ptr};

use base64::{engine::general_purpose::STANDARD, Engine};
use windows::{
    core::HSTRING,
    Win32::{
        Foundation::GENERIC_READ,
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICBitmapDecoder,
            IWICImagingFactory,
            WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
            WICDecodeMetadataCacheOnDemand,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
        UI::Shell::SHCreateMemStream,
    },
};
use yo_desk_core::{ClipboardImage, CLIPBOARD_IMAGE_FILE_LIMIT, CLIPBOARD_IMAGE_PIXEL_LIMIT};

const THUMBNAIL_EDGE: u32 = 128;
const MAX_SOURCE_PIXELS: u64 = 64_000_000;

pub(super) fn data_url(path: &Path) -> Option<String> {
    thumbnail(|factory| unsafe {
        factory.CreateDecoderFromFilename(
            &HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand,
        ).ok()
    })
}

pub(super) fn clipboard_data_url(png: &[u8]) -> Option<String> {
    thumbnail(|factory| unsafe {
        let stream = SHCreateMemStream(Some(png))?;
        factory
            .CreateDecoderFromStream(&stream, ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()
    })
}

fn thumbnail(open: impl FnOnce(&IWICImagingFactory) -> Option<IWICBitmapDecoder>) -> Option<String> {
    // WIC runs on a blocking worker. Drop its COM objects before releasing the apartment.
    let (width, height, pixels) = unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
        let result = read_pixels(open);
        CoUninitialize();
        result?
    };
    let bytes = encode_rgba(width, height, &pixels)?;
    Some(format!("data:image/png;base64,{}", STANDARD.encode(bytes)))
}

fn read_pixels(
    open: impl FnOnce(&IWICImagingFactory) -> Option<IWICBitmapDecoder>,
) -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = open(&factory)?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height).ok()?;
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS {
            return None;
        }

        let longest = width.max(height).max(THUMBNAIL_EDGE);
        width = (u64::from(width) * u64::from(THUMBNAIL_EDGE) / u64::from(longest)).max(1) as u32;
        height = (u64::from(height) * u64::from(THUMBNAIL_EDGE) / u64::from(longest)).max(1) as u32;
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&frame, width, height, WICBitmapInterpolationModeFant)
            .ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let stride = width * 4;
        let mut pixels = vec![0; (stride * height) as usize];
        converter
            .CopyPixels(ptr::null(), stride, &mut pixels)
            .ok()?;
        Some((width, height, pixels))
    }
}

fn encode_rgba(width: u32, height: u32, pixels: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.write_header().ok()?.write_image_data(pixels).ok()?;
    Some(bytes)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ImageError {
    TooLarge,
    Invalid,
}

pub(super) fn clipboard_png(image: ClipboardImage) -> Result<Vec<u8>, ImageError> {
    let bytes = match image {
        ClipboardImage::Png(bytes) => {
            let mut decoder = png::Decoder::new(Cursor::new(&bytes));
            decoder.set_transformations(png::Transformations::STRIP_16);
            let mut reader = decoder.read_info().map_err(|_| ImageError::Invalid)?;
            let info = reader.info();
            check_clipboard_dimensions(info.width, info.height)?;
            let size = reader.output_buffer_size().ok_or(ImageError::TooLarge)?;
            reader.next_frame(&mut vec![0; size]).map_err(|_| ImageError::Invalid)?;
            reader.finish().map_err(|_| ImageError::Invalid)?;
            drop(reader);
            bytes
        }
        ClipboardImage::Bgrx { width, height, mut pixels } => {
            check_clipboard_dimensions(width, height)?;
            for pixel in pixels.chunks_exact_mut(4) {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            encode_rgba(width, height, &pixels).ok_or(ImageError::Invalid)?
        }
    };
    if bytes.len() > CLIPBOARD_IMAGE_FILE_LIMIT {
        return Err(ImageError::TooLarge);
    }
    Ok(bytes)
}

fn check_clipboard_dimensions(width: u32, height: u32) -> Result<(), ImageError> {
    let count = u64::from(width) * u64::from(height);
    if count == 0 {
        return Err(ImageError::Invalid);
    }
    if count > CLIPBOARD_IMAGE_PIXEL_LIMIT {
        return Err(ImageError::TooLarge);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Cursor, time::SystemTime};

    #[test]
    fn normalizes_clipboard_bitmap_and_previews_it_from_memory() {
        let png = clipboard_png(ClipboardImage::Bgrx {
            width: 1,
            height: 1,
            pixels: vec![11, 33, 55, 0],
        }).unwrap();
        let mut reader = png::Decoder::new(Cursor::new(&png)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(pixels, [55, 33, 11, 255]);
        assert!(clipboard_data_url(&png).is_some());

        let transparent = encode_rgba(1, 1, &[20, 40, 60, 100]).unwrap();
        assert_eq!(clipboard_png(ClipboardImage::Png(transparent.clone())).unwrap(), transparent);
        assert_eq!(clipboard_png(ClipboardImage::Png(vec![0; 10])), Err(ImageError::Invalid));
        assert_eq!(check_clipboard_dimensions(8192, 8192), Err(ImageError::TooLarge));
    }

    #[test]
    fn scales_a_transparent_png_and_skips_unreadable_images() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("yo-desk-preview-{nonce}.png"));
        let mut source = Vec::new();
        let mut encoder = png::Encoder::new(&mut source, 160, 80);
        encoder.set_color(png::ColorType::Rgba);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[40, 80, 120, 128].repeat(160 * 80))
            .unwrap();
        fs::write(&path, source).unwrap();
        let preview = data_url(&path);
        fs::remove_file(&path).unwrap();

        let preview = preview.unwrap();
        let bytes = STANDARD
            .decode(preview.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height), (128, 64));
        // The Windows scaler can round color channels when premultiplying alpha.
        for (actual, expected) in pixels[..3].iter().zip([40, 80, 120]) {
            assert!(actual.abs_diff(expected) <= 1);
        }
        assert_eq!(pixels[3], 128);
        assert!(data_url(&path).is_none());
    }
}
