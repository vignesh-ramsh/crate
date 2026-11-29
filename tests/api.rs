//! HTTP-level tests. They need Redis/Valkey (`CRATE_TEST_REDIS_URL`, default
//! `redis://127.0.0.1:6379/15`); each test uses its own key prefix. Tests are
//! skipped with a message when Redis is unreachable. The video test also
//! needs `ffmpeg`.
#![allow(clippy::field_reassign_with_default)]

use std::net::SocketAddr;

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{header, HeaderMap, Method, Request, StatusCode},
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use crate_vault::{
    build_router,
    config::{Delivery, OneTimeMode, Rate},
    util, AppState, Config,
};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

const KEY: &str = "test-key";

struct Ctx {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    app: Router,
}

async fn ctx(tweak: impl FnOnce(&mut Config)) -> Option<Ctx> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let mut cfg = Config::default();
    cfg.storage_root = root.clone();
    cfg.public_base_url = "https://files.test".into();
    cfg.api_key_hashes = vec![util::sha256_hex(KEY)];
    cfg.redis_url = std::env::var("CRATE_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/15".into());
    cfg.redis_prefix = format!("crate-test:{}:", uuid::Uuid::new_v4().simple());
    cfg.upload.max_file_size = 8 * 1024 * 1024;
    cfg.upload.min_free_bytes = 0;
    cfg.thumbnail.eager = false; // deterministic: render on demand in tests
    tweak(&mut cfg);
    let st = match AppState::new(cfg.finish().unwrap()).await {
        Ok(st) => st,
        Err(e) => {
            eprintln!("SKIPPED: {e:#}");
            return None;
        }
    };
    // Every request appears to come from Nginx on loopback.
    let app = build_router(st).layer(axum::Extension(ConnectInfo(SocketAddr::from((
        [127, 0, 0, 1],
        40000,
    )))));
    Some(Ctx {
        _dir: dir,
        root,
        app,
    })
}

macro_rules! ctx {
    ($f:expr) => {
        match ctx($f).await {
            Some(c) => c,
            None => return,
        }
    };
}

fn auth() -> String {
    format!("Bearer {KEY}")
}

impl Ctx {
    async fn send(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        (
            parts.status,
            parts.headers,
            body.collect().await.unwrap().to_bytes().to_vec(),
        )
    }

    async fn try_upload(
        &self,
        path: &str,
        private: &str,
        name: &str,
        ct: &str,
        data: &[u8],
    ) -> (StatusCode, Value) {
        let b = "XBOUNDARYX";
        let mut body = Vec::new();
        for (k, v) in [("path", path), ("private", private)] {
            body.extend(
                format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                    .as_bytes(),
            );
        }
        body.extend(
            format!("--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: {ct}\r\n\r\n")
                .as_bytes(),
        );
        body.extend(data);
        body.extend(format!("\r\n--{b}--\r\n").as_bytes());
        let req = Request::post("/v1/files")
            .header(header::AUTHORIZATION, auth())
            .header("x-real-ip", "10.0.0.1")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={b}"),
            )
            .body(Body::from(body))
            .unwrap();
        let (status, _, body) = self.send(req).await;
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn upload(&self, path: &str, private: &str, name: &str, ct: &str, data: &[u8]) -> Value {
        let (status, v) = self.try_upload(path, private, name, ct, data).await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
        v
    }

    async fn try_link(&self, id: &str, body: &str) -> (StatusCode, Value) {
        let req = Request::post(format!("/v1/files/{id}/links"))
            .header(header::AUTHORIZATION, auth())
            .body(Body::from(body.to_owned()))
            .unwrap();
        let (status, _, body) = self.send(req).await;
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    /// Returns the link path (without the base URL) and the response JSON.
    async fn link(&self, id: &str, body: &str) -> (String, Value) {
        let (status, v) = self.try_link(id, body).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let path = v["url"]
            .as_str()
            .unwrap()
            .strip_prefix("https://files.test")
            .unwrap()
            .to_owned();
        (path, v)
    }

    fn file_rel(&self, vis: &str, path: &str, id: &str) -> std::path::PathBuf {
        self.root.join(format!("{vis}/{path}/{}/{id}", &id[0..2]))
    }
}

fn get(uri: &str, ip: &str, ua: &str) -> Request<Body> {
    Request::get(uri)
        .header("x-real-ip", ip)
        .header(header::USER_AGENT, ua)
        .body(Body::empty())
        .unwrap()
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_fn(w, h, |x, y| {
        image::Rgba([
            (x % 256) as u8,
            (y % 256) as u8,
            128,
            if x < w / 2 { 255 } else { 0 },
        ])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

// ---------------------------------------------------------------------------

#[tokio::test]
async fn layout_and_bound_one_time_link() {
    let c = ctx!(|_| {});
    let v = c
        .upload(
            "payroll/payslips/2026",
            "1",
            "slip.pdf",
            "application/pdf",
            b"%PDF-1.7 hello",
        )
        .await;
    let id = v["id"].as_str().unwrap();
    assert_eq!(v["visibility"], "private");
    assert_eq!(v["kind"], "other");
    assert_eq!(v["thumbnail"], "none");
    // <path>/<first two id chars>/<id>
    let rel = format!("private/payroll/payslips/2026/{}/{id}", &id[0..2]);
    assert_eq!(std::fs::read(c.root.join(&rel)).unwrap(), b"%PDF-1.7 hello");

    let (url, lv) = c.link(id, "").await;
    assert_eq!(lv["one_time"], true);
    assert_eq!(
        lv["variant"], "original",
        "non-media files are served as-is"
    );

    let head = Request::head(&url)
        .header("x-real-ip", "9.9.9.9")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        c.send(head).await.0,
        StatusCode::OK,
        "HEAD does not consume"
    );

    let (status, h, body) = c.send(get(&url, "1.2.3.4", "curl")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(h["x-accel-redirect"], format!("/_vault/{rel}"));
    assert_eq!(h[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(
        h[header::CONTENT_DISPOSITION],
        "attachment; filename=\"slip.pdf\"; filename*=UTF-8''slip.pdf"
    );

    assert_eq!(
        c.send(get(&url, "1.2.3.4", "curl")).await.0,
        StatusCode::OK,
        "same client may resume"
    );
    assert_eq!(
        c.send(get(&url, "5.6.7.8", "curl")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        c.send(get(&url, "1.2.3.4", "firefox")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        c.send(get(&format!("/p/{id}"), "1.2.3.4", "curl")).await.0,
        StatusCode::NOT_FOUND,
        "private not public"
    );
}

#[tokio::test]
async fn one_time_is_configurable() {
    // Strict one-time by default, reusable on request.
    let c = ctx!(|cfg| cfg.link.one_time_mode = OneTimeMode::Strict);
    let id = c
        .upload("a", "1", "x.bin", "application/octet-stream", b"abc")
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (url, _) = c.link(&id, "").await;
    assert_eq!(c.send(get(&url, "1.1.1.1", "ua")).await.0, StatusCode::OK);
    assert_eq!(
        c.send(get(&url, "1.1.1.1", "ua")).await.0,
        StatusCode::NOT_FOUND,
        "strict: single use"
    );

    let (url, v) = c.link(&id, r#"{"one_time":false}"#).await;
    assert_eq!(v["one_time"], false);
    for ip in ["1.1.1.1", "2.2.2.2", "3.3.3.3"] {
        assert_eq!(
            c.send(get(&url, ip, "ua")).await.0,
            StatusCode::OK,
            "reusable link"
        );
    }

    let (url, _) = c.link(&id, r#"{"ttl_secs":1,"one_time":false}"#).await;
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(
        c.send(get(&url, "1.1.1.1", "ua")).await.0,
        StatusCode::NOT_FOUND,
        "redis TTL expired"
    );

    // Revocation.
    let (url, _) = c.link(&id, r#"{"one_time":false}"#).await;
    let token = url.split('/').nth(2).unwrap();
    let req = Request::delete(format!("/v1/links/{token}"))
        .header(header::AUTHORIZATION, auth())
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::NO_CONTENT);
    assert_eq!(
        c.send(get(&url, "1.1.1.1", "ua")).await.0,
        StatusCode::NOT_FOUND
    );

    // Server default reusable, override disabled.
    let c = ctx!(|cfg| {
        cfg.link.one_time = false;
        cfg.link.allow_override = false;
    });
    let id = c
        .upload("a", "1", "x.bin", "application/octet-stream", b"abc")
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, v) = c.link(&id, "").await;
    assert_eq!(v["one_time"], false);
    assert_eq!(
        c.try_link(&id, r#"{"one_time":true}"#).await.0,
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        c.send(get("/d/nope", "1.1.1.1", "ua")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        c.send(get(
            &format!("/d/{}", util::random_token()),
            "1.1.1.1",
            "ua"
        ))
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn images_serve_thumbnails_by_default() {
    let c = ctx!(|_| {});
    // Client lies about the type; magic bytes win.
    let v = c
        .upload("photos/2026", "1", "beach.png", "text/html", &png(800, 600))
        .await;
    let id = v["id"].as_str().unwrap().to_owned();
    assert_eq!(v["kind"], "image");
    assert_eq!(v["content_type"], "image/png");
    assert_eq!(v["thumbnail"], "pending");

    // Default link → default thumbnail size.
    let (url, lv) = c.link(&id, "").await;
    assert_eq!(lv["variant"], "thumbnail");
    assert_eq!(lv["size"], "md");
    let (status, h, _) = c.send(get(&url, "1.1.1.1", "ua")).await;
    assert_eq!(status, StatusCode::OK);
    let thumb_rel = format!("private/photos/2026/{}/{id}.md.jpg", &id[0..2]);
    assert_eq!(h["x-accel-redirect"], format!("/_vault/{thumb_rel}"));
    assert_eq!(h[header::CONTENT_TYPE], "image/jpeg");
    assert!(h[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("inline; filename=\"beach_md.jpg\""));
    let thumb = image::open(c.root.join(&thumb_rel)).unwrap();
    assert_eq!((thumb.width(), thumb.height()), (480, 360));

    // Original only when asked explicitly.
    let (url, lv) = c.link(&id, r#"{"variant":"original"}"#).await;
    assert_eq!(lv["variant"], "original");
    let (_, h, _) = c.send(get(&url, "1.1.1.1", "ua")).await;
    assert_eq!(
        h["x-accel-redirect"],
        format!("/_vault/private/photos/2026/{}/{id}", &id[0..2])
    );
    assert_eq!(h[header::CONTENT_TYPE], "image/png");

    let (_, lv) = c.link(&id, r#"{"size":"sm"}"#).await;
    assert_eq!(lv["size"], "sm");
    assert_eq!(
        c.try_link(&id, r#"{"size":"huge"}"#).await.0,
        StatusCode::BAD_REQUEST,
        "only configured sizes"
    );
    assert_eq!(
        c.try_link(&id, r#"{"variant":"original","size":"sm"}"#)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    let req = Request::get(format!("/v1/files/{id}"))
        .header(header::AUTHORIZATION, auth())
        .body(Body::empty())
        .unwrap();
    let meta: Value = serde_json::from_slice(&c.send(req).await.2).unwrap();
    assert_eq!(meta["thumbnail"], "ready");

    // Public image: thumbnail by default, original with ?original=1.
    let v = c
        .upload("site", "0", "logo.png", "image/png", &png(300, 100))
        .await;
    let pid = v["id"].as_str().unwrap();
    assert_eq!(
        v["original_url"],
        format!("https://files.test/p/{pid}/logo.png?original=1")
    );
    let (_, h, _) = c.send(get(&format!("/p/{pid}"), "1.1.1.1", "ua")).await;
    assert!(h["x-accel-redirect"].to_str().unwrap().ends_with(".md.jpg"));
    let (_, h, _) = c
        .send(get(&format!("/p/{pid}?size=sm"), "1.1.1.1", "ua"))
        .await;
    assert!(h["x-accel-redirect"].to_str().unwrap().ends_with(".sm.jpg"));
    let (_, h, _) = c
        .send(get(&format!("/p/{pid}?original=1"), "1.1.1.1", "ua"))
        .await;
    assert!(h["x-accel-redirect"].to_str().unwrap().ends_with(pid));
    // Small images are not upscaled.
    let t = image::open(
        c.root
            .join(format!("public/site/{}/{pid}.lg.jpg", &pid[0..2])),
    );
    assert!(t.is_err(), "lg not generated until requested");
    c.send(get(&format!("/p/{pid}?size=lg"), "1.1.1.1", "ua"))
        .await;
    let t = image::open(
        c.root
            .join(format!("public/site/{}/{pid}.lg.jpg", &pid[0..2])),
    )
    .unwrap();
    assert_eq!((t.width(), t.height()), (300, 100));

    // Delete removes original and every thumbnail.
    let req = Request::delete(format!("/v1/files/{pid}"))
        .header(header::AUTHORIZATION, auth())
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::NO_CONTENT);
    let left = std::fs::read_dir(c.root.join(format!("public/site/{}", &pid[0..2])))
        .unwrap()
        .count();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn corrupt_media_and_active_content() {
    let c = ctx!(|_| {});
    // PNG magic followed by garbage: detected as image, render fails.
    let mut bad = b"\x89PNG\r\n\x1a\n".to_vec();
    bad.extend([0u8; 200]);
    let id = c.upload("x", "1", "broken.png", "image/png", &bad).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, v) = c.try_link(&id, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    let (_, v) = c.link(&id, r#"{"variant":"original"}"#).await;
    assert_eq!(v["variant"], "original");

    // HTML is never rendered inline, even if asked.
    let v = c
        .upload(
            "x",
            "1",
            "evil.html",
            "text/html",
            b"<script>alert(1)</script>",
        )
        .await;
    let id = v["id"].as_str().unwrap();
    assert_eq!(v["kind"], "other");
    let (url, _) = c.link(id, r#"{"disposition":"inline"}"#).await;
    let (_, h, _) = c.send(get(&url, "1.1.1.1", "ua")).await;
    assert!(h[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("attachment;"));
    assert_eq!(
        h[header::CONTENT_SECURITY_POLICY],
        "default-src 'none'; sandbox"
    );
    assert_eq!(
        c.try_link(id, r#"{"variant":"thumbnail"}"#).await.0,
        StatusCode::BAD_REQUEST
    );

    // Unknown multipart parts are rejected.
    let b = "B";
    let body =
        format!("--{b}\r\nContent-Disposition: form-data; name=\"junk\"\r\n\r\nx\r\n--{b}--\r\n");
    let req = Request::post("/v1/files")
        .header(header::AUTHORIZATION, auth())
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={b}"),
        )
        .body(Body::from(body))
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn video_thumbnail_with_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let mp4 = dir.path().join("clip.mp4");
    let ok = std::process::Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2:size=640x360:rate=10",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&mp4)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("SKIPPED: ffmpeg not available");
        return;
    }
    let c = ctx!(|_| {});
    let v = c
        .upload(
            "videos",
            "1",
            "clip.mp4",
            "application/octet-stream",
            &std::fs::read(&mp4).unwrap(),
        )
        .await;
    let id = v["id"].as_str().unwrap();
    assert_eq!(v["kind"], "video");
    assert_eq!(v["content_type"], "video/mp4");
    let (url, lv) = c.link(id, r#"{"size":"sm"}"#).await;
    assert_eq!(lv["variant"], "thumbnail");
    let (status, h, _) = c.send(get(&url, "1.1.1.1", "ua")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h[header::CONTENT_TYPE], "image/jpeg");
    let t = image::open(
        c.root
            .join(format!("private/videos/{}/{id}.sm.jpg", &id[0..2])),
    )
    .unwrap();
    assert_eq!((t.width(), t.height()), (160, 90));

    // Classic ffmpeg attack: MP4 magic bytes, HLS playlist inside that points
    // at a local file. The demuxer whitelist must refuse to follow it.
    let mut evil = b"\0\0\0\x18ftypisom\0\0\0\0".to_vec();
    evil.extend(
        b"\n#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:10.0,\nfile:/etc/passwd\n#EXT-X-ENDLIST\n",
    );
    let v = c
        .upload("videos", "1", "evil.mp4", "video/mp4", &evil)
        .await;
    let id = v["id"].as_str().unwrap();
    assert_eq!(v["kind"], "video");
    assert_eq!(
        c.try_link(id, "").await.0,
        StatusCode::CONFLICT,
        "render must fail, not read /etc/passwd"
    );
    let leftovers: Vec<_> = std::fs::read_dir(c.root.join(format!("private/videos/{}", &id[0..2])))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&format!("{id}."))
        })
        .collect();
    assert!(leftovers.is_empty());
}

#[tokio::test]
async fn ip_allowlists_are_separate() {
    let c = ctx!(|cfg| {
        cfg.ip_allowlist.upload = vec!["10.0.0.0/8".parse().unwrap()];
        cfg.ip_allowlist.download = vec!["192.168.0.0/16".parse().unwrap()];
    });
    // Upload API: 10/8 only (the helper uploads from 10.0.0.1).
    let id = c.upload("a", "0", "a.txt", "text/plain", b"hi").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let req = Request::get("/v1/files?path=a&private=0")
        .header("x-real-ip", "203.0.113.5")
        .header(header::AUTHORIZATION, auth())
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::FORBIDDEN);
    // Download: 192.168/16 only.
    assert_eq!(
        c.send(get(&format!("/p/{id}"), "192.168.1.9", "ua"))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        c.send(get(&format!("/p/{id}"), "10.0.0.1", "ua")).await.0,
        StatusCode::FORBIDDEN
    );
    // Health check is not subject to either list.
    assert_eq!(
        c.send(get("/healthz", "203.0.113.5", "ua")).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn rate_limits_per_ip_and_class() {
    let c = ctx!(|cfg| {
        cfg.rate_limit.upload = Rate {
            per_second: 0.5,
            burst: 2,
        };
        cfg.rate_limit.download = Rate {
            per_second: 0.0,
            burst: 0,
        };
    });
    let list = |ip: &str| {
        Request::get("/v1/files?path=a")
            .header("x-real-ip", ip)
            .header(header::AUTHORIZATION, auth())
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(c.send(list("7.7.7.7")).await.0, StatusCode::OK);
    assert_eq!(c.send(list("7.7.7.7")).await.0, StatusCode::OK);
    let (status, h, _) = c.send(list("7.7.7.7")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(h["retry-after"], "2");
    assert_eq!(
        c.send(list("8.8.8.8")).await.0,
        StatusCode::OK,
        "other IPs unaffected"
    );
    // Failed auth also consumes budget (no free key guessing).
    let req = Request::get("/v1/files?path=a")
        .header("x-real-ip", "8.8.8.8")
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        c.send(list("8.8.8.8")).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Download class has no limit configured.
    for _ in 0..10 {
        assert_eq!(
            c.send(get("/d/x", "7.7.7.7", "ua")).await.0,
            StatusCode::NOT_FOUND
        );
    }
}

#[tokio::test]
async fn direct_delivery_supports_range() {
    let c = ctx!(|cfg| cfg.delivery = Delivery::Direct);
    let v = c
        .upload(
            "media",
            "0",
            "data.bin",
            "application/octet-stream",
            b"0123456789",
        )
        .await;
    let id = v["id"].as_str().unwrap();
    let req = Request::get(format!("/p/{id}/data.bin"))
        .header(header::RANGE, "bytes=2-5")
        .body(Body::empty())
        .unwrap();
    let (status, h, body) = c.send(req).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"2345");
    assert_eq!(h[header::CONTENT_RANGE], "bytes 2-5/10");
}

#[tokio::test]
async fn api_requires_key_and_validates_input() {
    let c = ctx!(|_| {});
    let req = Request::get("/v1/files?path=a")
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::UNAUTHORIZED);
    for bad in ["a/b/c/d", "..%2Fetc", ".crate"] {
        let req = Request::get(format!("/v1/files?path={bad}"))
            .header(header::AUTHORIZATION, auth())
            .body(Body::empty())
            .unwrap();
        assert_eq!(c.send(req).await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
    // JSON endpoints keep a small body limit.
    let id = c.upload("a", "1", "a.txt", "text/plain", b"x").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let big = format!("{{\"ttl_secs\":60,\"x\":\"{}\"}}", "a".repeat(20_000));
    assert_eq!(c.try_link(&id, &big).await.0, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn low_disk_space_refuses_uploads() {
    let c = ctx!(|cfg| cfg.upload.min_free_bytes = u64::MAX);
    let (status, _) = c.try_upload("a", "1", "a.txt", "text/plain", b"x").await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
}

#[tokio::test]
async fn tus_resumable_upload() {
    let c = ctx!(|cfg| cfg.upload.max_pending_sessions = 1);
    let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let md = format!(
        "path {},private {},filename {},sha256 {}",
        STANDARD.encode("payroll/payslips/2026"),
        STANDARD.encode("1"),
        STANDARD.encode("big.bin"),
        STANDARD.encode(util::sha256_hex(&data)),
    );
    let create = |md: String| {
        Request::post("/v1/uploads")
            .header(header::AUTHORIZATION, auth())
            .header("tus-resumable", "1.0.0")
            .header("upload-length", "100000")
            .header("upload-metadata", md)
            .body(Body::empty())
            .unwrap()
    };
    let (status, h, _) = c.send(create(md.clone())).await;
    assert_eq!(status, StatusCode::CREATED);
    let loc = h[header::LOCATION]
        .to_str()
        .unwrap()
        .strip_prefix("https://files.test")
        .unwrap()
        .to_owned();
    assert_eq!(
        c.send(create(md)).await.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "pending session cap"
    );

    let patch = |offset: usize, bytes: &[u8]| {
        Request::builder()
            .method(Method::PATCH)
            .uri(&loc)
            .header(header::AUTHORIZATION, auth())
            .header("tus-resumable", "1.0.0")
            .header(header::CONTENT_TYPE, "application/offset+octet-stream")
            .header("upload-offset", offset)
            .body(Body::from(bytes.to_vec()))
            .unwrap()
    };
    assert_eq!(
        c.send(patch(0, &data[..40_000])).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        c.send(patch(10, &data[10..20])).await.0,
        StatusCode::CONFLICT
    );
    let req = Request::head(&loc)
        .header(header::AUTHORIZATION, auth())
        .header("tus-resumable", "1.0.0")
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.1["upload-offset"], "40000");

    let (status, h, _) = c.send(patch(40_000, &data[40_000..])).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let file_id = h["crate-file-id"].to_str().unwrap().to_owned();
    assert_eq!(
        std::fs::read(c.file_rel("private", "payroll/payslips/2026", &file_id)).unwrap(),
        data
    );
}
