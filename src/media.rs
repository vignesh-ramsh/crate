//! Media detection and thumbnails.
//!
//! * **Detection** looks at magic bytes only. The client's declared content
//!   type is never trusted to decide whether something is an image or video.
//! * **Images** are decoded in-process with the pure-Rust `image` crate
//!   (no C decoders), with a pixel cap against decompression bombs, EXIF
//!   orientation applied, and alpha flattened onto white.
//! * **Videos** go through `ffmpeg` as a child process: demuxers restricted to
//!   real video containers (no HLS/concat playlists that could read other
//!   files), file protocol only, capped allocation, hard timeout, killed on
//!   drop.
//! * Thumbnails are re-encoded JPEGs, so EXIF/GPS metadata never leaks.
//! * Only sizes named in the config can be generated, so callers cannot
//!   exhaust disk or CPU by asking for arbitrary sizes.
//! * One job per (file, size) at a time; a semaphore bounds total CPU use.

use std::{
    collections::HashMap,
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{bail, Context};
use image::{
    codecs::jpeg::JpegEncoder, imageops::FilterType, DynamicImage, ImageDecoder, ImageReader,
};
use tokio::sync::Semaphore;

use crate::{
    app::AppState,
    config::ThumbnailConfig,
    storage::Layout,
    store::{FileKind, FileMeta, ThumbStatus},
};

/// Bytes needed by [`sniff`] (MPEG-TS needs two 188-byte packets).
pub const SNIFF_LEN: usize = 512;

/// Identifies decodable images and common video containers from the first
/// bytes of a file. Returns the kind and the canonical MIME type.
pub fn sniff(head: &[u8]) -> Option<(FileKind, &'static str)> {
    use image::ImageFormat as F;
    if let Ok(fmt) = image::guess_format(head) {
        let mime = match fmt {
            F::Jpeg => "image/jpeg",
            F::Png => "image/png",
            F::Gif => "image/gif",
            F::WebP => "image/webp",
            F::Bmp => "image/bmp",
            F::Tiff => "image/tiff",
            _ => return None,
        };
        return Some((FileKind::Image, mime));
    }
    let at = |i: usize, s: &[u8]| head.get(i..i + s.len()) == Some(s);
    if at(4, b"ftyp") {
        let brand = head.get(8..12).unwrap_or_default();
        // HEIF/AVIF stills also use ftyp; they are images we cannot decode.
        if [b"heic", b"heix", b"mif1", b"msf1", b"avif", b"avis"]
            .iter()
            .any(|b| brand == *b)
        {
            return None;
        }
        let mime = match brand {
            b"qt  " => "video/quicktime",
            b if b.starts_with(b"3g") => "video/3gpp",
            _ => "video/mp4",
        };
        return Some((FileKind::Video, mime));
    }
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        let webm = head[..head.len().min(64)].windows(4).any(|w| w == b"webm");
        return Some((
            FileKind::Video,
            if webm {
                "video/webm"
            } else {
                "video/x-matroska"
            },
        ));
    }
    if at(0, b"RIFF") && at(8, b"AVI ") {
        return Some((FileKind::Video, "video/x-msvideo"));
    }
    if at(0, b"FLV\x01") {
        return Some((FileKind::Video, "video/x-flv"));
    }
    if at(0, &[0, 0, 1, 0xBA]) {
        return Some((FileKind::Video, "video/mpeg"));
    }
    if head.len() >= 377 && head[0] == 0x47 && head[188] == 0x47 && head[376] == 0x47 {
        return Some((FileKind::Video, "video/mp2t"));
    }
    None
}

/// Content types a browser may render inline without risk. Anything else
/// (HTML, SVG, XML, JS, ...) is always served as an attachment.
pub fn safe_inline(content_type: &str) -> bool {
    let ct = content_type.split(';').next().unwrap_or("").trim();
    matches!(
        ct,
        "image/jpeg"
            | "image/png"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/avif"
            | "application/pdf"
            | "text/plain"
    ) || ct.starts_with("video/")
        || ct.starts_with("audio/")
}

#[derive(Debug, thiserror::Error)]
pub enum ThumbError {
    #[error("this file has no thumbnails")]
    NotApplicable,
    #[error("unknown thumbnail size")]
    UnknownSize,
    #[error("thumbnail could not be generated")]
    Failed,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

pub struct Thumbnailer {
    cfg: ThumbnailConfig,
    sem: Semaphore,
    inflight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Thumbnailer {
    pub fn new(cfg: ThumbnailConfig) -> Self {
        Self {
            sem: Semaphore::new(cfg.concurrency.max(1)),
            cfg,
            inflight: Mutex::new(HashMap::new()),
        }
    }

    pub fn enabled_for(&self, kind: FileKind) -> bool {
        self.cfg.enabled && (kind == FileKind::Image || (kind == FileKind::Video && self.cfg.video))
    }

    pub fn initial_status(&self, kind: FileKind) -> ThumbStatus {
        if self.enabled_for(kind) {
            ThumbStatus::Pending
        } else {
            ThumbStatus::None
        }
    }

    pub fn default_size(&self) -> &str {
        &self.cfg.default_size
    }

    pub fn size_names(&self) -> Vec<&str> {
        self.cfg.sizes.keys().map(String::as_str).collect()
    }

    pub fn is_size(&self, name: &str) -> bool {
        self.cfg.sizes.contains_key(name)
    }

    /// Kicks off generation of the default size in the background.
    pub fn spawn_eager(&self, st: &AppState, meta: &FileMeta) {
        if self.cfg.eager && self.enabled_for(meta.kind) {
            let (st, meta) = (st.clone(), meta.clone());
            tokio::spawn(async move {
                let size = st.thumbs.default_size().to_owned();
                let _ = st.thumbs.ensure(&st, &meta, &size).await;
            });
        }
    }

    /// Makes sure the thumbnail exists, generating it if needed, and returns
    /// its path relative to the storage root.
    pub async fn ensure(
        &self,
        st: &AppState,
        meta: &FileMeta,
        size: &str,
    ) -> Result<String, ThumbError> {
        if !self.enabled_for(meta.kind) {
            return Err(ThumbError::NotApplicable);
        }
        let px = *self.cfg.sizes.get(size).ok_or(ThumbError::UnknownSize)?;
        let rel = meta.thumb_rel_uri(size);
        let abs = st.layout.abs(&rel);
        if tokio::fs::try_exists(&abs).await.unwrap_or(false) {
            return Ok(rel);
        }
        if meta.thumbnail == ThumbStatus::Failed {
            return Err(ThumbError::Failed);
        }

        let key = format!("{}:{size}", meta.id);
        let lock = self
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_default()
            .clone();
        let result = async {
            let _one_at_a_time = lock.lock().await;
            if tokio::fs::try_exists(&abs).await.unwrap_or(false) {
                return Ok(rel.clone());
            }
            let _permit = self
                .sem
                .acquire()
                .await
                .map_err(|e| ThumbError::Internal(e.into()))?;
            let src = st.layout.abs(&meta.rel_uri());
            let tmp = st.layout.new_tmp_path();
            let rendered = match meta.kind {
                FileKind::Image => {
                    let (src, tmp, q, maxpx) = (
                        src.clone(),
                        tmp.clone(),
                        self.cfg.quality,
                        self.cfg.max_input_pixels,
                    );
                    tokio::task::spawn_blocking(move || render_image(&src, &tmp, px, q, maxpx))
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r)
                }
                FileKind::Video => self.render_video(&src, &tmp, px).await,
                FileKind::Other => Err(anyhow::anyhow!("not media")),
            };
            if let Err(e) = rendered {
                Layout::remove_quiet(tmp).await;
                tracing::warn!(id = %meta.id, size, error = format!("{e:#}"), "thumbnail failed");
                let id = meta.id.clone();
                st.store
                    .run(move |s| s.set_thumbnail(&id, ThumbStatus::Failed))
                    .await?;
                return Err(ThumbError::Failed);
            }
            let dest = st
                .layout
                .commit(tmp, rel.clone())
                .await
                .context("storing thumbnail")?;
            let id = meta.id.clone();
            if st
                .store
                .run(move |s| s.set_thumbnail(&id, ThumbStatus::Ready))
                .await?
                .is_none()
            {
                // The file was deleted while we were rendering.
                Layout::remove_quiet(dest).await;
                return Err(ThumbError::NotApplicable);
            }
            tracing::info!(id = %meta.id, size, "thumbnail generated");
            Ok(rel.clone())
        }
        .await;
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        result
    }

    async fn render_video(&self, src: &Path, dst: &Path, px: u32) -> anyhow::Result<()> {
        // ffmpeg's JPEG qscale: 2 (best) .. 31 (worst).
        let q = (31 - (self.cfg.quality as i32 * 29 / 100))
            .clamp(2, 31)
            .to_string();
        let vf =
            format!("scale=w='min(iw,{px})':h='min(ih,{px})':force_original_aspect_ratio=decrease");
        let input = format!("file:{}", src.display());
        let output = format!("file:{}", dst.display());
        // Try 1s in (skips black intro frames), then the very first frame for short clips.
        for seek in ["1", "0"] {
            let child = tokio::process::Command::new(&self.cfg.ffmpeg_path)
                .args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-threads",
                    "1",
                ])
                .args(["-max_alloc", "536870912"])
                .args(["-protocol_whitelist", "file"])
                .args([
                    "-format_whitelist",
                    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,flv,mpeg,mpegts",
                ])
                .args(["-ss", seek, "-i", &input])
                .args(["-map", "0:v:0", "-frames:v", "1", "-an", "-sn", "-dn"])
                .args([
                    "-vf", &vf, "-pix_fmt", "yuvj420p", "-q:v", &q, "-f", "image2", "-c:v", "mjpeg",
                ])
                .arg(&output)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .with_context(|| format!("starting {}", self.cfg.ffmpeg_path.display()))?;
            let out = tokio::time::timeout(
                Duration::from_secs(self.cfg.ffmpeg_timeout_secs),
                child.wait_with_output(),
            )
            .await
            .context("ffmpeg timed out")??;
            let size = tokio::fs::metadata(dst).await.map(|m| m.len()).unwrap_or(0);
            if out.status.success() && size > 0 {
                return Ok(());
            }
            if seek == "0" {
                let err = String::from_utf8_lossy(&out.stderr);
                bail!(
                    "ffmpeg failed ({}): {}",
                    out.status,
                    err.chars().take(300).collect::<String>()
                );
            }
        }
        unreachable!()
    }

    /// Deletes every stored thumbnail of a file (including sizes no longer configured).
    pub async fn remove_all(&self, layout: &Layout, meta: &FileMeta) {
        let original = layout.abs(&meta.rel_uri());
        let prefix = format!("{}.", meta.id);
        let Some(dir) = original.parent().map(PathBuf::from) else {
            return;
        };
        let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
            return;
        };
        while let Ok(Some(e)) = rd.next_entry().await {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&prefix) && name.ends_with(".jpg") {
                Layout::remove_quiet(e.path()).await;
            }
        }
    }
}

fn render_image(
    src: &Path,
    dst: &Path,
    px: u32,
    quality: u8,
    max_pixels: u64,
) -> anyhow::Result<()> {
    let open = || -> anyhow::Result<ImageReader<BufReader<std::fs::File>>> {
        Ok(ImageReader::new(BufReader::new(std::fs::File::open(src)?)).with_guessed_format()?)
    };
    // Header-only pass: refuse huge canvases before allocating anything.
    let (w, h) = open()?.into_dimensions()?;
    if (w as u64) * (h as u64) > max_pixels {
        bail!("image is {w}x{h}, above max_input_pixels");
    }
    let mut reader = open()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(w);
    limits.max_image_height = Some(h);
    limits.max_alloc = Some((w as u64) * (h as u64) * 8 + 64 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);

    if img.width() > px || img.height() > px {
        img = img.resize(px, px, FilterType::Triangle);
    }
    let rgb = if img.color().has_alpha() {
        let rgba = img.to_rgba8();
        let mut rgb = image::RgbImage::new(rgba.width(), rgba.height());
        for (s, d) in rgba.pixels().zip(rgb.pixels_mut()) {
            let a = s[3] as u32;
            for c in 0..3 {
                d[c] = ((s[c] as u32 * a + 255 * (255 - a)) / 255) as u8;
            }
        }
        rgb
    } else {
        img.to_rgb8()
    };

    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    let mut w = BufWriter::new(file);
    JpegEncoder::new_with_quality(&mut w, quality).encode_image(&rgb)?;
    let file = w.into_inner().map_err(|e| e.into_error())?;
    let mut file = file;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffing() {
        assert_eq!(
            sniff(b"\x89PNG\r\n\x1a\n0000"),
            Some((FileKind::Image, "image/png"))
        );
        assert_eq!(
            sniff(b"\xff\xd8\xff\xe0000"),
            Some((FileKind::Image, "image/jpeg"))
        );
        assert_eq!(
            sniff(b"\0\0\0\x18ftypisom0000"),
            Some((FileKind::Video, "video/mp4"))
        );
        assert_eq!(
            sniff(b"\0\0\0\x18ftypqt  0000"),
            Some((FileKind::Video, "video/quicktime"))
        );
        assert_eq!(sniff(b"\0\0\0\x18ftypheic0000"), None);
        assert_eq!(
            sniff(b"\x1a\x45\xdf\xa3\x01\x42\x82\x84webm"),
            Some((FileKind::Video, "video/webm"))
        );
        assert_eq!(sniff(b"<html><script>"), None);
        assert_eq!(sniff(b"<svg xmlns="), None);
        assert_eq!(sniff(b""), None);
    }

    #[test]
    fn inline_policy() {
        assert!(safe_inline("image/png"));
        assert!(safe_inline("video/mp4"));
        assert!(!safe_inline("text/html"));
        assert!(!safe_inline("image/svg+xml"));
        assert!(!safe_inline("application/xhtml+xml"));
    }
}
