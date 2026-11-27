use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
#[cfg(target_arch = "wasm32")]
use qrcode::render::svg;
#[cfg(target_arch = "wasm32")]
use qrcode::QrCode;

const PREFIX: &str = "SVW1:";

#[cfg(target_arch = "wasm32")]
pub fn encode_signal(raw: &str) -> String {
    let compressed = lz4_flex::compress_prepend_size(raw.as_bytes());
    format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(compressed))
}

pub fn decode_signal(token: &str) -> Result<String, String> {
    let trimmed = token.trim();
    let body = trimmed.strip_prefix(PREFIX).unwrap_or(trimmed);
    if body.starts_with('{') {
        return Ok(body.to_string());
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(body)
        .map_err(|e| format!("invalid base64 token: {e}"))?;
    let raw = lz4_flex::decompress_size_prepended(&bytes)
        .map_err(|e| format!("decompress failed: {e}"))?;
    String::from_utf8(raw).map_err(|e| format!("utf8 error: {e}"))
}

#[cfg(target_arch = "wasm32")]
pub fn render_qr_svg(content: &str) -> Option<String> {
    let code = QrCode::new(content.as_bytes()).ok()?;
    let svg_xml = code
        .render::<svg::Color>()
        .min_dimensions(200, 200)
        .dark_color(svg::Color("#0b0f14"))
        .light_color(svg::Color("#ffffff"))
        .build();
    Some(svg_xml)
}
