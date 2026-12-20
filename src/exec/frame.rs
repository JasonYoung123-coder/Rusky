//! 屏幕画面与"目标附近有没有变"的比对。
//! 移植自 Opensky 的 app/controls/review.js 里的 patchMatches（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）。
//! 应用没有可读控件时，这是唯一能发现"按钮挪走了"的办法：比较确认前后同一块区域的像素。

use super::safety::Step;

/// 一帧画面：长边不超过 [`MAX_SIDE`] 的 BGRA 像素（与 Opensky 给模型的帧尺寸一致，比对阈值才对得上）
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

pub const MAX_SIDE: u32 = 1440;

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frame({}×{})", self.width, self.height)
    }
}

impl Frame {
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0 || self.bgra.len() < (self.width * self.height * 4) as usize
    }
}

/// 缩放后的尺寸：长边不超过 1440
pub fn scaled(width: u32, height: u32) -> (u32, u32) {
    let scale = (MAX_SIDE as f64 / width.max(height).max(1) as f64).min(1.0);
    (((width as f64 * scale).round() as u32).max(1), ((height as f64 * scale).round() as u32).max(1))
}

/// 要比对的区域 (x, y, w, h)：点击时是点击点周围 240×108，其他动作是整帧
pub fn region(frame: &Frame, step: &Step) -> (u32, u32, u32, u32) {
    let (width, height) = (frame.width, frame.height);
    let (Some(sx), Some(sy)) = (step.x, step.y) else { return (0, 0, width, height) };
    if !step.aims() || !sx.is_finite() || !sy.is_finite() {
        return (0, 0, width, height);
    }
    let (w, h) = (240.min(width), 108.min(height));
    let place = |v: f64, size: u32, span: u32| -> u32 {
        let start = (v * size as f64 / 1000.0 - span as f64 / 2.0).round().max(0.0) as u32;
        start.min(size - span)
    };
    (place(sx, width, w), place(sy, height, h), w, h)
}

/// 沿着这条路线（0–1000 的坐标）看得到一条线吗：多数点上的颜色和周围的底色不一样
pub fn line_seen(frame: &Frame, route: &[[f64; 2]]) -> bool {
    if frame.is_empty() || route.is_empty() {
        return false;
    }
    let (width, height) = (frame.width as i64, frame.height as i64);
    let color = |x: i64, y: i64| {
        let i = ((y.clamp(0, height - 1) * width + x.clamp(0, width - 1)) * 4) as usize;
        [frame.bgra[i], frame.bgra[i + 1], frame.bgra[i + 2]]
    };
    let around = |x: i64, y: i64, r: i64| (-r..=r).flat_map(move |dy| (-r..=r).map(move |dx| (x + dx, y + dy)));
    let seen = |p: &[f64; 2]| {
        let (x, y) = ((p[0] * width as f64 / 1000.0) as i64, (p[1] * height as f64 / 1000.0) as i64);
        // 底色取附近一小块的中间值，线再多也盖不过它
        let near: Vec<[u8; 3]> = around(x, y, 5).map(|(x, y)| color(x, y)).collect();
        let paper: [u8; 3] = std::array::from_fn(|c| {
            let mut v: Vec<u8> = near.iter().map(|p| p[c]).collect();
            v.sort_unstable();
            v[v.len() / 2]
        });
        around(x, y, 1).any(|(x, y)| color(x, y).iter().zip(paper).any(|(a, b)| a.abs_diff(b) > 20))
    };
    let step = (route.len() / 40).max(1);
    let points: Vec<_> = route.iter().step_by(step).collect();
    points.iter().filter(|p| seen(p)).count() * 2 > points.len()
}

/// 把画图的位置收进画布里：模型给的范围常常超出画布一截，超出的部分画不上去。
/// 在给的范围里取样，占多数的颜色当作画布，从这些点向四周量到颜色变了为止
pub fn inside_canvas(frame: &Frame, (x, y, w, h): (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let given = (x, y, w, h);
    if frame.is_empty() {
        return given;
    }
    let (width, height) = (frame.width as usize, frame.height as usize);
    let color = |px: usize, py: usize| <[u8; 3]>::try_from(&frame.bgra[(py * width + px) * 4..][..3]).unwrap();
    let like = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 4);
    let at = |v: f64, size: usize| ((v * size as f64 / 1000.0) as usize).min(size - 1);
    const N: usize = 9;
    let spots: Vec<(usize, usize)> = (0..N * N)
        .map(|i| (at(x + w * ((i % N) as f64 + 0.5) / N as f64, width), at(y + h * ((i / N) as f64 + 0.5) / N as f64, height)))
        .collect();
    let same = |c: [u8; 3]| spots.iter().filter(|s| like(color(s.0, s.1), c)).count();
    let Some(paper) = spots.iter().map(|s| color(s.0, s.1)).max_by_key(|c| same(*c)).filter(|c| same(*c) * 2 > spots.len()) else { return given };
    let (mut left, mut right, mut top, mut bottom) = (width, 0, height, 0);
    for &(px, py) in spots.iter().filter(|s| like(color(s.0, s.1), paper)) {
        left = left.min((0..=px).rev().take_while(|i| like(color(*i, py), paper)).last().unwrap_or(px));
        right = right.max((px..width).take_while(|i| like(color(*i, py), paper)).last().unwrap_or(px));
        top = top.min((0..=py).rev().take_while(|i| like(color(px, *i), paper)).last().unwrap_or(py));
        bottom = bottom.max((py..height).take_while(|i| like(color(px, *i), paper)).last().unwrap_or(py));
    }
    // 四周留一点边
    let fit = |start: f64, span: f64, low: usize, high: usize, size: usize| {
        let (low, high) = (low as f64 * 1000.0 / size as f64, (high + 1) as f64 * 1000.0 / size as f64);
        let edge = (high - low) * 0.02;
        let (a, b) = (start.max(low + edge), (start + span).min(high - edge));
        (a, b - a)
    };
    let ((nx, nw), (ny, nh)) = (fit(x, w, left, right, width), fit(y, h, top, bottom, height));
    // 收得太小说明认错了画布，照原样画
    if nw < w * 0.4 || nh < h * 0.4 || nw < 20.0 || nh < 20.0 { given } else { (nx, ny, nw, nh) }
}

/// 确认前后，目标附近看起来还一样吗。忽略 JPEG 噪点和闪烁的光标，但不能放过一个新出现的按钮。
pub fn patch_matches(old: &Frame, current: &Frame, step: &Step) -> bool {
    !old.is_empty() && area_matches(old, current, region(old, step))
}

/// 拖动经过的那一块（四周多留一点，放得下笔画的粗细）看起来还一样吗
pub fn path_matches(old: &Frame, current: &Frame, step: &Step) -> bool {
    let Some(path) = step.path.as_deref().filter(|p| !p.is_empty() && !old.is_empty()) else { return old == current };
    let side = |axis: usize, size: u32| {
        let at = |v: f64| v * size as f64 / 1000.0;
        let low = path.iter().map(|p| at(p[axis])).fold(f64::MAX, f64::min);
        let high = path.iter().map(|p| at(p[axis])).fold(f64::MIN, f64::max);
        let start = (low - 12.0).clamp(0.0, size as f64 - 1.0) as u32;
        (start, ((high + 12.0).min(size as f64) as u32).saturating_sub(start).max(1))
    };
    let ((x, w), (y, h)) = (side(0, old.width), side(1, old.height));
    // 大图形的线很细，按面积算的容差会把它漏掉，所以分成小块看
    const TILE: u32 = 48;
    (0..w.div_ceil(TILE)).all(|i| {
        (0..h.div_ceil(TILE)).all(|j| {
            let (tx, ty) = (x + i * TILE, y + j * TILE);
            area_matches(old, current, (tx, ty, TILE.min(x + w - tx), TILE.min(y + h - ty)))
        })
    })
}

/// 屏幕上的一块（物理像素）在截图里的位置。完全不在画面里时返回 None
pub fn area(frame: &Frame, display: super::map::Bounds, part: super::map::Bounds) -> Option<(u32, u32, u32, u32)> {
    let px = |v: f64, origin: f64, size: f64, pixels: u32| ((v - origin) * pixels as f64 / size).round().clamp(0.0, pixels as f64) as u32;
    let (x0, x1) = (px(part.x, display.x, display.width, frame.width), px(part.x + part.width, display.x, display.width, frame.width));
    let (y0, y1) = (px(part.y, display.y, display.height, frame.height), px(part.y + part.height, display.y, display.height, frame.height));
    (x1 > x0 && y1 > y0).then(|| (x0, y0, x1 - x0, y1 - y0))
}

/// 两张截图的同一块看起来还一样吗
pub fn area_matches(old: &Frame, current: &Frame, (x, y, w, h): (u32, u32, u32, u32)) -> bool {
    if old.is_empty() || current.is_empty() {
        return false;
    }
    if old == current {
        return true;
    }
    if old.width != current.width || old.height != current.height {
        return false;
    }
    let limit = 320.min(((w * h) as f64 * 0.003).ceil() as u32);
    let stride = old.width as usize * 4;
    let mut different = 0u32;
    for row in y..y + h {
        let start = row as usize * stride + x as usize * 4;
        let a = &old.bgra[start..start + w as usize * 4];
        let b = &current.bgra[start..start + w as usize * 4];
        for (p, q) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
            let diff = p[0].abs_diff(q[0]) as u32 + p[1].abs_diff(q[1]) as u32 + p[2].abs_diff(q[2]) as u32;
            if diff > 84 {
                different += 1;
                if different > limit {
                    return false;
                }
            }
        }
    }
    true
}

/// 截一块区域（越界部分裁掉）
pub fn crop(frame: &Frame, x: u32, y: u32, w: u32, h: u32) -> Frame {
    let w = w.min(frame.width.saturating_sub(x));
    let h = h.min(frame.height.saturating_sub(y));
    let stride = frame.width as usize * 4;
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        let start = row as usize * stride + x as usize * 4;
        bgra.extend_from_slice(&frame.bgra[start..start + w as usize * 4]);
    }
    Frame { width: w, height: h, bgra }
}

/// 编码成 PNG（RGB，无滤波），给审批面板看
pub fn png(frame: &Frame) -> Vec<u8> {
    use std::io::Write;
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(data);
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc.sum().to_be_bytes());
    }
    let mut raw = Vec::with_capacity((frame.height * (frame.width * 3 + 1)) as usize);
    for row in frame.bgra.chunks_exact(frame.width.max(1) as usize * 4).take(frame.height as usize) {
        raw.push(0);
        for p in row.chunks_exact(4) {
            raw.extend_from_slice(&[p[2], p[1], p[0]]);
        }
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let _ = z.write_all(&raw);
    let idat = z.finish().unwrap_or_default();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&frame.width.to_be_bytes());
    ihdr.extend_from_slice(&frame.height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &idat);
    chunk(&mut out, b"IEND", &[]);
    out
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            s.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

#[cfg(test)]
pub fn solid(width: u32, height: u32, value: u8) -> Frame {
    Frame { width, height, bgra: [value, value, value, 255].repeat((width * height) as usize) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_stroke_is_noticed() {
        let mut f = solid(1000, 500, 255);
        // 画布上已经有一条横线，淡一点也要认得出
        for x in 200..600 {
            f.bgra[(100 * 1000 + x) * 4..][..3].fill(200);
        }
        let line = |y: f64| (200..600).step_by(6).map(|x| [x as f64, y]).collect::<Vec<_>>();
        assert!(line_seen(&f, &line(200.0)));
        assert!(!line_seen(&f, &line(400.0)));
        // 只和别的线交叉一下不算画上了
        let across: Vec<_> = (0..60).map(|i| [300.0, 100.0 + i as f64 * 6.0]).collect();
        assert!(!line_seen(&f, &across));
    }

    #[test]
    fn a_drawing_stays_on_the_canvas() {
        // 1000×1000 的画面，灰底，画布在 (200,200)–(800,700)，里面已经有一条线
        let mut f = solid(1000, 1000, 240);
        let mut dot = |x: usize, y: usize, v: u8| f.bgra[(y * 1000 + x) * 4..][..3].fill(v);
        for y in 200..700 {
            for x in 200..800 {
                dot(x, y, 255);
            }
        }
        for x in 300..700 {
            dot(x, 450, 0);
        }
        let near = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| [(a.0, b.0), (a.1, b.1), (a.2, b.2), (a.3, b.3)].iter().all(|(a, b)| (a - b).abs() < 0.01);
        // 下边超出画布：只收下边
        assert!(near(inside_canvas(&f, (300.0, 300.0, 400.0, 500.0)), (300.0, 300.0, 400.0, 390.0)), "{:?}", inside_canvas(&f, (300.0, 300.0, 400.0, 500.0)));
        // 本来就在里面：不动
        assert_eq!(inside_canvas(&f, (300.0, 300.0, 300.0, 300.0)), (300.0, 300.0, 300.0, 300.0));
        // 认不出画布：不动
        assert_eq!(inside_canvas(&Frame { width: 0, height: 0, bgra: vec![] }, (1.0, 2.0, 30.0, 40.0)), (1.0, 2.0, 30.0, 40.0));
    }

    fn click(x: f64, y: f64) -> Step {
        Step { action: "click".into(), x: Some(x), y: Some(y), ..Default::default() }
    }
    fn paint(f: &mut Frame, x0: u32, y0: u32, w: u32, h: u32, value: u8) {
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let i = ((y * f.width + x) * 4) as usize;
                f.bgra[i..i + 3].fill(value);
            }
        }
    }

    #[test]
    fn frames_fit_the_model_size() {
        assert_eq!(scaled(3840, 2160), (1440, 810));
        assert_eq!(scaled(1280, 720), (1280, 720));
        assert_eq!(scaled(1080, 1920), (810, 1440));
    }

    #[test]
    fn only_the_front_window_counts_for_agent_typing() {
        use super::super::map::Bounds;
        // 物理屏幕 2000×1000，截图缩成一半；前台窗口在左半边，右半边是一直滚动的终端
        let display = Bounds { x: 0.0, y: 0.0, width: 2000.0, height: 1000.0 };
        let old = solid(1000, 500, 200);
        let window = area(&old, display, Bounds { x: 100.0, y: 100.0, width: 800.0, height: 600.0 }).unwrap();
        assert_eq!(window, (50, 50, 400, 300));
        let mut now = old.clone();
        paint(&mut now, 600, 0, 300, 500, 0);
        let typing = Step { action: "type".into(), ..Default::default() };
        assert!(!patch_matches(&old, &now, &typing));
        assert!(area_matches(&old, &now, window));
        paint(&mut now, 200, 200, 60, 20, 0);
        assert!(!area_matches(&old, &now, window));
        // 一部分在屏幕外的窗口只比看得见的；完全在屏幕外就没得比
        assert_eq!(area(&old, display, Bounds { x: -200.0, y: 900.0, width: 400.0, height: 600.0 }), Some((0, 450, 100, 50)));
        assert_eq!(area(&old, display, Bounds { x: 3000.0, y: 0.0, width: 400.0, height: 600.0 }), None);
    }

    #[test]
    fn a_click_compares_only_the_patch_around_it() {
        let old = solid(1000, 500, 200);
        let r = region(&old, &click(500.0, 500.0));
        assert_eq!(r, (380, 196, 240, 108));
        // 贴边时区域收在画面里
        assert_eq!(region(&old, &click(0.0, 999.0)), (0, 392, 240, 108));
        assert_eq!(region(&old, &Step { action: "type".into(), ..Default::default() }), (0, 0, 1000, 500));
        assert_eq!(region(&old, &Step { action: "click".into(), ..Default::default() }), (0, 0, 1000, 500));

        // 远处变化（时钟）不影响点击比对
        let mut far = old.clone();
        paint(&mut far, 900, 450, 60, 30, 0);
        assert!(patch_matches(&old, &far, &click(500.0, 500.0)));
        // 但整帧比对时看得见
        assert!(!patch_matches(&old, &far, &Step { action: "press".into(), text: Some("enter".into()), ..Default::default() }));
    }

    #[test]
    fn a_blinking_caret_passes_but_a_new_button_does_not() {
        let old = solid(1000, 500, 200);
        let step = click(500.0, 500.0);
        let mut caret = old.clone();
        paint(&mut caret, 500, 240, 2, 30, 0); // 60 像素 < 240×108×0.3% = 78
        assert!(patch_matches(&old, &caret, &step));
        let mut button = old.clone();
        paint(&mut button, 450, 230, 100, 40, 40);
        assert!(!patch_matches(&old, &button, &step));
        // 细微的颜色抖动不算变化
        let noisy = solid(1000, 500, 220);
        assert!(patch_matches(&old, &noisy, &step));
    }

    #[test]
    fn crops_encode_as_valid_png() {
        let mut f = solid(10, 6, 200);
        f.bgra[0..4].copy_from_slice(&[10, 20, 30, 255]);
        let c = crop(&f, 8, 4, 5, 5);
        assert_eq!((c.width, c.height), (2, 2));
        let p = png(&f);
        assert_eq!(&p[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&p[12..16], b"IHDR");
        assert_eq!(&p[p.len() - 8..p.len() - 4], b"IEND");
        // IEND 的 CRC 是固定值
        assert_eq!(&p[p.len() - 4..], &[0xAE, 0x42, 0x60, 0x82]);
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }

    #[test]
    fn missing_or_resized_frames_never_match() {
        let old = solid(100, 50, 1);
        assert!(patch_matches(&old, &old.clone(), &click(5.0, 5.0)));
        assert!(!patch_matches(&old, &solid(100, 51, 1), &click(5.0, 5.0)));
        let empty = Frame { width: 0, height: 0, bgra: vec![] };
        assert!(!patch_matches(&empty, &empty, &click(5.0, 5.0)));
    }
}
