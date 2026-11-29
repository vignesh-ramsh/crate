#![allow(clippy::field_reassign_with_default)]

use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use crate_vault::{
    build_router,
    config::{Delivery, LinkMode},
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

fn ctx(mode: LinkMode, delivery: Delivery) -> Ctx {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let mut cfg = Config::default();
    cfg.storage_root = root.clone();
    cfg.public_base_url = "https://files.test".into();
    cfg.api_key_hashes = vec![util::sha256_hex(KEY)];
    cfg.delivery = delivery;
    cfg.link.mode = mode;
    cfg.upload.max_file_size = 1024 * 1024;
    let st = AppState::new(cfg.finish().unwrap()).unwrap();
    Ctx {
        _dir: dir,
        root,
        app: build_router(st),
    }
}

impl Ctx {
    async fn send(&self, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        (
            parts.status,
            parts.headers,
            body.collect().await.unwrap().to_bytes().to_vec(),
        )
    }

    async fn upload(&self, path: &str, private: &str, name: &str, data: &[u8]) -> Value {
        let b = "XBOUNDARYX";
        let mut body = Vec::new();
        for (k, v) in [("path", path), ("private", private)] {
            body.extend(
                format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                    .as_bytes(),
            );
        }
        body.extend(
            format!("--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/pdf\r\n\r\n")
                .as_bytes(),
        );
        body.extend(data);
        body.extend(format!("\r\n--{b}--\r\n").as_bytes());
        let req = Request::post("/v1/files")
            .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={b}"),
            )
            .body(Body::from(body))
            .unwrap();
        let (status, _, body) = self.send(req).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).unwrap()
    }

    async fn link(&self, id: &str, body: &str) -> String {
        let req = Request::post(format!("/v1/files/{id}/links"))
            .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
            .body(Body::from(body.to_owned()))
            .unwrap();
        let (status, _, body) = self.send(req).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let v: Value = serde_json::from_slice(&body).unwrap();
        v["url"]
            .as_str()
            .unwrap()
            .strip_prefix("https://files.test")
            .unwrap()
            .to_owned()
    }
}

fn get(uri: &str, ip: &str, ua: &str) -> Request<Body> {
    Request::get(uri)
        .header("x-real-ip", ip)
        .header(header::USER_AGENT, ua)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn upload_is_sharded_and_link_is_bound_one_time() {
    let c = ctx(LinkMode::Bound, Delivery::XAccel);
    let v = c
        .upload("payroll/payslips/2026", "1", "slip.pdf", b"%PDF-1.7 hello")
        .await;
    let id = v["id"].as_str().unwrap();
    assert_eq!(v["visibility"], "private");
    assert_eq!(v["size"], 14);
    assert_eq!(v["sha256"], util::sha256_hex(b"%PDF-1.7 hello"));
    assert!(v.get("public_url").is_none());

    let rel = format!(
        "private/payroll/payslips/2026/{}/{}/{id}",
        &id[0..2],
        &id[2..4]
    );
    assert_eq!(std::fs::read(c.root.join(&rel)).unwrap(), b"%PDF-1.7 hello");

    let url = c.link(id, "").await;
    // HEAD does not consume.
    let head = Request::head(&url)
        .header("x-real-ip", "9.9.9.9")
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(head).await.0, StatusCode::OK);

    let (status, h, body) = c.send(get(&url, "1.2.3.4", "curl")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(h["x-accel-redirect"], format!("/_vault/{rel}"));
    assert_eq!(h[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(
        h[header::CONTENT_DISPOSITION],
        "attachment; filename=\"slip.pdf\"; filename*=UTF-8''slip.pdf"
    );
    assert_eq!(h[header::CACHE_CONTROL], "private, no-store");

    // Same client may resume; anyone else is refused.
    assert_eq!(c.send(get(&url, "1.2.3.4", "curl")).await.0, StatusCode::OK);
    assert_eq!(
        c.send(get(&url, "5.6.7.8", "curl")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        c.send(get(&url, "1.2.3.4", "firefox")).await.0,
        StatusCode::NOT_FOUND
    );

    // Private files are not reachable via the public route.
    assert_eq!(
        c.send(get(&format!("/p/{id}"), "1.2.3.4", "curl")).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn strict_links_are_single_use_and_expire() {
    let c = ctx(LinkMode::Strict, Delivery::XAccel);
    let v = c.upload("a", "1", "x.bin", b"abc").await;
    let id = v["id"].as_str().unwrap();

    let url = c.link(id, r#"{"disposition":"inline"}"#).await;
    let (status, h, _) = c.send(get(&url, "1.1.1.1", "ua")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(h[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("inline;"));
    assert_eq!(
        c.send(get(&url, "1.1.1.1", "ua")).await.0,
        StatusCode::NOT_FOUND
    );

    let url = c.link(id, r#"{"ttl_secs":1}"#).await;
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(
        c.send(get(&url, "1.1.1.1", "ua")).await.0,
        StatusCode::NOT_FOUND
    );

    // Garbage and unknown tokens look identical.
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
async fn public_files_direct_delivery_supports_range() {
    let c = ctx(LinkMode::Bound, Delivery::Direct);
    let v = c.upload("media/2026", "0", "clip.mp4", b"0123456789").await;
    let id = v["id"].as_str().unwrap();
    assert_eq!(v["visibility"], "public");
    assert_eq!(
        v["public_url"],
        format!("https://files.test/p/{id}/clip.mp4")
    );

    let req = Request::get(format!("/p/{id}/clip.mp4"))
        .header(header::RANGE, "bytes=2-5")
        .body(Body::empty())
        .unwrap();
    let (status, h, body) = c.send(req).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"2345");
    assert_eq!(h[header::CONTENT_RANGE], "bytes 2-5/10");
    assert_eq!(h[header::CACHE_CONTROL], "public, max-age=3600");
}

#[tokio::test]
async fn api_requires_key_and_validates_input() {
    let c = ctx(LinkMode::Bound, Delivery::XAccel);
    let req = Request::get("/v1/files?path=a")
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::UNAUTHORIZED);
    let req = Request::get("/v1/files?path=a")
        .header(header::AUTHORIZATION, "Bearer wrong")
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::UNAUTHORIZED);

    for bad in ["a/b/c/d", "..%2Fetc", ".crate"] {
        let req = Request::get(format!("/v1/files?path={bad}"))
            .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(c.send(req).await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn list_and_delete() {
    let c = ctx(LinkMode::Bound, Delivery::XAccel);
    let a = c.upload("hr/2026", "1", "a.pdf", b"a").await;
    c.upload("hr/2026/jan", "1", "b.pdf", b"b").await;
    let auth = format!("Bearer {KEY}");

    let req = Request::get("/v1/files?path=hr/2026&private=1")
        .header(header::AUTHORIZATION, &auth)
        .body(Body::empty())
        .unwrap();
    let (_, _, body) = c.send(req).await;
    assert_eq!(
        serde_json::from_slice::<Vec<Value>>(&body).unwrap().len(),
        1
    );

    let req = Request::get("/v1/files?path=hr&recursive=true")
        .header(header::AUTHORIZATION, &auth)
        .body(Body::empty())
        .unwrap();
    let (_, _, body) = c.send(req).await;
    assert_eq!(
        serde_json::from_slice::<Vec<Value>>(&body).unwrap().len(),
        2
    );

    let id = a["id"].as_str().unwrap();
    let url = c.link(id, "").await;
    let req = Request::delete(format!("/v1/files/{id}"))
        .header(header::AUTHORIZATION, &auth)
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::NO_CONTENT);
    assert_eq!(
        c.send(get(&url, "1.1.1.1", "ua")).await.0,
        StatusCode::NOT_FOUND,
        "links die with the file"
    );
}

#[tokio::test]
async fn tus_resumable_upload() {
    let c = ctx(LinkMode::Bound, Delivery::XAccel);
    let auth = format!("Bearer {KEY}");
    let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let md = format!(
        "path {},private {},filename {},sha256 {}",
        STANDARD.encode("payroll/payslips/2026"),
        STANDARD.encode("1"),
        STANDARD.encode("big.bin"),
        STANDARD.encode(util::sha256_hex(&data)),
    );

    // Capability discovery is unauthenticated.
    let (status, h, _) = c
        .send(Request::options("/v1/uploads").body(Body::empty()).unwrap())
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(h["tus-version"], "1.0.0");

    let req = Request::post("/v1/uploads")
        .header(header::AUTHORIZATION, &auth)
        .header("tus-resumable", "1.0.0")
        .header("upload-length", data.len())
        .header("upload-metadata", md)
        .body(Body::empty())
        .unwrap();
    let (status, h, _) = c.send(req).await;
    assert_eq!(status, StatusCode::CREATED);
    let loc = h[header::LOCATION]
        .to_str()
        .unwrap()
        .strip_prefix("https://files.test")
        .unwrap()
        .to_owned();

    let patch = |offset: usize, bytes: &[u8]| {
        Request::builder()
            .method(Method::PATCH)
            .uri(&loc)
            .header(header::AUTHORIZATION, &auth)
            .header("tus-resumable", "1.0.0")
            .header(header::CONTENT_TYPE, "application/offset+octet-stream")
            .header("upload-offset", offset)
            .body(Body::from(bytes.to_vec()))
            .unwrap()
    };

    let (status, h, _) = c.send(patch(0, &data[..40_000])).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(h["upload-offset"], "40000");

    // Wrong offset is a conflict.
    assert_eq!(
        c.send(patch(10, &data[10..20])).await.0,
        StatusCode::CONFLICT
    );

    // Resume: ask the server where we are.
    let req = Request::head(&loc)
        .header(header::AUTHORIZATION, &auth)
        .header("tus-resumable", "1.0.0")
        .body(Body::empty())
        .unwrap();
    let (_, h, _) = c.send(req).await;
    assert_eq!(h["upload-offset"], "40000");
    assert_eq!(h["upload-length"], "100000");

    let (status, h, _) = c.send(patch(40_000, &data[40_000..])).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(h["upload-offset"], "100000");
    let file_id = h["crate-file-id"].to_str().unwrap().to_owned();

    let req = Request::get(format!("/v1/files/{file_id}"))
        .header(header::AUTHORIZATION, &auth)
        .body(Body::empty())
        .unwrap();
    let (_, _, body) = c.send(req).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["size"], 100_000);
    assert_eq!(v["name"], "big.bin");
    let rel = format!(
        "private/payroll/payslips/2026/{}/{}/{file_id}",
        &file_id[0..2],
        &file_id[2..4]
    );
    assert_eq!(std::fs::read(c.root.join(rel)).unwrap(), data);

    // Missing protocol header.
    let req = Request::post("/v1/uploads")
        .header(header::AUTHORIZATION, &auth)
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn tus_checksum_mismatch_discards() {
    let c = ctx(LinkMode::Bound, Delivery::XAccel);
    let auth = format!("Bearer {KEY}");
    let md = format!(
        "path {},sha256 {}",
        STANDARD.encode("x"),
        STANDARD.encode("0".repeat(64))
    );
    let req = Request::post("/v1/uploads")
        .header(header::AUTHORIZATION, &auth)
        .header("tus-resumable", "1.0.0")
        .header("upload-length", "3")
        .header("upload-metadata", md)
        .body(Body::empty())
        .unwrap();
    let (_, h, _) = c.send(req).await;
    let loc = h[header::LOCATION]
        .to_str()
        .unwrap()
        .strip_prefix("https://files.test")
        .unwrap()
        .to_owned();
    let req = Request::patch(&loc)
        .header(header::AUTHORIZATION, &auth)
        .header("tus-resumable", "1.0.0")
        .header(header::CONTENT_TYPE, "application/offset+octet-stream")
        .header("upload-offset", "0")
        .body(Body::from("abc"))
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::CONFLICT);
    let req = Request::head(&loc)
        .header(header::AUTHORIZATION, &auth)
        .header("tus-resumable", "1.0.0")
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::NOT_FOUND);
}
