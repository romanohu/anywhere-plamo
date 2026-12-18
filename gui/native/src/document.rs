//! Write one rendered page at a time. Only publish a complete document.
use base64::Engine;
use flate2::{write::ZlibEncoder, Compression};
use std::{
    io::{self, Cursor, Seek, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};
use tauri::Manager;
use tempfile::NamedTempFile;

#[derive(Default)]
pub struct State {
    pub open: AtomicBool,
    export: Mutex<Option<Export>>,
}

#[tauri::command]
pub fn set_document_open(window: tauri::WebviewWindow, state: tauri::State<'_, State>, open: bool) {
    if window.label() == "main" {
        state.open.store(open, Ordering::Relaxed);
    }
}

#[tauri::command]
pub fn cancel_document_export(window: tauri::WebviewWindow, state: tauri::State<'_, State>) {
    if window.label() == "main" {
        if let Ok(mut export) = state.export.lock() {
            *export = None;
        }
    }
}

#[derive(serde::Deserialize)]
pub struct Page {
    name: String,
    number: usize,
    count: usize,
    image: String,
    // PDF dimensions in points, including page rotation.
    size: Option<[f64; 2]>,
}

#[tauri::command]
pub async fn export_document_page(
    window: tauri::WebviewWindow,
    page: Page,
) -> Result<Option<String>, String> {
    if window.label() != "main" {
        return Err("ファイル画面から保存してください。".into());
    }
    let directory = window
        .path()
        .download_dir()
        .or_else(|_| window.path().home_dir().map(|home| home.join("Downloads")))
        .map_err(|_| "ダウンロードフォルダが見つかりません。")?;
    tauri::async_runtime::spawn_blocking(move || {
        let state = window.state::<State>();
        let mut slot = state
            .export
            .lock()
            .map_err(|_| "保存状態を取得できません。")?;
        append(&mut slot, &directory, page)
            .map_err(|error| format!("訳文を保存できませんでした。{error}"))
    })
    .await
    .map_err(|error| error.to_string())?
}

struct Export {
    file: NamedTempFile,
    offsets: Vec<u64>,
    count: usize,
}

fn append(slot: &mut Option<Export>, directory: &Path, page: Page) -> io::Result<Option<String>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "ページのデータが不正です。");
    if page.count > 1_000_000
        || page.number == 0
        || page.number > page.count
        || page.image.len() > 24 * 1024 * 1024
    {
        return Err(invalid());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(
            page.image
                .strip_prefix("data:image/png;base64,")
                .ok_or_else(invalid)?,
        )
        .map_err(|_| invalid())?;
    let mut reader = image::ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|_| invalid())?;
    let mut export = if page.number == 1 {
        std::fs::create_dir_all(directory)?;
        Export {
            file: NamedTempFile::new_in(directory)?,
            offsets: Vec::new(),
            count: page.count,
        }
    } else {
        slot.take().ok_or_else(invalid)?
    };
    let extension = if let Some([width, height]) = page.size {
        if ![width, height]
            .iter()
            .all(|v| v.is_finite() && *v > 0.0 && *v <= 1_000_000.0)
            || page.count != export.count
            || export.offsets.len() != 3 * (page.number - 1)
        {
            return Err(invalid());
        }
        export.pdf_page(image.into_rgb8(), width, height)?;
        if page.number < page.count {
            *slot = Some(export);
            return Ok(None);
        }
        export.finish_pdf()?;
        "pdf"
    } else {
        if page.count != 1 {
            return Err(invalid());
        }
        export.file.write_all(&bytes)?;
        "png"
    };
    export.file.as_file().sync_all()?;
    let stem: String = Path::new(&page.name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document")
        .chars()
        .filter(|c| !c.is_control() && !r#"\/:*?"<>|"#.contains(*c))
        .take(48)
        .collect();
    for index in 1..1000 {
        let suffix = if index == 1 {
            String::new()
        } else {
            format!("-{index}")
        };
        let path = directory.join(format!("{stem}-translated{suffix}.{extension}"));
        match export.file.persist_noclobber(&path) {
            Ok(_) => return Ok(Some(path.display().to_string())),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                export.file = error.file
            }
            Err(error) => return Err(error.error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "同名のファイルが多すぎます。",
    ))
}

impl Export {
    fn object(&mut self) -> io::Result<()> {
        self.offsets.push(self.file.stream_position()?);
        writeln!(self.file, "{} 0 obj", self.offsets.len())
    }

    fn pdf_page(&mut self, image: image::RgbImage, width: f64, height: f64) -> io::Result<()> {
        // Each page has three consecutive objects: image, drawing commands, page.
        // The page tree and catalog follow the last page, so no seek-back or
        // buffering of previous pages is needed.
        if self.offsets.is_empty() {
            self.file.write_all(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")?;
        }
        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
        zlib.write_all(image.as_raw())?;
        let data = zlib.finish()?;
        self.object()?;
        let id = self.offsets.len();
        writeln!(self.file, "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream", image.width(), image.height(), data.len())?;
        self.file.write_all(&data)?;
        writeln!(self.file, "\nendstream\nendobj")?;
        self.object()?;
        let draw = format!("q {width:.4} 0 0 {height:.4} 0 0 cm /Im Do Q\n");
        writeln!(
            self.file,
            "<< /Length {} >>\nstream\n{draw}endstream\nendobj",
            draw.len()
        )?;
        self.object()?;
        writeln!(self.file, "<< /Type /Page /Parent {} 0 R /MediaBox [0 0 {width:.4} {height:.4}] /Resources << /XObject << /Im {id} 0 R >> >> /Contents {} 0 R >>\nendobj", self.count * 3 + 1, id + 1)
    }

    fn finish_pdf(&mut self) -> io::Result<()> {
        self.object()?;
        write!(self.file, "<< /Type /Pages /Count {} /Kids [", self.count)?;
        for n in 1..=self.count {
            write!(self.file, "{} 0 R ", n * 3)?;
        }
        writeln!(self.file, "] >>\nendobj")?;
        self.object()?;
        writeln!(
            self.file,
            "<< /Type /Catalog /Pages {} 0 R >>\nendobj",
            self.offsets.len() - 1
        )?;
        let xref = self.file.stream_position()?;
        let size = self.offsets.len() + 1;
        writeln!(self.file, "xref\n0 {size}\n0000000000 65535 f ")?;
        for offset in &self.offsets {
            writeln!(self.file, "{offset:010} 00000 n ")?;
        }
        writeln!(
            self.file,
            "trailer\n<< /Size {size} /Root {} 0 R >>\nstartxref\n{xref}\n%%EOF",
            size - 1
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(number: usize) -> Page {
        let png = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("../../../tests/fixtures/ocr-english.png"));
        Page {
            name: "../paper.pdf".into(),
            number,
            count: 2,
            image: format!("data:image/png;base64,{png}"),
            size: Some([600., 800.]),
        }
    }

    #[test]
    fn only_complete_exports_are_published_and_existing_files_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("paper-translated.pdf");
        let mut slot = None;
        assert!(append(&mut slot, dir.path(), page(2)).is_err());
        assert!(append(&mut slot, dir.path(), page(1)).unwrap().is_none());
        assert!(!target.exists());
        drop(slot.take());
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);

        std::fs::write(&target, b"original").unwrap();
        append(&mut slot, dir.path(), page(1)).unwrap();
        let path = append(&mut slot, dir.path(), page(2)).unwrap().unwrap();
        assert_eq!(Path::new(&path), dir.path().join("paper-translated-2.pdf"));
        assert_eq!(std::fs::read(target).unwrap(), b"original");
        assert!(std::fs::read(path).unwrap().ends_with(b"%%EOF\n"));
    }
}
