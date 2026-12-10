use windows::{
    core::{w, BOOL},
    Win32::Graphics::DirectWrite::{DWriteCreateFactory, IDWriteFactory, DWRITE_FACTORY_TYPE_SHARED},
};

pub(super) fn installed() -> windows::core::Result<Vec<String>> {
    // DirectWrite provides family names rather than individual faces or font file names.
    unsafe {
        let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let mut collection = None;
        factory.GetSystemFontCollection(&mut collection, true)?;
        let collection = collection.ok_or_else(windows::core::Error::empty)?;
        let mut fonts = Vec::new();
        for index in 0..collection.GetFontFamilyCount() {
            let names = collection.GetFontFamily(index)?.GetFamilyNames()?;
            if names.GetCount() == 0 {
                continue;
            }
            let mut name_index = 0;
            let mut has_english = BOOL(0);
            names.FindLocaleName(w!("en-us"), &mut name_index, &mut has_english)?;
            let name_index = if has_english.as_bool() { name_index } else { 0 };
            let length = names.GetStringLength(name_index)? as usize;
            let mut buffer = vec![0; length + 1];
            names.GetString(name_index, &mut buffer)?;
            let name = String::from_utf16_lossy(&buffer[..length]);
            if !name.is_empty() {
                fonts.push(name);
            }
        }
        fonts.sort_unstable();
        fonts.dedup();
        Ok(fonts)
    }
}
