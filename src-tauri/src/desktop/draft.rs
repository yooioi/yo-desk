use std::{collections::HashSet, path::PathBuf, sync::Mutex};

use serde::{Deserialize, Serialize};
use yo_desk_core::{valid_transfer_name, Language, OutgoingFile, SharingView, TransferStatus, FILE_LIMIT, TEXT_FILE_LIMIT};

#[derive(Default)]
pub(super) struct SendDraft {
    draft: Mutex<Draft>,
    pub(super) preview: tauri::async_runtime::Mutex<()>,
}

#[derive(Default)]
struct Draft {
    next: u32,
    files: Vec<(u32, OutgoingFile)>,
    submitted: Vec<([u8; 16], Vec<FileName>)>,
}

#[derive(Serialize)]
pub(super) struct FileView {
    id: u32,
    name: String,
    size: u64,
    folder_file_count: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct FileName {
    id: u32,
    name: String,
}

#[derive(Deserialize)]
pub(super) struct TextDraft {
    pub(super) name: String,
    pub(super) body: String,
}

const CLIPBOARD_IMAGES_DRAFT_LIMIT: u64 = 128 * 1024 * 1024;

pub(super) fn limit_error(language: Language) -> String {
    language
        .text(
            "待发送列表最多可添加 64 项。",
            "The send list can hold up to 64 items.",
        )
        .to_owned()
}

pub(super) fn stage_error(language: Language) -> String {
    language
        .text(
            "无法添加所选内容。请选择可读取的文件或文件夹。文件夹不能包含链接或超过 4,096 个子项。",
            "Could not add the selection. Use readable files or folders with no links and at most 4,096 entries.",
        )
        .to_owned()
}

impl SendDraft {
    pub(super) fn stage(&self, paths: Vec<PathBuf>, language: Language) -> Result<(), String> {
        if paths.len() > FILE_LIMIT {
            return Err(limit_error(language));
        }
        let staged = paths
            .into_iter()
            .map(OutgoingFile::new)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| stage_error(language))?;
        if staged.is_empty() {
            return Err(stage_error(language));
        }
        let mut draft = self.draft.lock().unwrap();
        let mut seen: HashSet<_> = draft
            .files
            .iter()
            .filter_map(|(_, file)| file.path())
            .collect();
        let staged: Vec<_> = staged
            .iter()
            .filter(|file| file.path().is_some_and(|path| seen.insert(path)))
            .collect();
        if draft.files.len() + staged.len() > FILE_LIMIT {
            return Err(limit_error(language));
        }
        for file in staged {
            draft.next = draft.next.wrapping_add(1);
            let id = draft.next;
            draft.files.push((id, file.clone()));
        }
        Ok(())
    }

    pub(super) fn stage_image(&self, png: Vec<u8>, language: Language) -> Result<(), String> {
        let mut draft = self.draft.lock().unwrap();
        if draft.files.len() >= FILE_LIMIT {
            return Err(limit_error(language));
        }
        let image_bytes: u64 = draft.files.iter()
            .filter(|(_, file)| file.clipboard_png().is_some())
            .map(|(_, file)| file.size)
            .sum();
        if image_bytes + png.len() as u64 > CLIPBOARD_IMAGES_DRAFT_LIMIT {
            return Err(language.text(
                "待发送列表中的剪贴板图片总大小不能超过 128 MiB。",
                "Clipboard images in the send list cannot exceed 128 MiB in total.",
            ).to_owned());
        }
        let id = draft.next.wrapping_add(1);
        let label = language.text("剪贴板图片", "clipboard-image");
        let file = OutgoingFile::clipboard_image(format!("{label}-{id}.png"), png)
            .map_err(|_| language.text("无法添加剪贴板图片。", "Could not add the clipboard image.").to_owned())?;
        draft.next = id;
        draft.files.push((id, file));
        Ok(())
    }

    pub(super) fn view(&self) -> Vec<FileView> {
        self.draft
            .lock()
            .unwrap()
            .files
            .iter()
            .map(|(id, file)| FileView {
                id: *id,
                name: file.name.clone(),
                size: file.size,
                folder_file_count: file.folder_file_count(),
            })
            .collect()
    }

    pub(super) fn preview_file(&self, id: u32) -> Option<OutgoingFile> {
        let draft = self.draft.lock().unwrap();
        let (_, file) = draft.files.iter().find(|(item, _)| *item == id)?;
        if file.folder_file_count().is_some() {
            return None;
        }
        Some(file.clone())
    }

    pub(super) fn selection(
        &self,
        names: &[FileName],
        text: Option<TextDraft>,
        language: Language,
    ) -> Result<Vec<OutgoingFile>, String> {
        let changed = || {
            language
                .text(
                    "待发送列表已变更，请检查后重试。",
                    "The send list changed. Review it and try again.",
                )
                .to_owned()
        };
        if !(1..=FILE_LIMIT).contains(&(names.len() + usize::from(text.is_some()))) {
            return Err(language
                .text(
                    "每批只能发送 1 至 64 项，生成的 TXT 也计入其中。",
                    "Send 1–64 items per batch, including the generated TXT.",
                )
                .to_owned());
        }
        let text_file = text
            .map(|text| {
                if text.body.is_empty() || text.body.len() > TEXT_FILE_LIMIT {
                    return Err(language
                        .text(
                            "请输入文字，正文最多 256 KiB。",
                            "Enter some text. The limit is 256 KiB.",
                        )
                        .to_owned());
                }
                OutgoingFile::text(text.name, text.body).map_err(|_| {
                    language
                        .text("请输入有效的 TXT 文件名。", "Enter a valid TXT file name.")
                        .to_owned()
                })
            })
            .transpose()?;
        let draft = self.draft.lock().unwrap();
        let mut seen = HashSet::new();
        names
            .iter()
            .map(|entry| {
                if !valid_transfer_name(&entry.name) {
                    return Err(language
                        .text(
                            "有文件名无效。请填写 Windows 支持的文件名。",
                            "A file name is invalid. Enter a name supported by Windows.",
                        )
                        .to_owned());
                }
                if !seen.insert(entry.id) {
                    return Err(changed());
                }
                let (_, file) = draft
                    .files
                    .iter()
                    .find(|(id, _)| *id == entry.id)
                    .ok_or_else(changed)?;
                let mut file = file.clone();
                file.name.clone_from(&entry.name);
                Ok(file)
            })
            .chain(text_file.into_iter().map(Ok))
            .collect()
    }

    pub(super) fn remove(&self, id: u32) {
        self.draft.lock().unwrap().files.retain(|(item, _)| *item != id);
    }

    pub(super) fn track_sent(&self, id: [u8; 16], files: Vec<FileName>) {
        let mut draft = self.draft.lock().unwrap();
        draft.submitted.push((id, files));
        if draft.submitted.len() > 13 {
            draft.submitted.remove(0);
        }
    }

    pub(super) fn settle_sent(&self, sharing: &SharingView) {
        let mut draft = self.draft.lock().unwrap();
        let records = || sharing.transfer.iter().chain(&sharing.history);
        let mut sent = Vec::new();
        draft.submitted.retain(|(id, files)| {
            if records().any(|transfer| transfer.id == *id && transfer.status == TransferStatus::Complete) {
                sent.extend(files.iter().map(|file| file.id));
                false
            } else {
                true
            }
        });
        draft.files.retain(|(id, _)| !sent.contains(id));
    }

    #[cfg(test)]
    pub(super) fn clear_sent(&self, files: &[FileName]) {
        self.draft.lock().unwrap().files.retain(|(id, _)| !files.iter().any(|file| file.id == *id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn stages_and_selects_a_clipboard_image() {
        let mut png = Vec::new();
        png::Encoder::new(&mut png, 1, 1)
            .write_header().unwrap().write_image_data(&[7]).unwrap();
        let draft = SendDraft::default();
        draft.stage_image(png.clone(), Language::En).unwrap();
        let entry = draft.view().pop().unwrap();
        assert_eq!(entry.name, "clipboard-image-1.png");
        assert_eq!(entry.size, png.len() as u64);
        let selected = [FileName { id: entry.id, name: "screenshot.png".into() }];
        let files = draft.selection(&selected, None, Language::En).unwrap();
        assert_eq!(files[0].name, "screenshot.png");
        assert_eq!(files[0].clipboard_png().as_deref(), Some(png.as_slice()));
        draft.clear_sent(&selected);
        assert!(draft.view().is_empty());
        assert_eq!(files[0].clipboard_png().as_deref(), Some(png.as_slice()));
    }

    #[test]
    fn generated_text_counts_toward_the_batch_limit() {
        let draft = SendDraft::default();
        let text = || TextDraft {
            name: "notes.txt".into(),
            body: "中文
"
            .into(),
        };
        let selection = draft.selection(&[], Some(text()), Language::En).unwrap();
        assert_eq!(selection[0].size, 7);
        let entries: Vec<_> = (0..64)
            .map(|id| FileName {
                id,
                name: "file.txt".into(),
            })
            .collect();
        assert!(
            matches!(draft.selection(&entries, Some(text()), Language::En), Err(error) if error.contains("including the generated TXT"))
        );
    }

    #[test]
    fn stages_deduplicated_files_and_validates_send_names() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("yo-desk-draft-{nonce}.txt"));
        fs::write(&path, b"draft").unwrap();
        let draft = SendDraft::default();
        let language = Language::En;
        draft
            .stage(vec![path.clone(), path.clone()], language)
            .unwrap();
        assert!(draft
            .stage(vec![path.clone(), path.with_extension("missing")], language)
            .is_err());
        let view = draft.view();
        assert_eq!(view.len(), 1);
        assert_eq!(view[0].size, 5);

        let id = view[0].id;
        assert_eq!(draft.preview_file(id).unwrap().path(), Some(path.as_path()));
        let invalid = FileName {
            id,
            name: "../outside.txt".to_owned(),
        };
        assert!(draft.selection(&[invalid], None, language).is_err());
        let rename = FileName {
            id,
            name: "renamed.txt".to_owned(),
        };
        let selection = draft
            .selection(
                &[FileName {
                    id,
                    name: rename.name.clone(),
                }],
                None,
                language,
            )
            .unwrap();
        assert_eq!(selection[0].path(), Some(path.as_path()));
        assert_eq!(selection[0].name, rename.name);
        assert_eq!(
            draft.view()[0].name,
            path.file_name().unwrap().to_str().unwrap()
        );
        draft.clear_sent(&[rename]);
        assert!(draft.view().is_empty());
        assert!(draft.preview_file(id).is_none());
        assert_eq!(fs::read(&path).unwrap(), b"draft");
        fs::remove_file(path).unwrap();
    }
}
