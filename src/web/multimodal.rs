use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

/// Maximum number of attachments accepted in a single gateway request.
pub const MAX_ATTACHMENT_COUNT: usize = 10;
/// Maximum decoded byte size of a single attachment (20 MiB).
pub const MAX_SINGLE_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
/// Maximum total decoded byte size of all attachments in a single request (40 MiB).
pub const MAX_TOTAL_ATTACHMENT_BYTES: usize = 40 * 1024 * 1024;
/// HTTP request body limit for Axum gateway routes (64 MiB to accommodate 40 MiB base64 + JSON).
pub const GATEWAY_BODY_LIMIT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultimodalError {
    ExternalUrlNotSupported(String),
    UnsupportedMediaType(String),
    InvalidBase64(String),
    InvalidMagicBytes { expected: String, detail: String },
    InvalidPayload(String),
    PayloadTooLarge(String),
    TooManyAttachments { max: usize },
    IoError(String),
}

impl MultimodalError {
    pub fn status_code(&self) -> u16 {
        match self {
            MultimodalError::PayloadTooLarge(_) => 413,
            MultimodalError::IoError(_) => 500,
            _ => 400,
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            MultimodalError::ExternalUrlNotSupported(_) => "EXTERNAL_URL_NOT_SUPPORTED",
            MultimodalError::UnsupportedMediaType(_) => "UNSUPPORTED_MEDIA_TYPE",
            MultimodalError::InvalidBase64(_) => "INVALID_BASE64",
            MultimodalError::InvalidMagicBytes { .. } => "INVALID_FILE_CONTENT",
            MultimodalError::InvalidPayload(_) => "INVALID_MULTIMODAL_PAYLOAD",
            MultimodalError::PayloadTooLarge(_) => "ATTACHMENT_TOO_LARGE",
            MultimodalError::TooManyAttachments { .. } => "TOO_MANY_ATTACHMENTS",
            MultimodalError::IoError(_) => "ATTACHMENT_STORAGE_ERROR",
        }
    }
}

impl std::fmt::Display for MultimodalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MultimodalError::ExternalUrlNotSupported(msg) => write!(f, "{msg}"),
            MultimodalError::UnsupportedMediaType(msg) => write!(f, "{msg}"),
            MultimodalError::InvalidBase64(msg) => write!(f, "{msg}"),
            MultimodalError::InvalidMagicBytes { expected, detail } => {
                write!(f, "文件内容与声明类型 {expected} 不匹配：{detail}")
            }
            MultimodalError::InvalidPayload(msg) => write!(f, "{msg}"),
            MultimodalError::PayloadTooLarge(msg) => write!(f, "{msg}"),
            MultimodalError::TooManyAttachments { max } => {
                write!(f, "单次请求附件数量超过上限（最多允许 {max} 个）")
            }
            MultimodalError::IoError(msg) => write!(f, "临时附件落盘失败：{msg}"),
        }
    }
}

impl std::error::Error for MultimodalError {}

#[derive(Debug)]
struct TempAttachmentDir {
    dir: PathBuf,
}

impl Drop for TempAttachmentDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug, Clone)]
pub struct MaterializedAttachment {
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub content_fingerprint: String,
    pub path: PathBuf,
}

impl MaterializedAttachment {
    pub fn summary_tag(&self) -> String {
        let kb = (self.size_bytes + 1023) / 1024;
        format!("[附件: {} ({}, {} KB)]", self.filename, self.mime_type, kb.max(1))
    }

    /// Stable, content-addressed token (MIME + exact byte size + dual 64-bit FNV-1a digest)
    /// used for session fingerprinting so distinct images never collide even with identical size.
    pub fn fingerprint_token(&self) -> String {
        format!("{}:{}:{}", self.mime_type, self.size_bytes, self.content_fingerprint)
    }
}

fn compute_content_fingerprint(bytes: &[u8]) -> String {
    // Dual salted 64-bit FNV-1a (128-bit total) for deterministic, zero-dependency content hashing.
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for (idx, &b) in bytes.iter().enumerate() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= (b as u64).wrapping_add((idx as u64).wrapping_mul(0x9e3779b97f4a7c15));
        h2 = h2.wrapping_mul(0x100000001b3);
    }
    format!("{h1:016x}{h2:016x}")
}

/// RAII attachment batch tied to a per-request temporary directory.
/// Cloning shares ownership of the directory guard so full/delta subsets and retries
/// keep files alive until the entire turn finishes, then cleans up automatically on Drop.
#[derive(Debug, Clone, Default)]
pub struct AttachmentBatch {
    guard: Option<Arc<TempAttachmentDir>>,
    pub items: Vec<MaterializedAttachment>,
}

impl AttachmentBatch {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn paths(&self) -> Vec<PathBuf> {
        self.items.iter().map(|a| a.path.clone()).collect()
    }

    pub fn summary_line(&self) -> String {
        self.items
            .iter()
            .map(MaterializedAttachment::summary_tag)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Deterministic content-addressed fingerprint over a sub-range of attachments.
    pub fn slice_fingerprint(&self, start: usize, end: usize) -> String {
        let Some(slice) = self.items.get(start..end) else {
            return String::new();
        };
        slice
            .iter()
            .map(MaterializedAttachment::fingerprint_token)
            .collect::<Vec<_>>()
            .join("|")
    }

    #[allow(dead_code)]
    pub fn dir_path(&self) -> Option<&Path> {
        self.guard.as_ref().map(|g| g.dir.as_path())
    }

    /// Create a subset batch referencing the last `count` attachments while sharing the same RAII guard.
    pub fn tail_subset(&self, count: usize) -> Self {
        if count == 0 || self.items.is_empty() {
            return Self::default();
        }
        let start = self.items.len().saturating_sub(count);
        Self {
            guard: self.guard.clone(),
            items: self.items[start..].to_vec(),
        }
    }
}

/// Raw decoded-pending attachment before writing to disk.
#[derive(Debug, Clone)]
pub struct PendingAttachment {
    pub filename: Option<String>,
    pub mime_type: String,
    pub data: PendingData,
}

#[derive(Debug, Clone)]
pub enum PendingData {
    Base64(String),
    PlainUtf8(String),
}

/// Canonicalize MIME types and map allowlisted types to safe file extensions.
pub fn normalize_and_validate_mime(raw: &str) -> Result<(&'static str, &'static str), MultimodalError> {
    let base = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Ok(("image/png", "png")),
        "image/jpeg" | "image/jpg" => Ok(("image/jpeg", "jpg")),
        "image/webp" => Ok(("image/webp", "webp")),
        "image/gif" => Ok(("image/gif", "gif")),
        "application/pdf" => Ok(("application/pdf", "pdf")),
        "text/plain" => Ok(("text/plain", "txt")),
        "text/markdown" | "text/x-markdown" => Ok(("text/markdown", "md")),
        "text/csv" => Ok(("text/csv", "csv")),
        "application/json" => Ok(("application/json", "json")),
        "text/html" => Ok(("text/html", "html")),
        "application/xml" | "text/xml" => Ok(("application/xml", "xml")),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Ok((
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "docx",
        )),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Ok((
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "xlsx",
        )),
        other => Err(MultimodalError::UnsupportedMediaType(format!(
            "不支持的附件 MIME 类型 '{other}'（仅支持 PNG/JPEG/WebP/GIF 图片及 PDF/TXT/MD/CSV/JSON/HTML/XML/DOCX/XLSX 文档）"
        ))),
    }
}

fn infer_mime_from_filename(filename: &str) -> Option<&'static str> {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "pdf" => Some("application/pdf"),
        "txt" => Some("text/plain"),
        "md" | "markdown" => Some("text/markdown"),
        "csv" => Some("text/csv"),
        "json" => Some("application/json"),
        "html" | "htm" => Some("text/html"),
        "xml" => Some("application/xml"),
        "docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        _ => None,
    }
}

/// Strictly decode RFC 4648 standard base64 (ignoring ASCII whitespace) with early size guard.
pub fn decode_base64_strict(input: &str, max_bytes: usize) -> Result<Vec<u8>, MultimodalError> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
        .collect();

    if clean.is_empty() {
        return Err(MultimodalError::InvalidBase64("base64 数据不能为空".into()));
    }
    if clean.len() % 4 == 1 {
        return Err(MultimodalError::InvalidBase64(
            "base64 数据长度非法（余数不能为 1）".into(),
        ));
    }

    // Check padding placement: '=' may only appear at the very end (at most 2 chars),
    // and when present the total length must be a multiple of 4.
    let pad_count = clean.iter().rev().take_while(|&&b| b == b'=').count();
    if pad_count > 2 {
        return Err(MultimodalError::InvalidBase64("base64 末尾填充符超过 2 个".into()));
    }
    if pad_count > 0 && clean.len() % 4 != 0 {
        return Err(MultimodalError::InvalidBase64(
            "带 '=' 填充的 base64 长度必须是 4 的倍数".into(),
        ));
    }
    let data_len = clean.len() - pad_count;
    if clean[..data_len].contains(&b'=') {
        return Err(MultimodalError::InvalidBase64(
            "base64 中间包含非法填充符 '='".into(),
        ));
    }

    let estimated = (data_len / 4) * 3
        + match data_len % 4 {
            2 => 1,
            3 => 2,
            _ => 0,
        };
    if estimated == 0 {
        return Err(MultimodalError::InvalidBase64("base64 解码结果为空".into()));
    }
    if estimated > max_bytes {
        return Err(MultimodalError::PayloadTooLarge(format!(
            "单个附件大小超出上限（解码后约 {:.2} MB，最大允许 {:.0} MB）",
            estimated as f64 / (1024.0 * 1024.0),
            max_bytes as f64 / (1024.0 * 1024.0)
        )));
    }

    let mut out = Vec::with_capacity(estimated);
    let mut chunks = clean[..data_len].chunks_exact(4);
    for chunk in chunks.by_ref() {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        let c = b64_val(chunk[2])?;
        let d = b64_val(chunk[3])?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }

    let rem = chunks.remainder();
    match rem.len() {
        0 => {}
        2 => {
            let a = b64_val(rem[0])?;
            let b = b64_val(rem[1])?;
            out.push((a << 2) | (b >> 4));
        }
        3 => {
            let a = b64_val(rem[0])?;
            let b = b64_val(rem[1])?;
            let c = b64_val(rem[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => unreachable!(),
    }

    Ok(out)
}

#[inline]
fn b64_val(byte: u8) -> Result<u8, MultimodalError> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        other => Err(MultimodalError::InvalidBase64(format!(
            "base64 包含非法字符 (0x{other:02x})"
        ))),
    }
}

/// Validate decoded file magic bytes or UTF-8 integrity against its canonical MIME type.
pub fn validate_magic_bytes(mime: &str, bytes: &[u8]) -> Result<(), MultimodalError> {
    if bytes.is_empty() {
        return Err(MultimodalError::InvalidMagicBytes {
            expected: mime.to_string(),
            detail: "文件内容为空".into(),
        });
    }
    match mime {
        "image/png" => {
            if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
                return Err(MultimodalError::InvalidMagicBytes {
                    expected: mime.to_string(),
                    detail: "缺少 PNG 文件头签名".into(),
                });
            }
        }
        "image/jpeg" => {
            if bytes.len() < 3 || bytes[0] != 0xFF || bytes[1] != 0xD8 || bytes[2] != 0xFF {
                return Err(MultimodalError::InvalidMagicBytes {
                    expected: mime.to_string(),
                    detail: "缺少 JPEG (FFD8FF) 文件头签名".into(),
                });
            }
        }
        "image/gif" => {
            if bytes.len() < 6 || (&bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a") {
                return Err(MultimodalError::InvalidMagicBytes {
                    expected: mime.to_string(),
                    detail: "缺少 GIF87a/GIF89a 文件头签名".into(),
                });
            }
        }
        "image/webp" => {
            if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
                return Err(MultimodalError::InvalidMagicBytes {
                    expected: mime.to_string(),
                    detail: "缺少 RIFF/WEBP 文件头签名".into(),
                });
            }
        }
        "application/pdf" => {
            let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            if !trimmed.starts_with(b"%PDF-") {
                return Err(MultimodalError::InvalidMagicBytes {
                    expected: mime.to_string(),
                    detail: "缺少 %PDF- 文件头签名".into(),
                });
            }
        }
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => {
            if bytes.len() < 4 || !bytes.starts_with(b"PK\x03\x04") {
                return Err(MultimodalError::InvalidMagicBytes {
                    expected: mime.to_string(),
                    detail: "缺少 Office Open XML (ZIP/PK) 文件头签名".into(),
                });
            }
        }
        "text/plain" | "text/markdown" | "text/csv" | "application/json" | "text/html"
        | "application/xml" => {
            if bytes.contains(&0) {
                return Err(MultimodalError::InvalidMagicBytes {
                    expected: mime.to_string(),
                    detail: "文本文档包含非法 NUL 字节".into(),
                });
            }
            if std::str::from_utf8(bytes).is_err() {
                return Err(MultimodalError::InvalidMagicBytes {
                    expected: mime.to_string(),
                    detail: "文本文档不是有效的 UTF-8 编码".into(),
                });
            }
        }
        _ => {}
    }
    Ok(())
}

/// Sanitize user-provided filename to prevent path traversal and invalid Windows filename characters.
pub fn sanitize_filename_stem(raw: Option<&str>, fallback: &str) -> String {
    let Some(name) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback.to_string();
    };
    let leaf = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let stem = Path::new(leaf)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(leaf);
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') || (!c.is_ascii() && !c.is_control()) {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let trimmed = cleaned.trim_matches(['_', '.']);
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Check whether a URL looks like a remote/external resource (http/https/ftp/file/etc.).
fn looks_like_external_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ftp://")
        || lower.starts_with("file://")
        || lower.starts_with("//")
}

/// Parse `data:<mime>[;...];base64,<payload>` URL, explicitly rejecting external URLs.
pub fn parse_data_url(url: &str) -> Result<(String, String), MultimodalError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(MultimodalError::InvalidPayload("附件 URL 不能为空".into()));
    }
    if looks_like_external_url(trimmed) {
        return Err(MultimodalError::ExternalUrlNotSupported(
            "不支持公网外链或远程 URL 拉图/文档，请改用 base64 Data URL（data:<mime>;base64,...）传入".into(),
        ));
    }
    let Some(rest) = trimmed
        .strip_prefix("data:")
        .or_else(|| trimmed.strip_prefix("DATA:"))
    else {
        return Err(MultimodalError::ExternalUrlNotSupported(
            "不支持非 data: 协议的外部链接，请改用 base64 Data URL 传入".into(),
        ));
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return Err(MultimodalError::InvalidPayload(
            "data URL 缺少逗号分隔符与 base64 数据段".into(),
        ));
    };
    let parts: Vec<&str> = meta.split(';').map(str::trim).filter(|s| !s.is_empty()).collect();
    let is_base64 = parts
        .iter()
        .any(|p| p.eq_ignore_ascii_case("base64"));
    if !is_base64 {
        return Err(MultimodalError::InvalidPayload(
            "data URL 必须声明 ;base64 编码".into(),
        ));
    }
    let mime = parts
        .first()
        .copied()
        .filter(|p| !p.eq_ignore_ascii_case("base64"))
        .unwrap_or("");
    if mime.is_empty() {
        return Err(MultimodalError::UnsupportedMediaType(
            "data URL 缺少 MIME 类型声明".into(),
        ));
    }
    Ok((mime.to_string(), payload.to_string()))
}

#[derive(Debug, Clone, Default)]
pub struct ExtractedMessageContent {
    /// Clean text extracted from the message (suitable for prompt sending).
    pub text: String,
    /// Pending multimodal attachments found in this message.
    pub attachments: Vec<PendingAttachment>,
}

/// Extract text and multimodal attachments from an OpenAI `message.content` JSON value.
/// Supports `text`, `input_text`, `image_url`, `input_image`, `file`, and `input_file`.
pub fn extract_openai_content(val: &Value) -> Result<ExtractedMessageContent, MultimodalError> {
    match val {
        Value::Null => Ok(ExtractedMessageContent::default()),
        Value::String(s) => Ok(ExtractedMessageContent {
            text: s.clone(),
            attachments: Vec::new(),
        }),
        Value::Array(items) => {
            let mut texts = Vec::new();
            let mut attachments = Vec::new();
            for item in items {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" | "input_text" => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            texts.push(t.to_string());
                        }
                    }
                    "image_url" | "input_image" => {
                        let url_val = item.get("image_url").unwrap_or(&Value::Null);
                        let raw_url = match url_val {
                            Value::String(s) => Some(s.as_str()),
                            Value::Object(map) => map.get("url").and_then(Value::as_str),
                            _ => item.get("url").and_then(Value::as_str),
                        }
                        .ok_or_else(|| {
                            MultimodalError::InvalidPayload(
                                "OpenAI image_url 块缺少有效的 url 字段".into(),
                            )
                        })?;
                        let (mime, b64) = parse_data_url(raw_url)?;
                        attachments.push(PendingAttachment {
                            filename: item
                                .get("filename")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            mime_type: mime,
                            data: PendingData::Base64(b64),
                        });
                    }
                    "file" | "input_file" => {
                        let file_obj = item
                            .get("file")
                            .and_then(Value::as_object)
                            .or_else(|| item.as_object());
                        let Some(obj) = file_obj else {
                            return Err(MultimodalError::InvalidPayload(
                                "OpenAI file 块格式错误".into(),
                            ));
                        };
                        if let Some(file_url) = obj.get("file_url").and_then(Value::as_str) {
                            if !file_url.trim().is_empty() {
                                return Err(MultimodalError::ExternalUrlNotSupported(
                                    "不支持通过 file_url 外链下载文档，请改用 base64 file_data 传入".into(),
                                ));
                            }
                        }
                        let filename = obj
                            .get("filename")
                            .and_then(Value::as_str)
                            .or_else(|| item.get("filename").and_then(Value::as_str))
                            .map(str::to_string);
                        let explicit_mime = obj
                            .get("mime_type")
                            .or_else(|| obj.get("media_type"))
                            .and_then(Value::as_str);

                        let Some(raw_data) = obj
                            .get("file_data")
                            .or_else(|| obj.get("data"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            if obj.get("file_id").and_then(Value::as_str).is_some() {
                                return Err(MultimodalError::InvalidPayload(
                                    "不支持远程 file_id 引用文件，请使用 base64 file_data 传入".into(),
                                ));
                            }
                            return Err(MultimodalError::InvalidPayload(
                                "OpenAI file 块缺少 file_data base64 数据".into(),
                            ));
                        };

                        let (mime, b64) = if raw_data.to_ascii_lowercase().starts_with("data:")
                            || looks_like_external_url(raw_data)
                        {
                            parse_data_url(raw_data)?
                        } else {
                            let inferred = explicit_mime
                                .or_else(|| filename.as_deref().and_then(infer_mime_from_filename))
                                .ok_or_else(|| {
                                    MultimodalError::UnsupportedMediaType(
                                        "OpenAI file 块为纯 base64 且缺少可识别的 mime_type 或 filename 扩展名".into(),
                                    )
                                })?;
                            (inferred.to_string(), raw_data.to_string())
                        };

                        attachments.push(PendingAttachment {
                            filename,
                            mime_type: mime,
                            data: PendingData::Base64(b64),
                        });
                    }
                    _ => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            texts.push(t.to_string());
                        }
                    }
                }
            }
            Ok(ExtractedMessageContent {
                text: texts.join("\n"),
                attachments,
            })
        }
        _ => Ok(ExtractedMessageContent::default()),
    }
}

/// Extract text and multimodal attachments from an Anthropic `message.content` JSON value.
/// Supports `text`, `image` (base64), `document` (base64 & text), `tool_use`, and nested `tool_result`.
pub fn extract_anthropic_content(val: &Value) -> Result<ExtractedMessageContent, MultimodalError> {
    match val {
        Value::Null => Ok(ExtractedMessageContent::default()),
        Value::String(s) => Ok(ExtractedMessageContent {
            text: s.clone(),
            attachments: Vec::new(),
        }),
        Value::Array(items) => {
            let mut texts = Vec::new();
            let mut attachments = Vec::new();
            for item in items {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            texts.push(t.to_string());
                        }
                    }
                    "image" => {
                        let source = item.get("source").and_then(Value::as_object).ok_or_else(|| {
                            MultimodalError::InvalidPayload(
                                "Anthropic image 块缺少 source 对象".into(),
                            )
                        })?;
                        let src_type = source.get("type").and_then(Value::as_str).unwrap_or("");
                        match src_type {
                            "url" => {
                                return Err(MultimodalError::ExternalUrlNotSupported(
                                    "不支持 Anthropic image source.type=\"url\" 外链拉图，请改用 source.type=\"base64\"".into(),
                                ));
                            }
                            "base64" => {
                                let media_type = source
                                    .get("media_type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let data = source
                                    .get("data")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if media_type.is_empty() || data.trim().is_empty() {
                                    return Err(MultimodalError::InvalidPayload(
                                        "Anthropic image base64 source 缺少 media_type 或 data".into(),
                                    ));
                                }
                                attachments.push(PendingAttachment {
                                    filename: item
                                        .get("title")
                                        .and_then(Value::as_str)
                                        .map(str::to_string),
                                    mime_type: media_type.to_string(),
                                    data: PendingData::Base64(data.to_string()),
                                });
                            }
                            other => {
                                return Err(MultimodalError::InvalidPayload(format!(
                                    "不支持的 Anthropic image source.type: '{other}'（仅支持 base64）"
                                )));
                            }
                        }
                    }
                    "document" => {
                        let source = item.get("source").and_then(Value::as_object).ok_or_else(|| {
                            MultimodalError::InvalidPayload(
                                "Anthropic document 块缺少 source 对象".into(),
                            )
                        })?;
                        let title = item
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let src_type = source.get("type").and_then(Value::as_str).unwrap_or("");
                        match src_type {
                            "url" => {
                                return Err(MultimodalError::ExternalUrlNotSupported(
                                    "不支持 Anthropic document source.type=\"url\" 外链下载，请改用 base64 或 text".into(),
                                ));
                            }
                            "base64" => {
                                let media_type = source
                                    .get("media_type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let data = source
                                    .get("data")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if media_type.is_empty() || data.trim().is_empty() {
                                    return Err(MultimodalError::InvalidPayload(
                                        "Anthropic document base64 source 缺少 media_type 或 data".into(),
                                    ));
                                }
                                attachments.push(PendingAttachment {
                                    filename: title,
                                    mime_type: media_type.to_string(),
                                    data: PendingData::Base64(data.to_string()),
                                });
                            }
                            "text" => {
                                let media_type = source
                                    .get("media_type")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or("text/plain");
                                let data = source
                                    .get("data")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if data.is_empty() {
                                    return Err(MultimodalError::InvalidPayload(
                                        "Anthropic document text source 内容为空".into(),
                                    ));
                                }
                                attachments.push(PendingAttachment {
                                    filename: title,
                                    mime_type: media_type.to_string(),
                                    data: PendingData::PlainUtf8(data.to_string()),
                                });
                            }
                            other => {
                                return Err(MultimodalError::InvalidPayload(format!(
                                    "不支持的 Anthropic document source.type: '{other}'（仅支持 base64 或 text）"
                                )));
                            }
                        }
                    }
                    "tool_result" => {
                        let id = item.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                        let inner = match item.get("content") {
                            Some(v) => extract_anthropic_content(v)?,
                            None => ExtractedMessageContent::default(),
                        };
                        attachments.extend(inner.attachments);
                        texts.push(format!("[Tool Result {id}]\n{}", inner.text));
                    }
                    "tool_use" => {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        let input = item
                            .get("input")
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({}));
                        texts.push(format!("[Assistant Tool Call {name}] {input}"));
                    }
                    _ => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            texts.push(t.to_string());
                        }
                    }
                }
            }
            Ok(ExtractedMessageContent {
                text: texts.join("\n"),
                attachments,
            })
        }
        _ => Ok(ExtractedMessageContent::default()),
    }
}

/// Validate, decode, and write a batch of pending attachments into a per-request temp directory.
/// If any item fails validation or IO, the entire temp directory is dropped immediately with zero residue.
pub fn materialize_attachments(
    pending: &[PendingAttachment],
) -> Result<AttachmentBatch, MultimodalError> {
    if pending.is_empty() {
        return Ok(AttachmentBatch::default());
    }
    if pending.len() > MAX_ATTACHMENT_COUNT {
        return Err(MultimodalError::TooManyAttachments {
            max: MAX_ATTACHMENT_COUNT,
        });
    }

    let dir = std::env::temp_dir().join(format!("gemini-bridge-mm-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&dir).map_err(|e| MultimodalError::IoError(e.to_string()))?;
    let guard = Arc::new(TempAttachmentDir { dir: dir.clone() });

    let mut total_bytes: usize = 0;
    let mut materialized = Vec::with_capacity(pending.len());

    for (idx, item) in pending.iter().enumerate() {
        let (canonical_mime, ext) = normalize_and_validate_mime(&item.mime_type)?;
        let bytes = match &item.data {
            PendingData::Base64(raw) => {
                decode_base64_strict(raw, MAX_SINGLE_ATTACHMENT_BYTES)?
            }
            PendingData::PlainUtf8(text) => {
                let b = text.as_bytes();
                if b.len() > MAX_SINGLE_ATTACHMENT_BYTES {
                    return Err(MultimodalError::PayloadTooLarge(format!(
                        "单个文档附件大小超出上限（{:.2} MB，最大允许 {:.0} MB）",
                        b.len() as f64 / (1024.0 * 1024.0),
                        MAX_SINGLE_ATTACHMENT_BYTES as f64 / (1024.0 * 1024.0)
                    )));
                }
                b.to_vec()
            }
        };

        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > MAX_TOTAL_ATTACHMENT_BYTES {
            return Err(MultimodalError::PayloadTooLarge(format!(
                "单次请求附件总大小超出上限（最大允许 {:.0} MB）",
                MAX_TOTAL_ATTACHMENT_BYTES as f64 / (1024.0 * 1024.0)
            )));
        }

        validate_magic_bytes(canonical_mime, &bytes)?;

        let fallback = if canonical_mime.starts_with("image/") {
            format!("image_{}", idx + 1)
        } else {
            format!("doc_{}", idx + 1)
        };
        let stem = sanitize_filename_stem(item.filename.as_deref(), &fallback);
        let safe_filename = format!("{:02}_{}.{}", idx + 1, stem, ext);
        let target_path = dir.join(&safe_filename);

        fs::write(&target_path, &bytes).map_err(|e| MultimodalError::IoError(e.to_string()))?;

        materialized.push(MaterializedAttachment {
            filename: safe_filename,
            mime_type: canonical_mime.to_string(),
            size_bytes: bytes.len(),
            content_fingerprint: compute_content_fingerprint(&bytes),
            path: target_path,
        });
    }

    Ok(AttachmentBatch {
        guard: Some(guard),
        items: materialized,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Minimal valid 1x1 PNG (67 bytes)
    const SAMPLE_PNG_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    // Minimal valid PDF header ("%PDF-1.4\n%%EOF\n")
    const SAMPLE_PDF_B64: &str = "JVBERi0xLjQKJSUlRU9GCg==";
    // Minimal valid JPEG header (FF D8 FF E0 00 10 JFIF)
    const SAMPLE_JPEG_B64: &str = "/9j/4AAQSkZJRg==";

    #[test]
    fn parses_openai_image_and_file_and_cleans_up_on_drop() {
        let content = json!([
            { "type": "text", "text": "请描述这张图和PDF" },
            { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{SAMPLE_PNG_B64}") } },
            { "type": "file", "file": { "filename": "../../evil\\report.pdf", "file_data": format!("data:application/pdf;base64,{SAMPLE_PDF_B64}") } }
        ]);
        let extracted = extract_openai_content(&content).unwrap();
        assert_eq!(extracted.text, "请描述这张图和PDF");
        assert_eq!(extracted.attachments.len(), 2);

        let batch = materialize_attachments(&extracted.attachments).unwrap();
        assert_eq!(batch.len(), 2);
        let dir = batch.dir_path().unwrap().to_path_buf();
        assert!(dir.exists());
        assert_eq!(batch.items[0].mime_type, "image/png");
        assert!(batch.items[0].path.exists());
        assert_eq!(batch.items[1].mime_type, "application/pdf");
        assert!(batch.items[1].filename.ends_with("_report.pdf"));
        assert!(!batch.items[1].filename.contains(".."));
        assert!(batch.items[1].path.exists());

        // Tail subset keeps directory alive even after original batch is dropped
        let tail = batch.tail_subset(1);
        drop(batch);
        assert!(dir.exists());
        assert_eq!(tail.len(), 1);
        assert!(tail.items[0].path.exists());

        // Once last handle drops, temp directory is completely deleted
        drop(tail);
        assert!(!dir.exists());
    }

    #[test]
    fn parses_anthropic_image_document_and_nested_tool_result() {
        let content = json!([
            { "type": "text", "text": "分析截图与说明" },
            { "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": SAMPLE_JPEG_B64 } },
            { "type": "document", "title": "notes.txt", "source": { "type": "text", "media_type": "text/plain", "data": "Hello multimodal world" } },
            { "type": "tool_result", "tool_use_id": "toolu_1", "content": [
                { "type": "text", "text": "screen captured" },
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": SAMPLE_PNG_B64 } }
            ]}
        ]);
        let extracted = extract_anthropic_content(&content).unwrap();
        assert!(extracted.text.contains("分析截图与说明"));
        assert!(extracted.text.contains("[Tool Result toolu_1]"));
        assert_eq!(extracted.attachments.len(), 3);

        let batch = materialize_attachments(&extracted.attachments).unwrap();
        assert_eq!(batch.len(), 3);
        assert_eq!(batch.items[0].mime_type, "image/jpeg");
        assert_eq!(batch.items[1].mime_type, "text/plain");
        assert_eq!(batch.items[2].mime_type, "image/png");
        let dir = batch.dir_path().unwrap().to_path_buf();
        drop(batch);
        assert!(!dir.exists());
    }

    #[test]
    fn rejects_external_urls_on_both_protocols() {
        let oai_ext = json!([
            { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } }
        ]);
        let err = extract_openai_content(&oai_ext).unwrap_err();
        assert_eq!(err.status_code(), 400);
        assert_eq!(err.error_code(), "EXTERNAL_URL_NOT_SUPPORTED");

        let oai_file_ext = json!([
            { "type": "file", "file": { "filename": "a.pdf", "file_url": "https://example.com/a.pdf" } }
        ]);
        let err = extract_openai_content(&oai_file_ext).unwrap_err();
        assert_eq!(err.error_code(), "EXTERNAL_URL_NOT_SUPPORTED");

        let anth_img_url = json!([
            { "type": "image", "source": { "type": "url", "url": "https://example.com/a.png" } }
        ]);
        let err = extract_anthropic_content(&anth_img_url).unwrap_err();
        assert_eq!(err.error_code(), "EXTERNAL_URL_NOT_SUPPORTED");

        let anth_doc_url = json!([
            { "type": "document", "source": { "type": "url", "url": "https://example.com/a.pdf" } }
        ]);
        let err = extract_anthropic_content(&anth_doc_url).unwrap_err();
        assert_eq!(err.error_code(), "EXTERNAL_URL_NOT_SUPPORTED");
    }

    #[test]
    fn rejects_invalid_mime_magic_base64_and_limits_without_temp_residue() {
        // Unsupported MIME
        let bad_mime = vec![PendingAttachment {
            filename: Some("malware.exe".into()),
            mime_type: "application/x-msdownload".into(),
            data: PendingData::Base64("TVqQAAMAAAA=".into()),
        }];
        let err = materialize_attachments(&bad_mime).unwrap_err();
        assert_eq!(err.status_code(), 400);
        assert_eq!(err.error_code(), "UNSUPPORTED_MEDIA_TYPE");

        // Spoofed magic bytes (plain text claiming to be PNG)
        let spoofed = vec![PendingAttachment {
            filename: Some("fake.png".into()),
            mime_type: "image/png".into(),
            data: PendingData::Base64("aGVsbG8gd29ybGQ=".into()),
        }];
        let err = materialize_attachments(&spoofed).unwrap_err();
        assert_eq!(err.status_code(), 400);
        assert_eq!(err.error_code(), "INVALID_FILE_CONTENT");

        // Invalid base64
        let bad_b64 = vec![PendingAttachment {
            filename: Some("bad.png".into()),
            mime_type: "image/png".into(),
            data: PendingData::Base64("!!!not_base64!!!".into()),
        }];
        let err = materialize_attachments(&bad_b64).unwrap_err();
        assert_eq!(err.status_code(), 400);
        assert_eq!(err.error_code(), "INVALID_BASE64");

        // Too many attachments (> 10)
        let too_many: Vec<PendingAttachment> = (0..11)
            .map(|i| PendingAttachment {
                filename: Some(format!("p{i}.png")),
                mime_type: "image/png".into(),
                data: PendingData::Base64(SAMPLE_PNG_B64.into()),
            })
            .collect();
        let err = materialize_attachments(&too_many).unwrap_err();
        assert_eq!(err.status_code(), 400);
        assert_eq!(err.error_code(), "TOO_MANY_ATTACHMENTS");

        // Oversized single attachment (> 20MB)
        let huge_text = "A".repeat(MAX_SINGLE_ATTACHMENT_BYTES + 1);
        let too_big = vec![PendingAttachment {
            filename: Some("huge.txt".into()),
            mime_type: "text/plain".into(),
            data: PendingData::PlainUtf8(huge_text),
        }];
        let err = materialize_attachments(&too_big).unwrap_err();
        assert_eq!(err.status_code(), 413);
        assert_eq!(err.error_code(), "ATTACHMENT_TOO_LARGE");

        // Second attachment failing cleans up first attachment's directory immediately
        let mixed = vec![
            PendingAttachment {
                filename: Some("ok.png".into()),
                mime_type: "image/png".into(),
                data: PendingData::Base64(SAMPLE_PNG_B64.into()),
            },
            PendingAttachment {
                filename: Some("bad.pdf".into()),
                mime_type: "application/pdf".into(),
                data: PendingData::Base64("aGVsbG8=".into()),
            },
        ];
        assert!(materialize_attachments(&mixed).is_err());
    }
}
