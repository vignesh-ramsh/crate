//! HTTP-level tests of the whole API. They need Redis/Valkey (`CRATE_TEST_REDIS_URL`, default
//! `redis://127.0.0.1:6379/15`); each test uses its own key prefix and is skipped with a message when
//! Redis is unreachable. The video test also needs `ffmpeg`.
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
    gc, util, AppState, Config,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const KEY: &str = "test-key";
const BASE: &str = "https://files.test";
const PDF: &[u8] = b"%PDF-1.7 hello payslip";

struct Ctx {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    st: AppState,
    app: Router,
}

async fn ctx(tweak: impl FnOnce(&mut Config)) -> Option<Ctx> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let mut cfg = Config::default();
    cfg.storage_root = root.clone();
    cfg.public_base_url = BASE.into();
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
    let app = build_router(st.clone()).layer(axum::Extension(ConnectInfo(SocketAddr::from((
        [127, 0, 0, 1],
        40000,
    )))));
    Some(Ctx {
        _dir: dir,
        root,
        st,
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

/// Percent-encodes a whole id so it can sit in one URL path segment.
fn enc(id: &str) -> String {
    util::url_segment(id)
}

fn url_path(url: &str) -> String {
    url.strip_prefix(BASE)
        .expect("url starts with the public base")
        .to_owned()
}

fn token_of(url: &str) -> String {
    url.split("/v1/files/")
        .nth(1)
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned()
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str()
        .unwrap_or_else(|| panic!("no string field {k} in {v}"))
        .to_owned()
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

type Resp = (StatusCode, HeaderMap, Vec<u8>);

impl Ctx {
    async fn send(&self, req: Request<Body>) -> Resp {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        (
            parts.status,
            parts.headers,
            body.collect().await.unwrap().to_bytes().to_vec(),
        )
    }

    /// Authenticated JSON call.
    async fn call(&self, m: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut b = Request::builder()
            .method(m)
            .uri(uri)
            .header(header::AUTHORIZATION, auth())
            .header("x-real-ip", "10.0.0.1");
        let body = match body {
            Some(v) => {
                b = b.header(header::CONTENT_TYPE, "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let (st, _, raw) = self.send(b.body(body).unwrap()).await;
        (st, serde_json::from_slice(&raw).unwrap_or(Value::Null))
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        self.call(Method::GET, uri, None).await
    }

    /// Unauthenticated GET, as a given client.
    async fn anon(&self, uri: &str, ip: &str, ua: &str) -> Resp {
        self.send(
            Request::get(uri)
                .header("x-real-ip", ip)
                .header(header::USER_AGENT, ua)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn upload(
        &self,
        path: &str,
        private: &str,
        id: Option<&str>,
        name: &str,
        ct: &str,
        data: &[u8],
    ) -> (StatusCode, Value) {
        let b = "XBOUNDARYX";
        let mut body = Vec::new();
        let mut fields = vec![("path", path), ("private", private)];
        if let Some(id) = id {
            fields.push(("id", id));
        }
        for (k, v) in fields {
            body.extend(
                format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                    .as_bytes(),
            );
        }
        body.extend(
            format!("--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: {ct}\r\n\r\n").as_bytes(),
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
        let (st, _, raw) = self.send(req).await;
        (st, serde_json::from_slice(&raw).unwrap_or(Value::Null))
    }

    async fn ok_upload(
        &self,
        path: &str,
        private: &str,
        id: Option<&str>,
        name: &str,
        ct: &str,
        data: &[u8],
    ) -> Value {
        let (st, v) = self.upload(path, private, id, name, ct, data).await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
        v
    }

    /// `POST /v1/files/link/{id}`
    async fn link(&self, ident: &str, body: Value) -> (StatusCode, Value) {
        self.call(
            Method::POST,
            &format!("/v1/files/link/{}", enc(ident)),
            Some(body),
        )
        .await
    }

    async fn ok_link(&self, ident: &str, body: Value) -> Value {
        let (st, v) = self.link(ident, body).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        v
    }

    fn file_path(&self, vis: &str, path: &str, id: &str) -> std::path::PathBuf {
        self.root.join(format!("{vis}/{path}/{}/{id}", &id[0..2]))
    }

    /// tus request helper
    fn tus(&self, m: Method, uri: &str) -> axum::http::request::Builder {
        Request::builder()
            .method(m)
            .uri(uri)
            .header(header::AUTHORIZATION, auth())
            .header("tus-resumable", "1.0.0")
    }
}

fn sv(a: &[&str]) -> Vec<String> {
    a.iter().map(|x| x.to_string()).collect()
}

fn not_found() -> Value {
    json!({"error": "not found"})
}

// ---------------------------------------------------------------------------------------------
// uploading, info, and the id rules

#[tokio::test]
async fn upload_info_and_id_rules() {
    let c = ctx!(|_| {});

    // no id: generated file id, foreign_id null, same response shape
    let a = c
        .ok_upload(
            "payroll/payslips/2026",
            "1",
            None,
            "slip.pdf",
            "application/pdf",
            PDF,
        )
        .await;
    let fid = s(&a, "file_id");
    assert!(a["foreign_id"].is_null());
    assert_eq!(
        (
            s(&a, "status"),
            s(&a, "visibility"),
            s(&a, "kind"),
            s(&a, "thumbnail")
        ),
        (
            "active".into(),
            "private".into(),
            "other".into(),
            "none".into()
        )
    );
    assert!(a.get("id").is_none(), "the old `id` field is gone");
    assert!(a["public_url"].is_null() && a["original_url"].is_null());
    assert_eq!(
        std::fs::read(c.file_path("private", "payroll/payslips/2026", &fid)).unwrap(),
        PDF
    );

    // a Frappe-style id with slashes is kept as the foreign id; the file id is generated
    let fr = "/private/files/vp.jpeg";
    let b = c
        .ok_upload("hr", "1", Some(fr), "vp.jpeg", "image/jpeg", PDF)
        .await;
    assert_eq!(s(&b, "foreign_id"), fr);
    assert_ne!(s(&b, "file_id"), fr);
    let keys = |v: &Value| {
        v.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(
        keys(&a),
        keys(&b),
        "same response shape with and without an id"
    );

    // ...and works as the single argument everywhere, encoded or raw, or by file id
    for uri in [
        format!("/v1/files/info/{}", enc(fr)),
        format!("/v1/files/info/{fr}"), // raw: ".../info//private/files/vp.jpeg"
        format!("/v1/files/info/{}", s(&b, "file_id")),
        format!("/v1/files/info/{}", s(&b, "file_id").to_uppercase()),
    ] {
        let (st, v) = c.get(&uri).await;
        assert_eq!(
            (st, s(&v, "file_id")),
            (StatusCode::OK, s(&b, "file_id")),
            "{uri}"
        );
    }
    assert_eq!(
        c.get("/v1/files/info/private/files/vp.jpeg").await.0,
        StatusCode::NOT_FOUND,
        "a leading slash is part of the id"
    );
    let (st, _, _) = c
        .anon(&format!("/v1/files/info/{}", enc(fr)), "1.1.1.1", "x")
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "info needs the API key");

    // a UUIDv4 becomes the file id itself (not the foreign id)
    let u = c
        .ok_upload(
            "hr",
            "1",
            Some("F74D3A8C-9E0B-4F6A-8D2C-1E5B7A9F0C3D"),
            "u.pdf",
            "application/pdf",
            PDF,
        )
        .await;
    assert_eq!(s(&u, "file_id"), "f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d");
    assert!(u["foreign_id"].is_null());
    assert!(c
        .file_path("private", "hr", "f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d")
        .exists());

    // duplicates are always 409
    assert_eq!(
        c.upload("hr", "1", Some(fr), "x.pdf", "application/pdf", PDF)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        c.upload(
            "other",
            "0",
            Some("f74d3a8c-9e0b-4f6a-8d2c-1e5b7a9f0c3d"),
            "x.pdf",
            "application/pdf",
            PDF
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    // ids that must not be refused: not UUID-shaped, md5-like, token-like, URL-like, Unicode, spaces
    for id in [
        "d41d8cd98f00b204e9800998ecf8427e",
        &"a".repeat(43),
        "https://example.com/a.png",
        "अब पत्र (1).pdf",
        "informal/x",
    ] {
        let v = c
            .ok_upload(
                "misc",
                "1",
                Some(id),
                "x.bin",
                "application/octet-stream",
                b"x",
            )
            .await;
        assert_eq!(s(&v, "foreign_id"), id);
        assert_eq!(
            c.get(&format!("/v1/files/info/{}", enc(id))).await.0,
            StatusCode::OK,
            "{id}"
        );
    }
    // ids that cannot work as URLs get refused with a reason
    for id in [
        "info",
        "list/x",
        "/status/1",
        "upload",
        "revoke/abc",
        "a\u{1}b",
        " padded",
    ] {
        assert_eq!(
            c.upload(
                "misc",
                "1",
                Some(id),
                "x.bin",
                "application/octet-stream",
                b"x"
            )
            .await
            .0,
            StatusCode::BAD_REQUEST,
            "{id:?}"
        );
    }
    assert_eq!(
        c.upload("a/b/c/d", "1", None, "x", "text/plain", b"x")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        c.get("/v1/files/info/0000000000000000000000000000000f")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

// ---------------------------------------------------------------------------------------------
// serving: one endpoint for temporary links and public files

#[tokio::test]
async fn public_files_are_served_by_id_and_private_ones_never() {
    let c = ctx!(|_| {});
    let pubimg = c
        .ok_upload(
            "site/assets",
            "0",
            Some("brand/logo.png"),
            "logo.png",
            "image/png",
            &png(800, 600),
        )
        .await;
    let pid = s(&pubimg, "file_id");
    assert_eq!(
        s(&pubimg, "public_url"),
        format!("{BASE}/v1/files/{pid}/logo.png"),
        "public URL uses the file id, never the caller's id"
    );
    assert_eq!(
        s(&pubimg, "original_url"),
        format!("{BASE}/v1/files/{pid}/logo.png?original=true")
    );

    let thumb_rel =
        |size: &str| format!("/_vault/public/site/assets/{}/{pid}.{size}.jpg", &pid[0..2]);
    // by file id, by name suffix, and by the caller's own id (raw and encoded): thumbnail by default
    for uri in [
        format!("/v1/files/{pid}"),
        format!("/v1/files/{pid}/logo.png"),
        format!("/v1/files/{}", enc("brand/logo.png")),
        "/v1/files/brand/logo.png".to_string(),
    ] {
        let (st, h, body) = c.anon(&uri, "1.1.1.1", "ua").await;
        assert_eq!(st, StatusCode::OK, "{uri}");
        assert!(body.is_empty());
        assert_eq!(h["x-accel-redirect"], thumb_rel("md"), "{uri}");
        assert_eq!(h[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(h[header::CACHE_CONTROL], "public, max-age=3600");
        assert!(h[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("inline; filename=\"logo_md.jpg\""));
    }
    let thumb = image::open(
        c.root
            .join(format!("public/site/assets/{}/{pid}.md.jpg", &pid[0..2])),
    )
    .unwrap();
    assert_eq!((thumb.width(), thumb.height()), (480, 360));

    // sizes, original, forced download
    let (_, h, _) = c
        .anon(&format!("/v1/files/{pid}?size=sm"), "1.1.1.1", "ua")
        .await;
    assert_eq!(h["x-accel-redirect"], thumb_rel("sm"));
    let (_, h, _) = c
        .anon(&format!("/v1/files/{pid}?original=true"), "1.1.1.1", "ua")
        .await;
    assert_eq!(
        h["x-accel-redirect"],
        format!("/_vault/public/site/assets/{}/{pid}", &pid[0..2])
    );
    assert_eq!(h[header::CONTENT_TYPE], "image/png");
    assert!(
        h[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("inline;"),
        "images show in the browser by default"
    );
    let (_, h, _) = c
        .anon(
            &format!("/v1/files/{pid}?original=1&dwn=1"),
            "1.1.1.1",
            "ua",
        )
        .await;
    assert!(h[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("attachment;"));
    assert_eq!(
        c.anon(&format!("/v1/files/{pid}?size=huge"), "1.1.1.1", "ua")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    // private files: no way in by id, with or without the key, by file id or the caller's own id
    let priv_ = c
        .ok_upload(
            "hr",
            "1",
            Some("/private/files/secret.pdf"),
            "secret.pdf",
            "application/pdf",
            PDF,
        )
        .await;
    let missing = c
        .anon(
            &format!("/v1/files/{}", "0".repeat(31) + "f"),
            "1.1.1.1",
            "ua",
        )
        .await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    for uri in [
        format!("/v1/files/{}", s(&priv_, "file_id")),
        format!("/v1/files/{}", enc("/private/files/secret.pdf")),
        "/v1/files//private/files/secret.pdf".to_string(),
    ] {
        let (st, _, body) = c.anon(&uri, "1.1.1.1", "ua").await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(
            body, missing.2,
            "same generic body as a file that does not exist"
        );
        let with_key = c
            .send(
                Request::get(&uri)
                    .header(header::AUTHORIZATION, auth())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(
            with_key.0,
            StatusCode::NOT_FOUND,
            "even with the API key: {uri}"
        );
    }

    // HTML is never displayed in the browser, even from a public URL
    let html = c
        .ok_upload(
            "site",
            "0",
            None,
            "page.html",
            "text/html",
            b"<script>alert(1)</script>",
        )
        .await;
    let (_, h, _) = c
        .anon(
            &format!("/v1/files/{}", s(&html, "file_id")),
            "1.1.1.1",
            "ua",
        )
        .await;
    assert!(h[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("attachment;"));
    assert_eq!(
        h[header::CONTENT_SECURITY_POLICY],
        "default-src 'none'; sandbox"
    );
}

// ---------------------------------------------------------------------------------------------
// temporary links

#[tokio::test]
async fn temporary_links_bound_one_time_and_revoke() {
    let c = ctx!(|_| {});
    let f = c
        .ok_upload(
            "payroll/payslips/2026",
            "1",
            Some("INV-1042"),
            "slip.pdf",
            "application/pdf",
            PDF,
        )
        .await;
    let fid = s(&f, "file_id");
    let rel = format!("private/payroll/payslips/2026/{}/{fid}", &fid[0..2]);

    // the caller's own id and the file id are interchangeable
    let l = c.ok_link("INV-1042", json!({"ttl_secs": 120})).await;
    assert_eq!(
        (
            l["permanent"].as_bool(),
            l["one_time"].as_bool(),
            s(&l, "variant")
        ),
        (Some(false), Some(true), "original".into())
    );
    assert_eq!(
        (s(&l, "file_id"), s(&l, "foreign_id")),
        (fid.clone(), "INV-1042".into())
    );
    assert!(l["size"].is_null() && l["ttl_secs"] == 120);
    let url = url_path(&s(&l, "url"));
    assert!(url.starts_with("/v1/files/") && url.ends_with("/slip.pdf"));

    let head = Request::head(&url)
        .header("x-real-ip", "9.9.9.9")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        c.send(head).await.0,
        StatusCode::OK,
        "HEAD does not consume"
    );
    let (st, h, body) = c.anon(&url, "1.2.3.4", "curl").await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(h["x-accel-redirect"], format!("/_vault/{rel}"));
    assert_eq!(h[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(h[header::CACHE_CONTROL], "private, no-store");
    assert!(
        h[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("inline;"),
        "PDF is safe to show; dwn forces a download"
    );
    let (_, h, _) = c.anon(&format!("{url}?dwn=true"), "1.2.3.4", "curl").await;
    assert!(h[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("attachment;"));

    assert_eq!(
        c.anon(&url, "1.2.3.4", "curl").await.0,
        StatusCode::OK,
        "the first client may resume"
    );
    assert_eq!(
        c.anon(&url, "5.6.7.8", "curl").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        c.anon(&url, "1.2.3.4", "firefox").await.0,
        StatusCode::NOT_FOUND
    );

    // revoke by token, by URL (encoded, and raw), and unknown
    let token = token_of(&s(&l, "url"));
    let l2 = c.ok_link(&fid, json!({"one_time": false})).await;
    let (t2, u2) = (token_of(&s(&l2, "url")), s(&l2, "url"));
    assert_eq!(
        c.anon(&url_path(&u2), "1.1.1.1", "ua").await.0,
        StatusCode::OK
    );
    assert_eq!(
        c.call(
            Method::DELETE,
            &format!("/v1/files/revoke/{}", enc(&u2)),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT,
        "revoke by encoded URL"
    );
    assert_eq!(
        c.anon(&url_path(&u2), "1.1.1.1", "ua").await.0,
        StatusCode::NOT_FOUND
    );
    let l3 = c.ok_link(&fid, json!({"one_time": false})).await;
    assert_eq!(
        c.call(
            Method::DELETE,
            &format!("/v1/files/revoke/{}", s(&l3, "url")),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT,
        "revoke by raw URL"
    );
    let l4 = c.ok_link(&fid, json!({"one_time": false})).await;
    assert_eq!(
        c.call(
            Method::DELETE,
            &format!("/v1/files/revoke/{}", token_of(&s(&l4, "url"))),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT,
        "revoke by token"
    );
    assert_eq!(
        c.call(Method::DELETE, &format!("/v1/files/revoke/{t2}"), None)
            .await
            .0,
        StatusCode::NOT_FOUND,
        "already revoked"
    );
    assert_eq!(
        c.call(Method::DELETE, &format!("/v1/files/revoke/{token}x"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // GET is not a revoke: anonymous callers learn nothing (401), with the key it is a plain 405
    assert_eq!(
        c.anon(&format!("/v1/files/revoke/{t2}"), "1.1.1.1", "ua")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        c.get(&format!("/v1/files/revoke/{t2}")).await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );

    // a token-shaped URL path that is not a token is just a missing file
    assert_eq!(
        c.anon(
            &format!("/v1/files/{}", util::random_token()),
            "1.1.1.1",
            "ua"
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn link_options_and_one_time_configuration() {
    // strict mode: single request
    let c = ctx!(|cfg| cfg.link.one_time_mode = OneTimeMode::Strict);
    let f = c
        .ok_upload("a", "1", None, "x.bin", "application/octet-stream", b"abc")
        .await;
    let id = s(&f, "file_id");
    let url = url_path(&s(&c.ok_link(&id, json!({})).await, "url"));
    assert_eq!(c.anon(&url, "1.1.1.1", "ua").await.0, StatusCode::OK);
    assert_eq!(
        c.anon(&url, "1.1.1.1", "ua").await.0,
        StatusCode::NOT_FOUND,
        "strict: single use"
    );
    let reusable = c.ok_link(&id, json!({"one_time": false})).await;
    assert_eq!(reusable["one_time"], false);
    for ip in ["1.1.1.1", "2.2.2.2"] {
        assert_eq!(
            c.anon(&url_path(&s(&reusable, "url")), ip, "ua").await.0,
            StatusCode::OK
        );
    }
    let short = url_path(&s(
        &c.ok_link(&id, json!({"ttl_secs": 1, "one_time": false}))
            .await,
        "url",
    ));
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(
        c.anon(&short, "1.1.1.1", "ua").await.0,
        StatusCode::NOT_FOUND,
        "Redis TTL expired"
    );

    // server default reusable, overrides disabled
    let c = ctx!(|cfg| {
        cfg.link.one_time = false;
        cfg.link.allow_override = false;
    });
    let id = s(
        &c.ok_upload("a", "1", None, "x.bin", "application/octet-stream", b"abc")
            .await,
        "file_id",
    );
    assert_eq!(c.ok_link(&id, json!({})).await["one_time"], false);
    assert_eq!(
        c.link(&id, json!({"one_time": true})).await.0,
        StatusCode::BAD_REQUEST
    );

    // validation
    assert_eq!(
        c.link(&id, json!({"ttl_secs": 999999})).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        c.link(&id, json!({"ttl_secs": 0})).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        c.link(&id, json!({"nope": 1})).await.0,
        StatusCode::BAD_REQUEST,
        "unknown fields are refused"
    );
    assert_eq!(
        c.link(&id, json!({"original": true, "size": "sm"})).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        c.link(&id, json!({"size": "sm"})).await.0,
        StatusCode::BAD_REQUEST,
        "no thumbnails for this file"
    );
    assert_eq!(
        c.link("unknown-id", json!({})).await.0,
        StatusCode::NOT_FOUND
    );
    let big = json!({"ttl_secs": 60, "x": "a".repeat(20_000)});
    assert_eq!(
        c.link(&id, big).await.0,
        StatusCode::PAYLOAD_TOO_LARGE,
        "JSON bodies are small"
    );
}

#[tokio::test]
async fn thumbnails_by_default_original_on_request() {
    let c = ctx!(|_| {});
    // the client lies about the type; the bytes win
    let f = c
        .ok_upload(
            "photos/2026",
            "1",
            Some("/files/beach.png"),
            "beach.png",
            "text/html",
            &png(800, 600),
        )
        .await;
    let id = s(&f, "file_id");
    assert_eq!(
        (s(&f, "kind"), s(&f, "content_type"), s(&f, "thumbnail")),
        ("image".into(), "image/png".into(), "pending".into())
    );

    let l = c.ok_link(&id, json!({})).await;
    assert_eq!(
        (s(&l, "variant"), s(&l, "size")),
        ("thumbnail".into(), "md".into())
    );
    let url = url_path(&s(&l, "url"));
    let (st, h, _) = c.anon(&url, "1.1.1.1", "ua").await;
    assert_eq!(st, StatusCode::OK);
    let thumb_rel = format!("private/photos/2026/{}/{id}.md.jpg", &id[0..2]);
    assert_eq!(h["x-accel-redirect"], format!("/_vault/{thumb_rel}"));
    assert_eq!(h[header::CONTENT_TYPE], "image/jpeg");
    assert!(h[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("inline; filename=\"beach_md.jpg\""));
    let t = image::open(c.root.join(&thumb_rel)).unwrap();
    assert_eq!((t.width(), t.height()), (480, 360));
    assert_eq!(
        s(&c.get(&format!("/v1/files/info/{id}")).await.1, "thumbnail"),
        "ready"
    );

    // `original=true` on a temporary link is ignored: the rendition was fixed when it was created
    let (_, h, _) = c
        .anon(&format!("{url}?original=true&size=lg"), "1.1.1.1", "ua")
        .await;
    assert_eq!(
        h["x-accel-redirect"],
        format!("/_vault/{thumb_rel}"),
        "a thumbnail link can not be upgraded"
    );

    // the original has to be asked for when the link is made
    let lo = c
        .ok_link(
            "/files/beach.png",
            json!({"original": true, "one_time": false}),
        )
        .await;
    assert_eq!(
        (s(&lo, "variant"), lo["size"].is_null()),
        ("original".into(), true)
    );
    let (_, h, _) = c.anon(&url_path(&s(&lo, "url")), "1.1.1.1", "ua").await;
    assert_eq!(
        h["x-accel-redirect"],
        format!("/_vault/private/photos/2026/{}/{id}", &id[0..2])
    );
    assert_eq!(h[header::CONTENT_TYPE], "image/png");

    let sm = c.ok_link(&id, json!({"size": "sm"})).await;
    assert_eq!(sm["size"], "sm");
    assert_eq!(
        c.link(&id, json!({"size": "huge"})).await.0,
        StatusCode::BAD_REQUEST
    );

    // regenerate: drops and renders again; a file without thumbnails is refused
    let (st, v) = c
        .call(
            Method::POST,
            &format!("/v1/files/thumbnails/{}", enc("/files/beach.png")),
            None,
        )
        .await;
    assert_eq!((st, s(&v, "thumbnail")), (StatusCode::OK, "ready".into()));
    assert!(
        !c.root
            .join(format!("private/photos/2026/{}/{id}.sm.jpg", &id[0..2]))
            .exists(),
        "other sizes were dropped"
    );
    let pdf = s(
        &c.ok_upload("x", "1", None, "a.pdf", "application/pdf", PDF)
            .await,
        "file_id",
    );
    assert_eq!(
        c.call(Method::POST, &format!("/v1/files/thumbnails/{pdf}"), None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    // corrupt image: link creation says so (and does not burn anything), the original still works
    let mut bad = b"\x89PNG\r\n\x1a\n".to_vec();
    bad.extend([0u8; 200]);
    let bid = s(
        &c.ok_upload("x", "1", None, "broken.png", "image/png", &bad)
            .await,
        "file_id",
    );
    assert_eq!(c.link(&bid, json!({})).await.0, StatusCode::CONFLICT);
    assert_eq!(
        c.ok_link(&bid, json!({"original": true})).await["variant"],
        "original"
    );

    // HTML asked for inline is still a download
    let h = s(
        &c.ok_upload(
            "x",
            "1",
            None,
            "evil.html",
            "text/html",
            b"<script>alert(1)</script>",
        )
        .await,
        "file_id",
    );
    let url = url_path(&s(
        &c.ok_link(&h, json!({"disposition": "inline"})).await,
        "url",
    ));
    let (_, hd, _) = c.anon(&url, "1.1.1.1", "ua").await;
    assert!(hd[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("attachment;"));
}

#[tokio::test]
async fn public_files_get_a_permanent_url_unless_a_ttl_or_one_time_is_asked_for() {
    let c = ctx!(|_| {});
    let f = c
        .ok_upload(
            "site",
            "0",
            Some("logo-1"),
            "logo.png",
            "image/png",
            &png(300, 100),
        )
        .await;
    let id = s(&f, "file_id");

    let p = c.ok_link("logo-1", json!({})).await;
    assert_eq!(
        (
            p["permanent"].as_bool(),
            p["one_time"].as_bool(),
            s(&p, "variant")
        ),
        (Some(true), Some(false), "thumbnail".into())
    );
    assert!(p["expires_at"].is_null() && p["ttl_secs"].is_null());
    assert_eq!(s(&p, "url"), format!("{BASE}/v1/files/{id}/logo.png"));
    assert_eq!(
        c.anon(&url_path(&s(&p, "url")), "1.1.1.1", "ua").await.0,
        StatusCode::OK
    );
    assert_eq!(
        s(&c.ok_link(&id, json!({"original": true})).await, "url"),
        format!("{BASE}/v1/files/{id}/logo.png?original=true")
    );
    assert_eq!(
        s(
            &c.ok_link(&id, json!({"size": "sm", "disposition": "attachment"}))
                .await,
            "url"
        ),
        format!("{BASE}/v1/files/{id}/logo.png?size=sm&dwn=true")
    );

    // asking for a TTL or for one-time behaviour (either key, any value) gives a temporary link
    for body in [
        json!({"ttl_secs": 60}),
        json!({"one_time": true}),
        json!({"one_time": false}),
    ] {
        let t = c.ok_link(&id, body.clone()).await;
        assert_eq!(t["permanent"], false, "{body}");
        assert!(
            !s(&t, "url").contains(&id),
            "temporary links hold a token, not the id"
        );
        assert!(t["expires_at"].is_u64());
    }
    // a permanent URL cannot be revoked, only the file deleted
    let (st, v) = c
        .call(
            Method::DELETE,
            &format!("/v1/files/revoke/{}", enc(&s(&p, "url"))),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
}

#[tokio::test]
async fn status_needs_the_key_and_never_uses_a_link_up() {
    let c = ctx!(|_| {});
    let f = c
        .ok_upload("a", "1", Some("doc-7"), "x.pdf", "application/pdf", PDF)
        .await;
    let l = c.ok_link("doc-7", json!({"ttl_secs": 300})).await;
    let (url, token) = (s(&l, "url"), token_of(&s(&l, "url")));

    // no key -> 401, whatever the link
    for x in [token.clone(), enc(&url), "nonsense".to_string()] {
        let (st, h, _) = c
            .anon(&format!("/v1/files/status/{x}"), "1.1.1.1", "ua")
            .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(h["www-authenticate"], "Bearer");
    }
    // with the key: token, encoded URL, raw URL
    for x in [token.clone(), enc(&url), url.clone()] {
        let (st, v) = c.get(&format!("/v1/files/status/{x}")).await;
        assert_eq!(st, StatusCode::OK, "{x}: {v}");
        assert_eq!(
            (
                v["valid"].as_bool(),
                v["permanent"].as_bool(),
                v["one_time"].as_bool(),
                v["claimed"].as_bool()
            ),
            (Some(true), Some(false), Some(true), Some(false))
        );
        assert_eq!(
            (s(&v, "variant"), s(&v, "file_id"), s(&v, "foreign_id")),
            ("original".into(), s(&f, "file_id"), "doc-7".into())
        );
        assert!(v["expires_in_secs"].as_u64().unwrap() <= 300);
    }
    // the status calls did not use the link up, and opening it marks it as claimed
    assert_eq!(
        c.anon(&url_path(&url), "1.1.1.1", "ua").await.0,
        StatusCode::OK
    );
    assert_eq!(
        c.get(&format!("/v1/files/status/{token}")).await.1["claimed"],
        true
    );
    assert_eq!(
        c.anon(&url_path(&url), "1.1.1.1", "ua").await.0,
        StatusCode::OK,
        "same client still fine"
    );

    assert_eq!(
        c.get("/v1/files/status/nonsense").await,
        (StatusCode::NOT_FOUND, not_found())
    );
    assert_eq!(
        c.get(&format!("/v1/files/status/{}", util::random_token()))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // a public file reports its permanent URL; a private id is not a link
    let pubf = s(
        &c.ok_upload("a", "0", None, "p.bin", "application/octet-stream", b"x")
            .await,
        "file_id",
    );
    let (st, v) = c.get(&format!("/v1/files/status/{pubf}")).await;
    assert_eq!(
        (st, v["permanent"].as_bool(), v["expires_at"].is_null()),
        (StatusCode::OK, Some(true), true)
    );
    assert_eq!(
        c.get(&format!("/v1/files/status/{}", s(&f, "file_id")))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // revoked and deleted-file links are gone
    c.call(Method::DELETE, &format!("/v1/files/revoke/{token}"), None)
        .await;
    assert_eq!(
        c.get(&format!("/v1/files/status/{token}")).await.0,
        StatusCode::NOT_FOUND
    );
}

// ---------------------------------------------------------------------------------------------
// deleting, and the purge job

#[tokio::test]
async fn soft_delete_hides_everything_and_the_purge_job_removes_it_later() {
    let c = ctx!(|cfg| cfg.purge.retention_days = 7);
    let img = c
        .ok_upload(
            "hr/docs",
            "0",
            Some("/files/a.png"),
            "a.png",
            "image/png",
            &png(100, 100),
        )
        .await;
    let id = s(&img, "file_id");
    let tok = s(
        &c.ok_link(&id, json!({"ttl_secs": 600, "one_time": false}))
            .await,
        "url",
    );
    c.anon(&url_path(&tok), "1.1.1.1", "ua").await; // renders the thumbnail
    let orig = c.file_path("public", "hr/docs", &id);
    let thumb = c
        .root
        .join(format!("public/hr/docs/{}/{id}.md.jpg", &id[0..2]));
    assert!(orig.exists() && thumb.exists());
    assert_eq!(
        c.anon(&format!("/v1/files/{id}"), "1.1.1.1", "ua").await.0,
        StatusCode::OK
    );

    // soft delete by the caller's own id
    assert_eq!(
        c.call(
            Method::DELETE,
            &format!("/v1/files/{}", enc("/files/a.png")),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let (st, _, body) = c.anon(&format!("/v1/files/{id}"), "1.1.1.1", "ua").await;
    assert_eq!(
        (st, serde_json::from_slice::<Value>(&body).unwrap()),
        (StatusCode::NOT_FOUND, not_found()),
        "public URL"
    );
    assert_eq!(
        c.anon(&url_path(&tok), "1.1.1.1", "ua").await.0,
        StatusCode::NOT_FOUND,
        "temporary links"
    );
    assert_eq!(
        c.anon(
            &format!("/v1/files/{}", enc("/files/a.png")),
            "1.1.1.1",
            "ua"
        )
        .await
        .0,
        StatusCode::NOT_FOUND,
        "by the caller's id"
    );
    for uri in [
        format!("/v1/files/info/{id}"),
        format!("/v1/files/info/{}", enc("/files/a.png")),
    ] {
        assert_eq!(c.get(&uri).await.0, StatusCode::NOT_FOUND, "{uri}");
    }
    assert_eq!(c.link(&id, json!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        c.call(Method::POST, &format!("/v1/files/thumbnails/{id}"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert!(
        c.get("/v1/files/list?path=hr").await.1["folders"]
            .as_array()
            .unwrap()
            .is_empty(),
        "folder disappears"
    );
    assert_eq!(
        c.call(Method::DELETE, &format!("/v1/files/{id}"), None)
            .await
            .0,
        StatusCode::NOT_FOUND,
        "deleting twice"
    );

    // ...but nothing is gone: the bytes and the row are kept
    assert!(orig.exists() && thumb.exists());
    let row = c.st.store.get_file(&id).unwrap().unwrap();
    assert_eq!(row.status, crate_vault::store::FileStatus::Deleted);
    assert!(row.deleted_at.is_some());

    // the caller's own id is free again at once; the file id stays reserved while the bytes exist
    let again = c
        .ok_upload(
            "hr/docs",
            "0",
            Some("/files/a.png"),
            "a2.png",
            "image/png",
            &png(50, 50),
        )
        .await;
    assert_ne!(s(&again, "file_id"), id);
    assert_eq!(
        c.upload(
            "x",
            "0",
            Some(&id),
            "x.bin",
            "application/octet-stream",
            b"x"
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    // the purge job respects the retention
    gc::run_once(&c.st).await;
    assert!(
        orig.exists() && c.st.store.get_file(&id).unwrap().is_some(),
        "still within the 7 days"
    );
    let eight_days = util::now_secs() + 8 * 86_400;
    gc::purge(&c.st, eight_days).await;
    assert!(
        !orig.exists() && !thumb.exists(),
        "bytes and thumbnails removed"
    );
    assert!(c.st.store.get_file(&id).unwrap().is_none(), "row removed");
    assert!(
        c.st.store
            .get_active(&s(&again, "file_id"))
            .unwrap()
            .is_some(),
        "active files are never purged"
    );
    assert_eq!(
        c.upload(
            "x",
            "0",
            Some(&id),
            "x.bin",
            "application/octet-stream",
            b"x"
        )
        .await
        .0,
        StatusCode::CREATED,
        "file id reusable after the purge"
    );
}

#[tokio::test]
async fn purge_can_be_switched_off_or_immediate() {
    let c = ctx!(|cfg| cfg.purge.enabled = false);
    let id = s(
        &c.ok_upload("a", "1", None, "x.bin", "application/octet-stream", b"x")
            .await,
        "file_id",
    );
    c.call(Method::DELETE, &format!("/v1/files/{id}"), None)
        .await;
    gc::purge(&c.st, util::now_secs() + 3650 * 86_400).await;
    assert!(
        c.file_path("private", "a", &id).exists(),
        "purge disabled: kept forever"
    );

    let c = ctx!(|cfg| cfg.purge.retention_days = 0);
    let id = s(
        &c.ok_upload("a", "1", None, "x.bin", "application/octet-stream", b"x")
            .await,
        "file_id",
    );
    c.call(Method::DELETE, &format!("/v1/files/{id}"), None)
        .await;
    gc::purge(&c.st, util::now_secs() + 1).await;
    assert!(
        !c.file_path("private", "a", &id).exists(),
        "retention 0: gone at the next run"
    );
}

// ---------------------------------------------------------------------------------------------
// browsing

#[tokio::test]
async fn browsing_lists_folders_then_files() {
    let c = ctx!(|_| {});
    c.ok_upload(
        "payroll/payslips",
        "1",
        None,
        "jan.pdf",
        "application/pdf",
        PDF,
    )
    .await;
    c.ok_upload(
        "payroll/payslips/2026",
        "1",
        None,
        "feb.pdf",
        "application/pdf",
        PDF,
    )
    .await;
    c.ok_upload(
        "payroll/employee-pics",
        "0",
        Some("/files/vp.png"),
        "vp.png",
        "image/png",
        &png(200, 200),
    )
    .await;
    c.ok_upload("payroll", "1", None, "readme.txt", "text/plain", b"hi")
        .await;
    c.ok_upload("payroll", "0", None, "A.txt", "text/plain", b"hi")
        .await;
    c.ok_upload("other", "1", None, "x.txt", "text/plain", b"x")
        .await;
    let names = |v: &Value, k: &str| {
        v[k].as_array()
            .unwrap()
            .iter()
            .map(|e| s(e, "name"))
            .collect::<Vec<_>>()
    };

    let (st, root) = c.get("/v1/files/list").await;
    assert_eq!(
        (
            st,
            names(&root, "folders"),
            root["files"].as_array().unwrap().len()
        ),
        (StatusCode::OK, sv(&["other", "payroll"]), 0)
    );
    assert_eq!(
        c.get("/v1/files/list?path=/").await.1,
        root,
        "'/' is the top level too"
    );

    // /payroll and payroll are the same folder
    let (_, a) = c.get("/v1/files/list?path=payroll").await;
    let (_, b) = c
        .get(&format!("/v1/files/list?path={}", enc("/payroll")))
        .await;
    assert_eq!(a, b);
    assert_eq!(s(&a, "path"), "payroll");
    assert_eq!(names(&a, "folders"), ["employee-pics", "payslips"]);
    assert_eq!(a["folders"][0]["path"], "payroll/employee-pics");
    assert_eq!(
        names(&a, "files"),
        ["A.txt", "readme.txt"],
        "sorted by name"
    );
    assert!(a["next_cursor"].is_null());
    assert_eq!(
        (
            s(&a["files"][0], "visibility"),
            s(&a["files"][1], "visibility")
        ),
        ("public".into(), "private".into()),
        "both trees, merged"
    );
    assert!(a["files"][0]["foreign_id"].is_null() && a["files"][0].get("thumbnail_url").is_none());

    // one tree only
    let (_, p) = c.get("/v1/files/list?path=payroll&private=0").await;
    assert_eq!(
        (names(&p, "folders"), names(&p, "files")),
        (sv(&["employee-pics"]), sv(&["A.txt"]))
    );
    let (_, q) = c.get("/v1/files/list?path=payroll&private=1").await;
    assert_eq!(
        (names(&q, "folders"), names(&q, "files")),
        (sv(&["payslips"]), sv(&["readme.txt"]))
    );

    // paging: folders, then files, no repeats
    let mut seen = Vec::new();
    let mut cursor = String::new();
    for _ in 0..10 {
        let (st, page) = c
            .get(&format!(
                "/v1/files/list?path=payroll&limit=1&cursor={}",
                enc(&cursor)
            ))
            .await;
        assert_eq!(st, StatusCode::OK);
        seen.extend(
            names(&page, "folders")
                .into_iter()
                .map(|n| format!("d:{n}")),
        );
        seen.extend(names(&page, "files").into_iter().map(|n| format!("f:{n}")));
        match page["next_cursor"].as_str() {
            Some(cur) => cursor = cur.to_owned(),
            None => break,
        }
    }
    assert_eq!(
        seen,
        ["d:employee-pics", "d:payslips", "f:A.txt", "f:readme.txt"]
    );
    assert_eq!(
        c.get("/v1/files/list?path=payroll&cursor=!!!").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        c.get("/v1/files/list?path=../etc").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        c.get("/v1/files/list?path=a/b/c/d").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        c.get("/v1/files/list?path=nothing-here").await.1["files"],
        json!([])
    );

    // thumbnails for a UI: only for images whose thumbnail already exists; the link is reusable
    let (_, pics) = c
        .get("/v1/files/list?path=payroll/employee-pics&thumbs=true")
        .await;
    assert!(
        pics["files"][0]["thumbnail_url"].is_null()
            || pics["files"][0].get("thumbnail_url").is_none(),
        "a listing never starts a render"
    );
    let pid = s(&pics["files"][0], "file_id");
    c.ok_link(&pid, json!({"ttl_secs": 60, "one_time": false}))
        .await; // renders the default size
    let (_, pics) = c
        .get("/v1/files/list?path=payroll/employee-pics&thumbs=true&ttl_secs=120")
        .await;
    let turl = url_path(&s(&pics["files"][0], "thumbnail_url"));
    for ip in ["1.1.1.1", "2.2.2.2"] {
        let (st, h, _) = c.anon(&turl, ip, "ua").await;
        assert_eq!(
            (st, h[header::CONTENT_TYPE].to_str().unwrap().to_owned()),
            (StatusCode::OK, "image/jpeg".into()),
            "reusable"
        );
    }
    assert_eq!(
        c.get("/v1/files/list?path=payroll&thumbs=true&size=huge")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    // the listing needs the key
    let (st, _, _) = c.anon("/v1/files/list?path=payroll", "1.1.1.1", "ua").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------------------------------------
// resumable uploads (the default way in for backends)

fn tus_md(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k} {}", STANDARD.encode(v)))
        .collect::<Vec<_>>()
        .join(",")
}

#[tokio::test]
async fn resumable_upload_with_the_callers_id() {
    let c = ctx!(|cfg| cfg.upload.max_pending_sessions = 2);
    let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let fr = "/private/files/big.bin";
    let md = tus_md(&[
        ("path", "payroll/exports"),
        ("private", "1"),
        ("id", fr),
        ("filename", "big.bin"),
        ("sha256", &util::sha256_hex(&data)),
    ]);

    // capability discovery needs no key
    let (st, h, _) = c
        .send(Request::options("/v1/files").body(Body::empty()).unwrap())
        .await;
    assert_eq!(
        (st, h["tus-version"].to_str().unwrap()),
        (StatusCode::NO_CONTENT, "1.0.0")
    );

    // create: POST /v1/files with the tus headers
    let create = |md: &str| {
        c.tus(Method::POST, "/v1/files")
            .header("upload-length", data.len())
            .header("upload-metadata", md.to_owned())
            .body(Body::empty())
            .unwrap()
    };
    let (st, h, body) = c.send(create(&md)).await;
    assert_eq!(st, StatusCode::CREATED);
    let v: Value = serde_json::from_slice(&body).unwrap();
    let fid = s(&v, "file_id");
    assert_eq!(
        (s(&v, "status"), s(&v, "foreign_id"), v["size"].as_u64()),
        ("uploading".into(), fr.into(), Some(100_000))
    );
    assert_eq!(h[header::LOCATION], format!("{BASE}/v1/files/upload/{fid}"));
    assert_eq!(h["crate-file-id"], fid.as_str());

    // reserved at once: a second create with the same id is refused, the file is not visible yet
    assert_eq!(c.send(create(&md)).await.0, StatusCode::CONFLICT);
    assert_eq!(
        c.upload("x", "1", Some(fr), "x", "text/plain", b"x")
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        c.get(&format!("/v1/files/info/{fid}")).await.0,
        StatusCode::NOT_FOUND,
        "not a file until it is complete"
    );
    assert!(c.get("/v1/files/list?path=payroll").await.1["folders"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        c.anon(&format!("/v1/files/{fid}"), "1.1.1.1", "ua").await.0,
        StatusCode::NOT_FOUND
    );

    let patch = |ident: &str, offset: usize, bytes: &[u8]| {
        c.tus(Method::PATCH, &format!("/v1/files/upload/{ident}"))
            .header(header::CONTENT_TYPE, "application/offset+octet-stream")
            .header("upload-offset", offset)
            .body(Body::from(bytes.to_vec()))
            .unwrap()
    };
    let head = |ident: &str| {
        c.tus(Method::HEAD, &format!("/v1/files/upload/{ident}"))
            .body(Body::empty())
            .unwrap()
    };

    // send a chunk addressing the upload by the caller's own id (percent-encoded)
    let (st, h, _) = c.send(patch(&enc(fr), 0, &data[..40_000])).await;
    assert_eq!(
        (st, h["upload-offset"].to_str().unwrap()),
        (StatusCode::NO_CONTENT, "40000")
    );
    assert_eq!(
        c.send(patch(&fid, 10, &data[10..20])).await.0,
        StatusCode::CONFLICT,
        "wrong offset"
    );

    // a client that lost everything but its own id asks where to resume (raw id with slashes works too)
    for ident in [enc(fr), fr.to_string(), fid.clone()] {
        let (st, h, _) = c.send(head(&ident)).await;
        assert_eq!(
            (
                st,
                h["upload-offset"].to_str().unwrap(),
                h["upload-length"].to_str().unwrap()
            ),
            (StatusCode::OK, "40000", "100000"),
            "{ident}"
        );
    }
    let no_version = Request::head(format!("/v1/files/upload/{fid}"))
        .header(header::AUTHORIZATION, auth())
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(no_version).await.0, StatusCode::PRECONDITION_FAILED);

    let (st, h, _) = c.send(patch(&fid, 40_000, &data[40_000..])).await;
    assert_eq!(
        (st, h["crate-file-id"].to_str().unwrap()),
        (StatusCode::NO_CONTENT, fid.as_str())
    );

    // now it is a file
    let (st, v) = c.get(&format!("/v1/files/info/{}", enc(fr))).await;
    assert_eq!(
        (st, s(&v, "status"), s(&v, "file_id"), v["size"].as_u64()),
        (StatusCode::OK, "active".into(), fid.clone(), Some(100_000))
    );
    assert_eq!(
        std::fs::read(c.file_path("private", "payroll/exports", &fid)).unwrap(),
        data
    );
    assert_eq!(
        c.get("/v1/files/list?path=payroll").await.1["folders"][0]["name"],
        "exports"
    );
    let (st, h, _) = c.send(head(&fid)).await;
    assert_eq!(
        (st, h["upload-offset"].to_str().unwrap()),
        (StatusCode::OK, "100000"),
        "HEAD on a finished upload"
    );
    assert_eq!(
        c.send(patch(&fid, 100_000, b"x")).await.0,
        StatusCode::CONFLICT,
        "already complete"
    );
    assert_eq!(
        c.send(
            c.tus(Method::DELETE, &format!("/v1/files/upload/{fid}"))
                .body(Body::empty())
                .unwrap()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // abort frees the ids
    let md2 = tus_md(&[("path", "tmp"), ("id", "abort-me")]);
    let mk = |len: usize| {
        c.tus(Method::POST, "/v1/files")
            .header("upload-length", len)
            .header("upload-metadata", md2.clone())
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(c.send(mk(10)).await.0, StatusCode::CREATED);
    assert_eq!(
        c.send(
            c.tus(Method::DELETE, "/v1/files/upload/abort-me")
                .body(Body::empty())
                .unwrap()
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        c.send(mk(10)).await.0,
        StatusCode::CREATED,
        "id reusable after abort"
    );
    // DELETE /v1/files/{id} also aborts a running upload
    assert_eq!(
        c.call(Method::DELETE, "/v1/files/abort-me", None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(c.send(mk(10)).await.0, StatusCode::CREATED);

    // session cap (2 running now: abort-me and ... the cap counts running uploads only)
    let md3 = tus_md(&[("path", "tmp"), ("id", "second")]);
    let third = |id: &str| {
        c.tus(Method::POST, "/v1/files")
            .header("upload-length", 5)
            .header("upload-metadata", tus_md(&[("path", "tmp"), ("id", id)]))
            .body(Body::empty())
            .unwrap()
    };
    let _ = md3;
    assert_eq!(c.send(third("second")).await.0, StatusCode::CREATED);
    assert_eq!(
        c.send(third("third")).await.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "too many unfinished uploads"
    );

    // unfinished uploads expire and release their ids
    let past = util::now_secs() + 10 * 86_400;
    let expired = c.st.store.expire_uploads(past).unwrap();
    assert_eq!(expired.len(), 2);
    assert_eq!(c.send(third("third")).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn resumable_upload_checks_the_checksum_and_accepts_a_uuid() {
    let c = ctx!(|_| {});
    let md = tus_md(&[("path", "x"), ("id", "sum-1"), ("sha256", &"0".repeat(64))]);
    let r = c
        .tus(Method::POST, "/v1/files")
        .header("upload-length", 3)
        .header("upload-metadata", md)
        .body(Body::empty())
        .unwrap();
    let (st, h, _) = c.send(r).await;
    assert_eq!(st, StatusCode::CREATED);
    let loc = url_path(h[header::LOCATION].to_str().unwrap());
    let r = c
        .tus(Method::PATCH, &loc)
        .header(header::CONTENT_TYPE, "application/offset+octet-stream")
        .header("upload-offset", 0)
        .body(Body::from("abc"))
        .unwrap();
    assert_eq!(c.send(r).await.0, StatusCode::CONFLICT, "checksum mismatch");
    assert_eq!(
        c.send(c.tus(Method::HEAD, &loc).body(Body::empty()).unwrap())
            .await
            .0,
        StatusCode::NOT_FOUND,
        "discarded"
    );
    assert_eq!(
        c.upload("x", "1", Some("sum-1"), "a", "text/plain", b"abc")
            .await
            .0,
        StatusCode::CREATED,
        "id released"
    );

    // a UUIDv4 in the metadata is the file id; zero-length uploads finish on creation
    let md = tus_md(&[
        ("path", "x"),
        ("id", "6F1E2D3C-4B5A-4978-8695-A4B3C2D1E0F9"),
    ]);
    let r = c
        .tus(Method::POST, "/v1/files")
        .header("upload-length", 0)
        .header("upload-metadata", md)
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = c.send(r).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (
            st,
            s(&v, "file_id"),
            s(&v, "status"),
            v["foreign_id"].is_null()
        ),
        (
            StatusCode::CREATED,
            "6f1e2d3c4b5a49788695a4b3c2d1e0f9".into(),
            "active".into(),
            true
        )
    );
}

// ---------------------------------------------------------------------------------------------
// access control and limits

#[tokio::test]
async fn ip_allowlists_are_separate_for_the_api_and_for_serving() {
    let c = ctx!(|cfg| {
        cfg.ip_allowlist.upload = vec!["10.0.0.0/8".parse().unwrap()];
        cfg.ip_allowlist.download = vec!["192.168.0.0/16".parse().unwrap()];
    });
    let id = s(
        &c.ok_upload("a", "0", None, "a.txt", "text/plain", b"hi")
            .await,
        "file_id",
    );
    // the whole /v1 management API follows the upload list, including info/list/status/link
    for uri in [
        "/v1/files/list?path=a",
        &format!("/v1/files/info/{id}"),
        "/v1/files/status/abc",
    ] {
        let req = Request::get(uri)
            .header("x-real-ip", "203.0.113.5")
            .header(header::AUTHORIZATION, auth())
            .body(Body::empty())
            .unwrap();
        assert_eq!(c.send(req).await.0, StatusCode::FORBIDDEN, "{uri}");
    }
    let req = Request::delete(format!("/v1/files/{id}"))
        .header("x-real-ip", "203.0.113.5")
        .header(header::AUTHORIZATION, auth())
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        c.send(req).await.0,
        StatusCode::FORBIDDEN,
        "DELETE on the shared path uses the API list"
    );
    // serving follows the download list
    assert_eq!(
        c.anon(&format!("/v1/files/{id}"), "192.168.1.9", "ua")
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        c.anon(&format!("/v1/files/{id}"), "10.0.0.1", "ua").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        c.anon("/healthz", "203.0.113.5", "ua").await.0,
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
        Request::get("/v1/files/list?path=a")
            .header("x-real-ip", ip)
            .header(header::AUTHORIZATION, auth())
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(c.send(list("7.7.7.7")).await.0, StatusCode::OK);
    assert_eq!(c.send(list("7.7.7.7")).await.0, StatusCode::OK);
    let (st, h, _) = c.send(list("7.7.7.7")).await;
    assert_eq!(
        (st, h["retry-after"].to_str().unwrap()),
        (StatusCode::TOO_MANY_REQUESTS, "2")
    );
    assert_eq!(
        c.send(list("8.8.8.8")).await.0,
        StatusCode::OK,
        "other IPs unaffected"
    );
    // failed auth (and status without a key) also consume budget
    let req = Request::get("/v1/files/status/x")
        .header("x-real-ip", "8.8.8.8")
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        c.send(list("8.8.8.8")).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    for _ in 0..10 {
        assert_eq!(
            c.anon("/v1/files/some-id", "7.7.7.7", "ua").await.0,
            StatusCode::NOT_FOUND,
            "download class has no limit configured"
        );
    }
}

#[tokio::test]
async fn auth_and_input_validation() {
    let c = ctx!(|_| {});
    let no_key: Vec<(Method, &str)> = vec![
        (Method::POST, "/v1/files"),
        (Method::GET, "/v1/files/info/x"),
        (Method::GET, "/v1/files/list"),
        (Method::DELETE, "/v1/files/x"),
        (Method::POST, "/v1/files/thumbnails/x"),
        (Method::POST, "/v1/files/link/x"),
        (Method::DELETE, "/v1/files/revoke/x"),
        (Method::GET, "/v1/files/status/x"),
        (Method::PATCH, "/v1/files/upload/x"),
        (Method::HEAD, "/v1/files/upload/x"),
    ];
    for (m, uri) in no_key {
        let req = Request::builder()
            .method(m.clone())
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        assert_eq!(c.send(req).await.0, StatusCode::UNAUTHORIZED, "{m} {uri}");
    }
    let wrong = Request::get("/v1/files/list")
        .header(header::AUTHORIZATION, "Bearer wrong")
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(wrong).await.0, StatusCode::UNAUTHORIZED);

    // unknown multipart parts and duplicate parts are refused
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
    let body = format!("--{b}\r\nContent-Disposition: form-data; name=\"id\"\r\n\r\na\r\n--{b}\r\nContent-Disposition: form-data; name=\"id\"\r\n\r\nb\r\n--{b}--\r\n");
    let req = Request::post("/v1/files")
        .header(header::AUTHORIZATION, auth())
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={b}"),
        )
        .body(Body::from(body))
        .unwrap();
    assert_eq!(c.send(req).await.0, StatusCode::BAD_REQUEST);
    // upload without a file / path
    assert_eq!(
        c.upload("", "1", None, "x", "text/plain", b"x").await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn size_limit_and_low_disk() {
    let c = ctx!(|cfg| cfg.upload.max_file_size = 100);
    assert_eq!(
        c.upload(
            "x",
            "1",
            None,
            "big",
            "application/octet-stream",
            &[7u8; 500]
        )
        .await
        .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let md = tus_md(&[("path", "x")]);
    let r = c
        .tus(Method::POST, "/v1/files")
        .header("upload-length", 500)
        .header("upload-metadata", md)
        .body(Body::empty())
        .unwrap();
    assert_eq!(c.send(r).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        c.get("/v1/files/list?path=x").await.1["files"],
        json!([]),
        "nothing was left behind"
    );

    let c = ctx!(|cfg| cfg.upload.min_free_bytes = 9_000_000_000_000_000_000);
    assert_eq!(
        c.upload("a", "1", None, "a.txt", "text/plain", b"x")
            .await
            .0,
        StatusCode::INSUFFICIENT_STORAGE
    );
}

#[tokio::test]
async fn direct_delivery_supports_range() {
    let c = ctx!(|cfg| cfg.delivery = Delivery::Direct);
    let id = s(
        &c.ok_upload(
            "media",
            "0",
            None,
            "data.bin",
            "application/octet-stream",
            b"0123456789",
        )
        .await,
        "file_id",
    );
    let req = Request::get(format!("/v1/files/{id}"))
        .header(header::RANGE, "bytes=2-5")
        .body(Body::empty())
        .unwrap();
    let (st, h, body) = c.send(req).await;
    assert_eq!(
        (
            st,
            body.as_slice(),
            h[header::CONTENT_RANGE].to_str().unwrap()
        ),
        (StatusCode::PARTIAL_CONTENT, &b"2345"[..], "bytes 2-5/10")
    );
    // a private file through a temporary link, with a Range request too
    let pid = s(
        &c.ok_upload(
            "media",
            "1",
            None,
            "p.bin",
            "application/octet-stream",
            b"abcdefghij",
        )
        .await,
        "file_id",
    );
    let url = url_path(&s(
        &c.ok_link(&pid, json!({"one_time": false})).await,
        "url",
    ));
    let req = Request::get(&url)
        .header(header::RANGE, "bytes=0-3")
        .body(Body::empty())
        .unwrap();
    assert_eq!((c.send(req).await.2.as_slice(), ()), (&b"abcd"[..], ()));
}

#[tokio::test]
async fn urls_in_paths_and_route_precedence() {
    let c = ctx!(|_| {});
    let id = s(
        &c.ok_upload(
            "site",
            "0",
            Some("https://example.com/a.png"),
            "a.bin",
            "application/octet-stream",
            b"x",
        )
        .await,
        "file_id",
    );
    // an id that looks like a URL (but is not ours) is just an id
    assert_eq!(
        c.anon(
            &format!("/v1/files/{}", enc("https://example.com/a.png")),
            "1.1.1.1",
            "ua"
        )
        .await
        .0,
        StatusCode::OK
    );
    // our own URL (public) resolves to its file in serve/status
    let ours = format!("{BASE}/v1/files/{id}/a.bin");
    assert_eq!(
        c.anon(&format!("/v1/files/{}", enc(&ours)), "1.1.1.1", "ua")
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        c.get(&format!("/v1/files/status/{}", enc(&ours))).await.1["permanent"],
        true
    );
    // fixed routes win over the catch-all; unknown methods are refused, not served
    assert_eq!(
        c.anon("/v1/files/list", "1.1.1.1", "ua").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        c.anon("/v1/files/upload/abc", "1.1.1.1", "ua").await.0,
        StatusCode::UNAUTHORIZED,
        "keyed route: no key, no hints"
    );
    assert_eq!(
        c.get("/v1/files/upload/abc").await.0,
        StatusCode::METHOD_NOT_ALLOWED,
        "a GET never serves an upload id"
    );
    assert_eq!(
        c.call(Method::POST, &format!("/v1/files/{id}"), None)
            .await
            .0,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        c.anon("/d/abc", "1.1.1.1", "ua").await.0,
        StatusCode::NOT_FOUND,
        "the old /d/ and /p/ routes are gone"
    );
    assert_eq!(
        c.anon("/p/abc", "1.1.1.1", "ua").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(c.anon("/healthz", "1.1.1.1", "ua").await.0, StatusCode::OK);
}

// ---------------------------------------------------------------------------------------------
// video (needs ffmpeg)

#[tokio::test]
async fn video_thumbnail_with_ffmpeg_and_a_malicious_playlist() {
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
        .ok_upload(
            "videos",
            "1",
            None,
            "clip.mp4",
            "application/octet-stream",
            &std::fs::read(&mp4).unwrap(),
        )
        .await;
    let id = s(&v, "file_id");
    assert_eq!(
        (s(&v, "kind"), s(&v, "content_type")),
        ("video".into(), "video/mp4".into())
    );
    let l = c.ok_link(&id, json!({"size": "sm"})).await;
    assert_eq!(s(&l, "variant"), "thumbnail");
    let (st, h, _) = c.anon(&url_path(&s(&l, "url")), "1.1.1.1", "ua").await;
    assert_eq!(
        (st, h[header::CONTENT_TYPE].to_str().unwrap()),
        (StatusCode::OK, "image/jpeg")
    );
    let t = image::open(
        c.root
            .join(format!("private/videos/{}/{id}.sm.jpg", &id[0..2])),
    )
    .unwrap();
    assert_eq!((t.width(), t.height()), (160, 90));

    // MP4 magic bytes with an HLS playlist inside that points at a local file: the demuxer whitelist refuses it
    let mut evil = b"\0\0\0\x18ftypisom\0\0\0\0".to_vec();
    evil.extend(
        b"\n#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:10.0,\nfile:/etc/passwd\n#EXT-X-ENDLIST\n",
    );
    let e = c
        .ok_upload("videos", "1", None, "evil.mp4", "video/mp4", &evil)
        .await;
    assert_eq!(
        c.link(&s(&e, "file_id"), json!({})).await.0,
        StatusCode::CONFLICT
    );
}
