use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn models_rs_stays_pure_without_io_or_internal_deps() {
    let src = std::fs::read_to_string(repo_root().join("src/models.rs")).expect("read models.rs");
    for forbidden in [
        "use crate::",
        "std::fs",
        "std::process",
        "tokio::",
        "rusqlite::",
    ] {
        assert!(
            !src.contains(forbidden),
            "src/models.rs violates purity invariant: found `{forbidden}`"
        );
    }
}

#[test]
fn ipc_commands_match_one_to_one_between_ui_and_rust() {
    let html =
        std::fs::read_to_string(repo_root().join("assets/index.html")).expect("read index.html");
    let main_rs =
        std::fs::read_to_string(repo_root().join("src/main.rs")).expect("read src/main.rs");

    let js_cmds = extract_js_rpc_commands(&html);
    let rust_cmds = extract_rust_ipc_commands(&main_rs);

    assert!(
        !js_cmds.is_empty(),
        "failed to extract any rpc(...) calls from assets/index.html"
    );
    assert_eq!(
        js_cmds, rust_cmds,
        "IPC command mismatch between assets/index.html and src/main.rs"
    );
}

#[test]
fn ui_html_is_strictly_self_contained() {
    let html =
        std::fs::read_to_string(repo_root().join("assets/index.html")).expect("read index.html");
    let violations = audit_html_self_contained(&html);
    assert!(
        violations.is_empty(),
        "assets/index.html violates self-contained invariant:\n{}",
        violations.join("\n")
    );
}

#[test]
fn self_contained_html_auditor_catches_external_and_relative_assets() {
    let valid = r#"<img srcset="data:image/png;base64,AAA 1x, data:image/png;base64,BBB 2x"><a href="https://example.com">ok</a><style>body{background:url("data:image/svg+xml,abc")}</style>"#;
    assert!(
        audit_html_self_contained(valid).is_empty(),
        "valid inline HTML should pass: {:?}",
        audit_html_self_contained(valid)
    );

    for bad in [
        r#"<script src="app.js"></script>"#,
        r#"<link rel="stylesheet" href="https://cdn.example.com/a.css">"#,
        r#"<img src="logo.png">"#,
        r#"<img srcset="data:image/png;base64,AAA,logo.png">"#,
        r#"<svg><image href="icon.png"/></svg>"#,
        r#"<svg><use xlink:href="https://cdn.example.com/s.svg#a"/></svg>"#,
        r#"<style>@import "other.css";</style>"#,
        r#"<style>@font-face{src:url("my font.woff2")}</style>"#,
    ] {
        assert!(
            !audit_html_self_contained(bad).is_empty(),
            "expected HTML auditor to reject: {bad}"
        );
    }
}

#[test]
fn no_forbidden_artifacts_in_repo() {
    let root = repo_root();
    let tracked = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root)
        .output();
    let Ok(tracked) = tracked else {
        return; // Allow running outside a git checkout (e.g. source tarball)
    };
    if !tracked.status.success() {
        return;
    }
    let untracked = Command::new("git")
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .current_dir(root)
        .output()
        .expect("git ls-files --others");

    let forbidden_exts = [
        ".db", ".sqlite", ".sqlite3", ".db-wal", ".db-shm", ".log", ".pem", ".p12", ".pfx", ".key",
        ".zip", ".dmg",
    ];
    let allowed_env = [".env.example", ".env.sample", ".env.template"];

    let mut bad = Vec::new();
    for buf in [tracked.stdout, untracked.stdout] {
        for raw in buf.split(|&b| b == 0) {
            if raw.is_empty() {
                continue;
            }
            let rel = String::from_utf8_lossy(raw);
            let low = rel.to_ascii_lowercase();
            let base = Path::new(&low)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let is_env =
                (base == ".env" || base.starts_with(".env.")) && !allowed_env.contains(&base);
            if is_env || forbidden_exts.iter().any(|ext| low.ends_with(ext)) {
                bad.push(rel.into_owned());
            }
        }
    }
    bad.sort();
    bad.dedup();
    assert!(
        bad.is_empty(),
        "forbidden artifact file(s) present in repo: {bad:?}"
    );
}

fn extract_js_rpc_commands(html: &str) -> BTreeSet<String> {
    let mut cmds = BTreeSet::new();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i + 5 < bytes.len() {
        if &bytes[i..i + 4] == b"rpc("
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'.'))
        {
            let mut j = i + 4;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let quote = bytes[j];
                let start = j + 1;
                j = start;
                while j < bytes.len() && bytes[j] != quote {
                    j += 1;
                }
                if j < bytes.len() {
                    let cmd = &html[start..j];
                    if !cmd.is_empty()
                        && cmd
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    {
                        cmds.insert(cmd.to_string());
                    }
                }
            }
        }
        i += 1;
    }
    cmds
}

fn extract_rust_ipc_commands(main_rs: &str) -> BTreeSet<String> {
    let fn_start = main_rs
        .find("async fn dispatch_ipc_request")
        .expect("locate dispatch_ipc_request in src/main.rs");
    let after_fn = &main_rs[fn_start..];
    let match_start = after_fn
        .find("match req.cmd.as_str()")
        .expect("locate match req.cmd.as_str()");
    let body = &after_fn[match_start..];
    let end = body
        .find("\n    }\n}")
        .expect("locate end of dispatch_ipc_request");
    let match_block = &body[..end];

    let mut cmds = BTreeSet::new();
    for line in match_block.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('"') {
            if let Some((name, after)) = rest.split_once('"') {
                if after.trim_start().starts_with("=>")
                    && !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                {
                    cmds.insert(name.to_string());
                }
            }
        }
    }
    cmds
}

fn is_inline_only_uri(uri: &str) -> bool {
    let u = uri.trim().to_ascii_lowercase();
    u.is_empty()
        || u.starts_with("data:")
        || u.starts_with('#')
        || u.starts_with("javascript:")
        || u.starts_with("about:")
}

fn parse_srcset_urls(srcset: &str) -> Vec<String> {
    let s = srcset.trim();
    let bytes = s.as_bytes();
    let mut urls = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        if s[i..].to_ascii_lowercase().starts_with("data:") {
            if let Some(comma_rel) = s[i..].find(',') {
                i += comma_rel + 1;
            }
        }
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b',' {
            i += 1;
        }
        urls.push(s[start..i].to_string());
        while i < bytes.len() && bytes[i] != b',' {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        }
    }
    urls
}

fn extract_css_urls(css: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = css.to_ascii_lowercase();
    let bytes = css.as_bytes();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("url(") {
        let mut i = pos + rel + 4;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let start = i + 1;
            i = start;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            if i < bytes.len() {
                out.push(css[start..i].trim().to_string());
                i += 1;
            }
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b')' {
                i += 1;
            }
            out.push(css[start..i].trim().to_string());
        }
        pos = i;
    }
    out
}

fn audit_html_self_contained(html: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let Some(lt_rel) = html[i..].find('<') else {
            break;
        };
        i += lt_rel;

        // Skip HTML comments
        if html[i..].starts_with("<!--") {
            if let Some(end_rel) = html[i + 4..].find("-->") {
                i += 4 + end_rel + 3;
                continue;
            }
            break;
        }

        // Find closing '>' outside quoted attribute values
        let tag_start = i;
        let mut j = i + 1;
        let mut quote: Option<u8> = None;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                break;
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let inner = html[tag_start + 1..j].trim();
        i = j + 1;

        if inner.is_empty() || inner.starts_with('/') || inner.starts_with('!') {
            continue;
        }

        let (tag_name, attrs) = parse_tag_and_attrs(inner);

        if tag_name == "script" && attrs.iter().any(|(k, _)| k == "src") {
            violations.push("non-inline <script src>".to_string());
        }

        for (k, v) in &attrs {
            if tag_name != "a" && tag_name != "area" && (k == "href" || k == "xlink:href") {
                if !is_inline_only_uri(v) {
                    violations.push(format!("non-inline <{tag_name} {k}>"));
                }
            } else if matches!(k.as_str(), "src" | "poster" | "data") && !is_inline_only_uri(v) {
                violations.push(format!("non-inline <{tag_name} {k}>"));
            } else if k == "srcset" {
                for url in parse_srcset_urls(v) {
                    if !is_inline_only_uri(&url) {
                        violations.push(format!("non-inline <{tag_name} srcset>"));
                    }
                }
            } else if k == "style" {
                for url in extract_css_urls(v) {
                    if !is_inline_only_uri(&url) {
                        violations.push(format!("non-inline <{tag_name} style url(...)>"));
                    }
                }
            }
        }

        // Skip raw <script> body (avoid parsing JS '<' operators as HTML tags)
        if tag_name == "script" {
            if let Some(end_rel) = lower[i..].find("</script>") {
                i += end_rel + "</script>".len();
            }
            continue;
        }

        // Audit raw <style> body for @import and external url(...)
        if tag_name == "style" {
            if let Some(end_rel) = lower[i..].find("</style>") {
                let css = &html[i..i + end_rel];
                if css.to_ascii_lowercase().contains("@import") {
                    violations.push("css @import in <style>".to_string());
                }
                for url in extract_css_urls(css) {
                    if !is_inline_only_uri(&url) {
                        violations.push("non-inline url(...) in <style>".to_string());
                    }
                }
                i += end_rel + "</style>".len();
            }
        }
    }

    violations
}

fn parse_tag_and_attrs(inner: &str) -> (String, Vec<(String, String)>) {
    let trimmed = inner.trim_end_matches('/').trim();
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let tag = trimmed[..i].to_ascii_lowercase();
    let mut attrs = Vec::new();

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let k_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let key = trimmed[k_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                let v_start = i + 1;
                i = v_start;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                val = trimmed[v_start..i.min(bytes.len())].trim().to_string();
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let v_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                val = trimmed[v_start..i].trim().to_string();
            }
        }
        if !key.is_empty() {
            attrs.push((key, val));
        }
    }
    (tag, attrs)
}
