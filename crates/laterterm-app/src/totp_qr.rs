//! TOTP 二维码：剪贴板识别与 otpauth 回显。
//!
//! - 识别：arboard 读剪贴板图片（跨平台：macOS / Windows / X11+Wayland）→
//!   rqrr 全图扫所有 QR 码 → 返回全部解码文本，由调用方筛 otpauth/密钥形态；
//!   读图与解码都是纯 CPU，调用方放后台线程（剪贴板会话在 Linux 上不便宜）。
//! - 回显：qrcodegen 零依赖出像素矩阵 → image 编 PNG 字节 → gpui
//!   `Image::from_bytes` + `img()` 渲染（同 branding.rs 的内存 PNG 口径）。
//!
//! 两条链共享一个往返单测：生成 → 解码 → 原文比对，防两端格式漂移。

use anyhow::Context as _;
use image::{GrayImage, Luma};

/// 从 RGBA8 像素里解出全部二维码文本（多码场景由调用方筛选/列举）。
/// rqrr 只吃灰度图：RGBA → luma 一步（0.30/0.59/0.11 加权）。
pub(crate) fn decode_qr_texts(rgba: &[u8], width: u32, height: u32) -> Vec<String> {
    let Some(image) = GrayImage::from_raw(width, height, rgba_to_luma(rgba)) else {
        return Vec::new();
    };
    let mut prepared = rqrr::PreparedImage::prepare(image);
    prepared
        .detect_grids()
        .iter()
        .filter_map(|grid| grid.decode().ok().map(|(_, text)| text))
        .collect()
}

/// RGBA8 → 灰度字节（与 image crate 的 luma 加权一致，自写免整图转换开销）。
fn rgba_to_luma(rgba: &[u8]) -> Vec<u8> {
    rgba.chunks_exact(4)
        .map(|px| (0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32) as u8)
        .collect()
}

/// 读剪贴板图片并解出「疑似动态码载体」的文本：otpauth:// 链接优先，其次
/// 纯 base32 串（用户只截密钥本身也能用）。都不命中返回 None（由调用方给
/// 「没找到二维码/内容不是动态码」口径的提示）。
pub(crate) fn clipboard_qr_texts() -> anyhow::Result<Vec<String>> {
    let image = arboard::Clipboard::new()
        .context("打开剪贴板失败")?
        .get_image()
        .context("剪贴板里没有图片")?;
    let texts = decode_qr_texts(&image.bytes, image.width as u32, image.height as u32);
    Ok(keep_totp_carriers(texts))
}

/// 动态码载体筛选：otpauth 链接或裸 base32 密钥，其余二维码（网址/名片等）
/// 不混进候选。
fn keep_totp_carriers(texts: Vec<String>) -> Vec<String> {
    texts
        .into_iter()
        .filter(|text| {
            let trimmed = text.trim();
            trimmed.starts_with("otpauth://") || is_base32_secret(trimmed)
        })
        .collect()
}

/// 主屏截图 → RGBA 字节（macOS）：CGDisplay::image 画进 RGBA 位图上下文再
/// 读字节。屏幕录制 TCC 未授权时系统不报错、只回「其它窗口被挖空」的图——
/// 识别不到码时的权限引导由调用方文案承担。
#[cfg(target_os = "macos")]
pub(crate) fn screen_qr_texts() -> anyhow::Result<Vec<String>> {
    use core_graphics::color_space::CGColorSpace;
    use core_graphics::context::CGContext;
    use core_graphics::display::CGDisplay;
    use core_graphics::geometry::{CGPoint, CGRect, CGSize};

    let display = CGDisplay::main();
    let image = display.image().context("截取主屏失败")?;
    let (width, height) = (image.width(), image.height());
    let space = CGColorSpace::create_device_rgb();
    let mut context = CGContext::create_bitmap_context(
        None,
        width,
        height,
        8,
        width * 4,
        &space,
        core_graphics::base::kCGImageAlphaPremultipliedLast,
    );
    context.draw_image(
        CGRect::new(
            &CGPoint::new(0.0, 0.0),
            &CGSize::new(width as f64, height as f64),
        ),
        &image,
    );
    let rgba = context.data().to_vec();
    let texts = decode_qr_texts(&rgba, width as u32, height as u32);
    Ok(keep_totp_carriers(texts))
}

/// 是否疑似裸 base32 密钥（A-Z2-7、允许 = 填充与空白分隔；长度 16 起步，
/// RFC 4226 最小密钥 10 字节 ≈ 16 字符）。
pub(crate) fn is_base32_secret(text: &str) -> bool {
    let compact: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    let body = compact.trim_end_matches('=');
    body.len() >= 16
        && body
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() && !"0189ilIoO".contains(ch))
}

/// 条目 → otpauth://totp 链接（label 用条目名；issuer 同名便于验证器分桶）。
pub(crate) fn otpauth_uri(
    name: &str,
    secret_b32: &str,
    algorithm: laterterm_config::TotpAlgorithm,
    digits: u32,
    period: u64,
) -> String {
    let label = uri_component(name);
    let mut uri = format!("otpauth://totp/{label}?secret={secret_b32}&issuer={label}");
    // 默认参数（SHA1/6/30）不写——验证器兼容口径，链接越短越好扫。
    if !matches!(algorithm, laterterm_config::TotpAlgorithm::Sha1) {
        uri.push_str(&format!("&algorithm={}", algorithm.label()));
    }
    if digits != 6 {
        uri.push_str(&format!("&digits={digits}"));
    }
    if period != 30 {
        uri.push_str(&format!("&period={period}"));
    }
    uri
}

/// 二维码 PNG 字节：quiet zone 4 模块（规范要求）+ 每模块 8px，白底黑点。
pub(crate) fn otpauth_png(uri: &str) -> anyhow::Result<Vec<u8>> {
    let code = qrcodegen::QrCode::encode_text(uri, qrcodegen::QrCodeEcc::Medium)
        .context("链接过长，无法生成二维码")?;
    let quiet: i32 = 4;
    let scale: i32 = 8;
    let size = (code.size() + quiet * 2) * scale;
    let mut canvas = GrayImage::new(size as u32, size as u32);
    for y in 0..size {
        for x in 0..size {
            // 反相：黑点即二维码模块（luma 0），其余留白（255）。
            let module_x = (x / scale) - quiet;
            let module_y = (y / scale) - quiet;
            let dark = code.get_module(module_x, module_y);
            canvas.put_pixel(x as u32, y as u32, Luma([if dark { 0 } else { 255 }]));
        }
    }
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageLuma8(canvas)
        .write_to(&mut png, image::ImageFormat::Png)
        .context("PNG 编码失败")?;
    Ok(png.into_inner())
}

/// URI 组件转义（otpauth label 段）：非保留字符直通，其余按 %XX 字节展开。
fn uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// otpauth 链接 → 条目名称（label 段）：`otpauth://totp/jump-server?…` 取
/// `jump-server`；验证器的 `Issuer:Account` 惯例剥前缀取账户段；percent
/// 解码还原转义。非 otpauth 链接/空 label 返回 None（调用方保持原值）。
pub(crate) fn otpauth_label(text: &str) -> Option<String> {
    let rest = text.trim().strip_prefix("otpauth://")?;
    // path 段：scheme://type/label?query —— 第一个 '/' 后、'?' 前。
    let after_type = rest.split_once('/')?.1;
    let decoded = percent_decode(after_type.split('?').next().unwrap_or(""));
    let label = decoded.trim();
    if label.is_empty() {
        return None;
    }
    Some(match label.split_once(':') {
        Some((_issuer, account)) => account.trim().to_string(),
        None => label.to_owned(),
    })
}

/// %XX percent 解码；非法序列原样保留（链接是外部输入，不 panic）。
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[index + 1..index + 3], 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成 → 解码往返：链接原样回来（两端格式漂移回归）。
    #[test]
    fn otpauth_png_roundtrips_through_decoder() {
        let uri = otpauth_uri(
            "jump-server",
            "JBSWY3DPEHPK3PXP",
            laterterm_config::TotpAlgorithm::Sha1,
            6,
            30,
        );
        assert_eq!(
            uri,
            "otpauth://totp/jump-server?secret=JBSWY3DPEHPK3PXP&issuer=jump-server"
        );
        let png = otpauth_png(&uri).expect("生成 PNG");
        // 解码链吃 RGBA：PNG → RGBA8 再过 decode_qr_texts（模拟剪贴板喂法）。
        let rgba = image::load_from_memory(&png)
            .expect("PNG 可解码")
            .to_rgba8();
        let texts = decode_qr_texts(rgba.as_raw(), rgba.width(), rgba.height());
        assert_eq!(texts, vec![uri.clone()]);
        // otpauth 载体会被 clipboard_qr_texts 的筛选口径放行
        assert!(
            texts
                .iter()
                .any(|text| text.trim().starts_with("otpauth://"))
        );
    }

    /// 非默认参数全部写进链接；uri_component 转义空格与中文。
    #[test]
    fn otpauth_uri_carries_nondefault_params_and_escapes() {
        let uri = otpauth_uri(
            "Prod Box",
            "GEZDGNBVGY3TQOJQ",
            laterterm_config::TotpAlgorithm::Sha256,
            8,
            60,
        );
        assert!(uri.contains("algorithm=SHA256"));
        assert!(uri.contains("digits=8"));
        assert!(uri.contains("period=60"));
        assert!(uri.starts_with("otpauth://totp/Prod%20Box?"));
    }

    /// 裸 base32 识别：标准串命中、带空白/填充命中、数字混淆形态排除。
    #[test]
    fn is_base32_secret_filters_shapes() {
        assert!(is_base32_secret("JBSWY3DPEHPK3PXP"));
        assert!(is_base32_secret("jbsw y3dp ehpk 3pxp"));
        assert!(is_base32_secret("JBSWY3DPEHPK3PXP===="));
        assert!(!is_base32_secret("otpauth://totp/x"), "链接不算裸密钥");
        assert!(!is_base32_secret("hello world 1234"));
        assert!(!is_base32_secret("0O1lIi89"));
    }

    /// otpauth 链接 → 名称：裸 label 直取（截图识别场景）、Issuer:Account
    /// 剥前缀、percent 转义还原、非链接/空 label 返回 None。
    #[test]
    fn otpauth_label_parses_path_segment() {
        assert_eq!(
            otpauth_label("otpauth://totp/jump-server?secret=2VH4L5KVHOSBBWLZNJTLV7A"),
            Some("jump-server".into())
        );
        assert_eq!(
            otpauth_label("otpauth://totp/Example:alice@example.com?issuer=Example"),
            Some("alice@example.com".into()),
            "Issuer:Account 惯例剥前缀"
        );
        assert_eq!(
            otpauth_label("otpauth://totp/Prod%20Box?secret=JBSW"),
            Some("Prod Box".into()),
            "percent 转义还原"
        );
        assert_eq!(
            otpauth_label("JBSWY3DPEHPK3PXP"),
            None,
            "裸密钥不是链接，名称不自动填"
        );
        assert_eq!(otpauth_label("otpauth://totp/?secret=X"), None, "空 label");
        // 非法 % 序列原样保留，不 panic
        assert_eq!(otpauth_label("otpauth://totp/a%2zb"), Some("a%2zb".into()));
    }
}
