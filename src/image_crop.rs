//! 이미지 자르기(ADR-0059): 사진의 EXIF 방향을 따라 풀고, 고른 영역을 잘라 다시 쓰고, 매직 크롭으로
//! 글 사이의 삽화 자리를 찾는다.
//!
//! 좌표는 모두 방향을 따라 돌린 이미지의 픽셀이다. 화면에 보이는 모습과 잘린 결과가 같다.
//!
//! 매직 크롭은 기기 안에서만 계산한다(네트워크·모델 파일 없음).
//! 1. 찾을 범위를 잘라 줄이고, OCR(`crate::ocr`)로 글자 줄 자리를 얻어 지운다. 본문·캡션·쪽 번호가 빠진다.
//! 2. 종이 색(가장 흔한 색)과 다른 픽셀을 내용으로 보고, 가까운 획을 이어 덩어리로 묶는다.
//! 3. 글 한 줄 높이의 덩어리(OCR이 놓친 글), 가는 선(괘선·쪽 테두리), 잡티를 버리고 가장 큰 덩어리를 고른다.
//!    그 가까이의 다른 덩어리는 같은 삽화의 조각으로 보고 합친다.
//! 4. 줄인 이미지에서 찾은 자리 안팎을 원본 해상도로 다시 보고, 내용이 있는 행·열까지 딱 맞게 줄인다.

use image::{DynamicImage, GenericImageView as _, RgbImage};
use std::path::Path;

/// 이미지 안의 직사각형(픽셀).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl CropRect {
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// `width × height` 이미지 전체.
    pub fn full(width: u32, height: u32) -> Self {
        Self::new(0, 0, width, height)
    }

    pub fn right(&self) -> u32 {
        self.x + self.width
    }

    pub fn bottom(&self) -> u32 {
        self.y + self.height
    }

    /// `width × height` 이미지 안으로 줄인다. 겹치지 않으면 `None`.
    pub fn clamp(self, width: u32, height: u32) -> Option<Self> {
        let x = self.x.min(width);
        let y = self.y.min(height);
        let right = self.right().min(width);
        let bottom = self.bottom().min(height);
        (right > x && bottom > y).then(|| Self::new(x, y, right - x, bottom - y))
    }
}

/// 자를 수 있는 이미지인지(확장자). 움직이는 GIF와 벡터(SVG)는 자르면 원래 모습을 잃는다.
pub fn is_croppable(path: &Path) -> bool {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .is_some_and(|ext| matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp"))
}

/// 이미지를 풀어 EXIF 방향대로 돌린다.
pub fn decode_oriented(path: &Path) -> Option<DynamicImage> {
    use image::ImageDecoder as _;
    let mut decoder = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok();
    let mut decoded = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orientation) = orientation {
        decoded.apply_orientation(orientation);
    }
    Some(decoded)
}

/// JPEG로 다시 쓸 때의 품질.
const JPEG_QUALITY: u8 = 92;

/// `image`에서 `rect`를 잘라 다시 쓴다. JPEG 원본은 JPEG로, 그 밖(PNG·WebP)은 PNG로 쓴다.
/// (바이트, 확장자)
pub fn crop_bytes(
    image: &DynamicImage,
    rect: CropRect,
    source: &Path,
) -> Result<(Vec<u8>, &'static str), String> {
    let rect = rect
        .clamp(image.width(), image.height())
        .ok_or_else(|| "empty crop".to_string())?;
    let cropped = image.crop_imm(rect.x, rect.y, rect.width, rect.height);
    let jpeg = source
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .is_some_and(|ext| ext == "jpg" || ext == "jpeg");
    let mut bytes = Vec::new();
    if jpeg {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY)
            .encode_image(&cropped.into_rgb8())
            .map_err(|err| err.to_string())?;
        Ok((bytes, "jpg"))
    } else {
        cropped
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .map_err(|err| err.to_string())?;
        Ok((bytes, "png"))
    }
}

/// 글자 줄 자리. 좌표는 찾는 범위 이미지에 대한 비율(0~1)이고 원점은 왼쪽 위다(OCR `Line`과 같다).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextBox {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

/// OCR에 넘기는 범위 이미지의 긴 변(px). 작은 글자도 읽힐 만큼 크게 둔다.
const OCR_SIDE: u32 = 2000;

/// 덩어리를 찾는 이미지의 긴 변(px). 삽화 자리를 찾기에 충분하고 빠르다.
const DETECT_SIDE: u32 = 800;

/// `image`의 `range`(없으면 전체)에서 삽화 자리를 찾는다. 글자 줄은 OCR로 찾는다. 오래 걸리므로
/// 백그라운드에서 부른다.
pub fn magic_crop(image: &DynamicImage, range: Option<CropRect>) -> Option<CropRect> {
    find_illustration(image, range, ocr_text_boxes)
}

/// 운영체제 OCR로 글자 줄 자리를 찾는다. OCR은 파일을 읽으므로 잠시 PNG로 써서 넘긴다.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn ocr_text_boxes(image: &RgbImage) -> Vec<TextBox> {
    let path = std::env::temp_dir().join(format!("hanji-crop-{}.png", ulid::Ulid::generate()));
    if image
        .save_with_format(&path, image::ImageFormat::Png)
        .is_err()
    {
        return Vec::new();
    }
    let lines = crate::ocr::recognize(&path).unwrap_or_default();
    std::fs::remove_file(&path).ok();
    lines
        .into_iter()
        .filter(|line| !line.text.trim().is_empty())
        .map(|line| TextBox {
            left: line.left,
            top: line.top,
            width: line.width,
            height: line.height,
        })
        .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn ocr_text_boxes(_: &RgbImage) -> Vec<TextBox> {
    Vec::new()
}

/// [`magic_crop`]의 본체. 글자 줄 찾기(`text_boxes`)를 바꿔 끼울 수 있다(테스트).
fn find_illustration(
    image: &DynamicImage,
    range: Option<CropRect>,
    text_boxes: impl FnOnce(&RgbImage) -> Vec<TextBox>,
) -> Option<CropRect> {
    let (width, height) = image.dimensions();
    let range = range
        .unwrap_or(CropRect::full(width, height))
        .clamp(width, height)?;
    let region = image.crop_imm(range.x, range.y, range.width, range.height);
    let ocr = shrink(&region, OCR_SIDE).into_rgb8();
    let text = text_boxes(&ocr);
    let detect = shrink(&region, DETECT_SIDE).into_rgb8();
    let (found, paper) = detect_illustration(&detect, &text)?;
    // 줄인 좌표를 원본 범위 좌표로 되돌린다. 줄이면서 흐려진 가장자리만큼 넓혀 두고, 아래에서 원본으로 다시 줄인다.
    let sx = f64::from(range.width) / f64::from(detect.width());
    let sy = f64::from(range.height) / f64::from(detect.height());
    let slack = 2.0;
    let left = ((f64::from(found.x) - slack) * sx).floor().max(0.0) as u32;
    let top = ((f64::from(found.y) - slack) * sy).floor().max(0.0) as u32;
    let right = (((f64::from(found.right()) + slack) * sx).ceil() as u32).min(range.width);
    let bottom = (((f64::from(found.bottom()) + slack) * sy).ceil() as u32).min(range.height);
    let coarse = CropRect::new(
        left,
        top,
        right.saturating_sub(left).max(1),
        bottom.saturating_sub(top).max(1),
    );
    let fitted = fit_to_ink(&region, coarse, paper, &text).unwrap_or(coarse);
    Some(CropRect::new(
        range.x + fitted.x,
        range.y + fitted.y,
        fitted.width,
        fitted.height,
    ))
}

/// 자리 맞춘 뒤 남길 여백(원본 px). 안티에일리어싱된 옷은 가장자리가 잘리지 않을 만큼.
const FIT_PADDING: u32 = 2;

/// `region`의 `coarse` 안에서 글자 줄(`text`)을 뺀 내용 픽셀이 있는 행·열까지 줄인다(원본 해상도).
/// 행·열에 내용 픽셀이 조금뿐이면(잡티) 빈 것으로 본다. 내용이 없으면 `None`.
fn fit_to_ink(
    region: &DynamicImage,
    coarse: CropRect,
    paper: [u8; 3],
    text: &[TextBox],
) -> Option<CropRect> {
    let window = region
        .crop_imm(coarse.x, coarse.y, coarse.width, coarse.height)
        .into_rgb8();
    let (w, h) = (coarse.width as usize, coarse.height as usize);
    let mut ink: Vec<bool> = window
        .pixels()
        .map(|pixel| (0..3).any(|c| pixel.0[c].abs_diff(paper[c]) > INK_THRESHOLD))
        .collect();
    for b in text {
        let (left, top, right, bottom) = text_rect(b, region.width(), region.height());
        let left = left.saturating_sub(coarse.x as usize).min(w);
        let right = right.saturating_sub(coarse.x as usize).min(w);
        let top = top.saturating_sub(coarse.y as usize);
        let bottom = bottom.saturating_sub(coarse.y as usize).min(h);
        for y in top..bottom {
            ink[y * w + left..y * w + right.max(left)].fill(false);
        }
    }
    let mut rows = vec![0u32; h];
    let mut cols = vec![0u32; w];
    for y in 0..h {
        for x in 0..w {
            if ink[y * w + x] {
                rows[y] += 1;
                cols[x] += 1;
            }
        }
    }
    // 흰어진 잡티 몇 점은 내용으로 치지 않는다(행·열 길이의 1% 미만). 가는 테두리 선은 한 행에 많이 찍히므로 남는다.
    let row_min = (w as u32 / 100).max(3);
    let col_min = (h as u32 / 100).max(3);
    let first = |counts: &[u32], min: u32| counts.iter().position(|&n| n >= min);
    let last = |counts: &[u32], min: u32| counts.iter().rposition(|&n| n >= min);
    let (top, bottom) = (first(&rows, row_min)?, last(&rows, row_min)?);
    let (left, right) = (first(&cols, col_min)?, last(&cols, col_min)?);
    let left = (coarse.x + left as u32).saturating_sub(FIT_PADDING);
    let top = (coarse.y + top as u32).saturating_sub(FIT_PADDING);
    let right = (coarse.x + right as u32 + 1 + FIT_PADDING).min(region.width());
    let bottom = (coarse.y + bottom as u32 + 1 + FIT_PADDING).min(region.height());
    Some(CropRect::new(left, top, right - left, bottom - top))
}

/// 글자 줄을 지울 자리(`width × height` 이미지의 px, 왼·위·오른·아래). 획 끝·밑줄이 남지 않게
/// 줄 높이의 20%만큼 위아래로, 그 절반만큼 양옆으로 넓힌다.
fn text_rect(b: &TextBox, width: u32, height: u32) -> (usize, usize, usize, usize) {
    let (width, height) = (f64::from(width), f64::from(height));
    let margin = b.height * height * 0.2;
    let left = (b.left * width - margin * 0.5).floor().max(0.0) as usize;
    let top = (b.top * height - margin).floor().max(0.0) as usize;
    let right = ((b.left + b.width) * width + margin * 0.5).ceil().max(0.0) as usize;
    let bottom = ((b.top + b.height) * height + margin).ceil().max(0.0) as usize;
    (left, top, right, bottom)
}

/// 긴 변이 `side`보다 크면 줄인다.
fn shrink(image: &DynamicImage, side: u32) -> DynamicImage {
    if image.width().max(image.height()) > side {
        image.resize(side, side, image::imageops::FilterType::Triangle)
    } else {
        image.clone()
    }
}

/// 종이 색과 이만큼(채널 최대 차) 넘게 다르면 내용으로 본다. 스캔 잡음·JPEG 얼룩보다 크고 옅은 회색 칠보다 작다.
const INK_THRESHOLD: u8 = 48;

/// 덩어리 하나: 내용 픽셀의 경계와 수.
#[derive(Clone, Copy, Debug)]
struct Blob {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
    pixels: u32,
}

impl Blob {
    fn width(&self) -> u32 {
        self.right - self.left
    }

    fn height(&self) -> u32 {
        self.bottom - self.top
    }

    fn area(&self) -> u64 {
        u64::from(self.width()) * u64::from(self.height())
    }

    /// 두 덩어리 사이의 빈틈(가로·세로 중 큰 쪽). 겹치면 0.
    fn gap(&self, other: &Blob) -> u32 {
        let dx = other
            .left
            .saturating_sub(self.right)
            .max(self.left.saturating_sub(other.right));
        let dy = other
            .top
            .saturating_sub(self.bottom)
            .max(self.top.saturating_sub(other.bottom));
        dx.max(dy)
    }

    fn union(&self, other: &Blob) -> Blob {
        Blob {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
            pixels: self.pixels + other.pixels,
        }
    }
}

/// `image`에서 글자(`text`, 비율 좌표)를 뺀 가장 큰 그림 덩어리의 자리(여백 없이)와 종이 색.
/// 없으면 `None`.
fn detect_illustration(image: &RgbImage, text: &[TextBox]) -> Option<(CropRect, [u8; 3])> {
    let (width, height) = image.dimensions();
    if width < 4 || height < 4 {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    let long = width.max(height);
    let paper = paper_color(image);
    let mut ink: Vec<bool> = image
        .pixels()
        .map(|pixel| (0..3).any(|c| pixel.0[c].abs_diff(paper[c]) > INK_THRESHOLD))
        .collect();

    // 글 한 줄의 높이. OCR이 찾았으면 그 중간값, 아니면 덩어리 모양으로 어림한다.
    let line = if text.is_empty() {
        estimate_line_height(&ink, w, h, long)
    } else {
        let mut heights: Vec<f64> = text.iter().map(|b| b.height * f64::from(height)).collect();
        heights.sort_by(f64::total_cmp);
        Some(heights[heights.len() / 2])
    };
    // 글자 줄을 조금 넓혀 지운다(획 끝·밑줄이 남지 않게).
    for b in text {
        let (left, top, right, bottom) = text_rect(b, width, height);
        let (left, right) = (left.min(w), right.min(w));
        for y in top..bottom.min(h) {
            ink[y * w + left..y * w + right.max(left)].fill(false);
        }
    }

    let t = line.unwrap_or(f64::from(long) / 60.0).max(2.0);
    // 글자·낱말 사이는 잇고, 줄 사이는 잇지 않는다(줄 간격은 보통 줄 높이의 0.3배 넘게 띄운다).
    let radius_x = (t * 0.6).ceil() as usize;
    let radius_y = (t * 0.15).ceil().max(1.0) as usize;
    let joined = dilate(&ink, w, h, radius_x, radius_y);
    let blobs = blobs(&ink, &joined, w, h);

    let min_pixels = (w * h / 2000).max(8) as u32;
    let thin = (f64::from(long) * 0.02).max(2.0) as u32;
    let text_like = |blob: &Blob| line.is_some() && f64::from(blob.height()) <= t * 1.6;
    let part = |blob: &Blob| !text_like(blob) && blob.width().min(blob.height()) >= thin;
    let best = blobs
        .iter()
        .filter(|blob| part(blob) && blob.pixels >= min_pixels)
        .max_by_key(|blob| blob.area())?;

    // 가까운 조각을 합친다(선이 끊긴 그림, 떨어진 범례 등).
    let reach = (t * 1.5).ceil() as u32;
    let mut found = *best;
    let mut rest: Vec<Blob> = blobs
        .iter()
        .filter(|blob| part(blob) && blob.pixels >= min_pixels / 4)
        .copied()
        .collect();
    loop {
        let before = rest.len();
        rest.retain(|blob| {
            if found.gap(blob) <= reach {
                found = found.union(blob);
                false
            } else {
                true
            }
        });
        if rest.len() == before {
            break;
        }
    }

    let rect = CropRect::new(
        found.left,
        found.top,
        found.width().max(1),
        found.height().max(1),
    );
    Some((rect, paper))
}

/// 종이 색: 가장 흔한 색(채널마다 16단계로 나눈 칸)의 평균.
fn paper_color(image: &RgbImage) -> [u8; 3] {
    let bin = |p: &image::Rgb<u8>| {
        (usize::from(p.0[0] >> 4) << 8) | (usize::from(p.0[1] >> 4) << 4) | usize::from(p.0[2] >> 4)
    };
    let mut counts = vec![0u32; 4096];
    for pixel in image.pixels() {
        counts[bin(pixel)] += 1;
    }
    let top = counts
        .iter()
        .enumerate()
        .max_by_key(|(_, count)| **count)
        .map_or(0, |(ix, _)| ix);
    let mut sum = [0u64; 3];
    let mut n = 0u64;
    for pixel in image.pixels().filter(|p| bin(p) == top) {
        for c in 0..3 {
            sum[c] += u64::from(pixel.0[c]);
        }
        n += 1;
    }
    let n = n.max(1);
    [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8]
}

/// OCR 없이 글 한 줄 높이를 어림한다. 가로로만 이어 붙인 덩어리 가운데 줄처럼 넓적한 것의 높이 중간값.
fn estimate_line_height(ink: &[bool], w: usize, h: usize, long: u32) -> Option<f64> {
    let radius = (long as usize / 100).max(1);
    let joined = dilate(ink, w, h, radius, 0);
    let mut heights: Vec<u32> = blobs(ink, &joined, w, h)
        .into_iter()
        .filter(|blob| {
            blob.height() >= 3
                && (blob.height() as usize) < h / 10
                && blob.width() >= blob.height() * 3
        })
        .map(|blob| blob.height())
        .collect();
    if heights.len() < 3 {
        return None;
    }
    heights.sort_unstable();
    Some(f64::from(heights[heights.len() / 2]))
}

/// 내용 픽셀을 가로 `rx`, 세로 `ry`만큼 넓힌다(사각형 팽창).
fn dilate(mask: &[bool], w: usize, h: usize, rx: usize, ry: usize) -> Vec<bool> {
    let pass = |src: &[bool],
                len: usize,
                lines: usize,
                radius: usize,
                at: &dyn Fn(usize, usize) -> usize| {
        let mut out = vec![false; src.len()];
        if radius == 0 {
            out.copy_from_slice(src);
            return out;
        }
        for line in 0..lines {
            // 창 [i - r, i + r] 안의 내용 픽셀 수를 밀며 센다.
            let mut count = 0usize;
            for i in 0..radius.min(len) {
                count += usize::from(src[at(line, i)]);
            }
            for i in 0..len {
                if i + radius < len {
                    count += usize::from(src[at(line, i + radius)]);
                }
                if i > radius {
                    count -= usize::from(src[at(line, i - radius - 1)]);
                }
                out[at(line, i)] = count > 0;
            }
        }
        out
    };
    let rows = pass(mask, w, h, rx, &|y, x| y * w + x);
    pass(&rows, h, w, ry, &|x, y| y * w + x)
}

/// `joined`(이어 붙인 마스크)의 4방향 연결 덩어리마다 `ink`(원래 내용 픽셀)의 경계와 수.
fn blobs(ink: &[bool], joined: &[bool], w: usize, h: usize) -> Vec<Blob> {
    let mut label = vec![u32::MAX; w * h];
    let mut found: Vec<Blob> = Vec::new();
    let mut stack = Vec::new();
    for start in 0..w * h {
        if !joined[start] || label[start] != u32::MAX {
            continue;
        }
        let id = found.len() as u32;
        let mut blob = Blob {
            left: u32::MAX,
            top: u32::MAX,
            right: 0,
            bottom: 0,
            pixels: 0,
        };
        label[start] = id;
        stack.push(start);
        while let Some(ix) = stack.pop() {
            let (x, y) = (ix % w, ix / w);
            if ink[ix] {
                blob.left = blob.left.min(x as u32);
                blob.top = blob.top.min(y as u32);
                blob.right = blob.right.max(x as u32 + 1);
                blob.bottom = blob.bottom.max(y as u32 + 1);
                blob.pixels += 1;
            }
            let mut visit = |next: usize| {
                if joined[next] && label[next] == u32::MAX {
                    label[next] = id;
                    stack.push(next);
                }
            };
            if x > 0 {
                visit(ix - 1);
            }
            if x + 1 < w {
                visit(ix + 1);
            }
            if y > 0 {
                visit(ix - w);
            }
            if y + 1 < h {
                visit(ix + w);
            }
        }
        if blob.pixels > 0 {
            found.push(blob);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    const WHITE: Rgb<u8> = Rgb([250, 248, 240]);
    const BLACK: Rgb<u8> = Rgb([20, 20, 20]);

    fn fill(image: &mut RgbImage, x: u32, y: u32, w: u32, h: u32, color: Rgb<u8>) {
        for yy in y..y + h {
            for xx in x..x + w {
                image.put_pixel(xx, yy, color);
            }
        }
    }

    /// 글자 줄(작은 글자 상자들)을 그리고 그 자리(비율)를 돌려준다.
    fn text_line(image: &mut RgbImage, x: u32, y: u32, width: u32) -> TextBox {
        let mut cx = x;
        let mut n = 0;
        while cx + 8 <= x + width {
            fill(image, cx, y, 8, 12, BLACK);
            n += 1;
            cx += if n % 5 == 0 { 16 } else { 11 };
        }
        let (w, h) = image.dimensions();
        TextBox {
            left: f64::from(x) / f64::from(w),
            top: f64::from(y) / f64::from(h),
            width: f64::from(width) / f64::from(w),
            height: 12.0 / f64::from(h),
        }
    }

    /// 본문 사이에 선 그림(테두리 상자와 그 안의 도형) 하나가 있는 쪽.
    fn page() -> (RgbImage, Vec<TextBox>, CropRect) {
        let mut image = RgbImage::from_pixel(600, 800, WHITE);
        let mut lines = Vec::new();
        for row in 0..12 {
            lines.push(text_line(&mut image, 40, 40 + row * 20, 520));
        }
        // 그림: 테두리 선 상자와 안의 채운 원 비슷한 상자, 떨어진 범례.
        let figure = CropRect::new(150, 300, 300, 200);
        fill(&mut image, 150, 300, 300, 3, BLACK);
        fill(&mut image, 150, 497, 300, 3, BLACK);
        fill(&mut image, 150, 300, 3, 200, BLACK);
        fill(&mut image, 447, 300, 3, 200, BLACK);
        fill(&mut image, 220, 350, 120, 100, Rgb([90, 120, 200]));
        // 그림 아래 캡션과 본문.
        lines.push(text_line(&mut image, 200, 520, 200));
        for row in 0..10 {
            lines.push(text_line(&mut image, 40, 570 + row * 20, 520));
        }
        (image, lines, figure)
    }

    fn close(a: CropRect, b: CropRect, slack: u32) -> bool {
        a.x.abs_diff(b.x) <= slack
            && a.y.abs_diff(b.y) <= slack
            && a.right().abs_diff(b.right()) <= slack
            && a.bottom().abs_diff(b.bottom()) <= slack
    }

    #[test]
    fn finds_the_figure_between_text_lines() {
        let (image, lines, figure) = page();
        let image = DynamicImage::ImageRgb8(image);
        let found = find_illustration(&image, None, |_| lines.clone()).unwrap();
        assert!(close(found, figure, 3), "{found:?} vs {figure:?}");
    }

    #[test]
    fn fits_tightly_on_a_large_image() {
        // 네 배로 키운 쪽: 줄인 이미지에서 찾고 원본 해상도로 다시 맞춘다.
        let (image, lines, figure) = page();
        let image =
            image::imageops::resize(&image, 2400, 3200, image::imageops::FilterType::Nearest);
        let figure = CropRect::new(
            figure.x * 4,
            figure.y * 4,
            figure.width * 4,
            figure.height * 4,
        );
        let image = DynamicImage::ImageRgb8(image);
        let found = find_illustration(&image, None, |_| lines.clone()).unwrap();
        assert!(close(found, figure, 3), "{found:?} vs {figure:?}");
    }

    #[test]
    fn finds_the_figure_without_ocr() {
        let (image, _, figure) = page();
        let image = DynamicImage::ImageRgb8(image);
        let found = find_illustration(&image, None, |_| Vec::new()).unwrap();
        assert!(close(found, figure, 3), "{found:?} vs {figure:?}");
    }

    #[test]
    fn searches_only_inside_the_range() {
        let (mut image, lines, figure) = page();
        // 위쪽 본문 자리에 더 큰 그림을 하나 더 둔다. 범위가 아래 그림만 덮으면 그것을 찾는다.
        fill(&mut image, 20, 20, 560, 250, Rgb([200, 60, 60]));
        let image = DynamicImage::ImageRgb8(image);
        let whole = find_illustration(&image, None, |_| Vec::new()).unwrap();
        assert!(whole.y < 40, "{whole:?}");
        let range = CropRect::new(0, 290, 600, 230);
        let found = find_illustration(&image, Some(range), |_| {
            // 범위 안의 글자 줄 자리(범위 기준 비율)로 바꾼다.
            lines
                .iter()
                .filter_map(|b| {
                    let top = b.top * 800.0 - 290.0;
                    (top >= 0.0 && top + 12.0 <= 230.0).then_some(TextBox {
                        top: top / 230.0,
                        height: 12.0 / 230.0,
                        ..*b
                    })
                })
                .collect()
        })
        .unwrap();
        assert!(close(found, figure, 3), "{found:?} vs {figure:?}");
    }

    #[test]
    fn text_only_page_has_no_figure() {
        let mut image = RgbImage::from_pixel(600, 400, WHITE);
        let lines: Vec<TextBox> = (0..15)
            .map(|row| text_line(&mut image, 40, 20 + row * 24, 520))
            .collect();
        let image = DynamicImage::ImageRgb8(image);
        assert_eq!(find_illustration(&image, None, |_| lines.clone()), None);
        assert_eq!(find_illustration(&image, None, |_| Vec::new()), None);
    }

    #[test]
    fn crops_and_reencodes() {
        let mut image = RgbImage::from_pixel(40, 30, WHITE);
        fill(&mut image, 10, 5, 20, 10, BLACK);
        let image = DynamicImage::ImageRgb8(image);
        let (png, ext) =
            crop_bytes(&image, CropRect::new(10, 5, 20, 10), Path::new("a.webp")).unwrap();
        assert_eq!(ext, "png");
        let decoded = image::load_from_memory(&png).unwrap();
        assert_eq!(decoded.dimensions(), (20, 10));
        assert_eq!(decoded.to_rgb8().get_pixel(0, 0), &BLACK);
        let (_, ext) =
            crop_bytes(&image, CropRect::new(30, 20, 50, 50), Path::new("a.JPG")).unwrap();
        assert_eq!(ext, "jpg");
        assert!(crop_bytes(&image, CropRect::new(40, 0, 5, 5), Path::new("a.png")).is_err());
    }
}
