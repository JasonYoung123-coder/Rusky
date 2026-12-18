//! 浮层的绘制和排版（与平台无关）：在预乘 alpha 的 BGRA 画布上画抗锯齿的圆角矩形、线、指针和文字遮罩，
//! 以及标签、框的说明文字、编号角标该放在哪。
//! 排版规则移植自 Opensky 的 app/label.js、app/overlay.js、app/controls/numbers.js
//! （MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）。

use super::map::{hit, Item};

/// 颜色（不预乘），0–255
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

/// 琥珀色：在任何页面上都显眼，和 megaMaster"需要你处理"的颜色一致
pub const ACCENT: Rgba = Rgba(0xe8, 0x89, 0x0c, 0xff);
/// 标记外面一圈白边，深色页面上也看得清
pub const EDGE: Rgba = Rgba(0xff, 0xff, 0xff, 0xf2);
pub const INK: Rgba = Rgba(0x1c, 0x1b, 0x18, 0xff);
pub const SHADOW: Rgba = Rgba(0, 0, 0, 0x40);

/// 画布：每个像素是预乘过的 BGRA（和 UpdateLayeredWindow 要的一样）
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub px: Vec<u8>,
}

/// 文字遮罩：每个像素的覆盖率 0–255
pub struct Mask {
    pub width: u32,
    pub height: u32,
    pub coverage: Vec<u8>,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, px: vec![0; (width * height * 4) as usize] }
    }

    /// 源在上的混合，coverage 0–1
    fn blend(&mut self, x: i64, y: i64, c: Rgba, coverage: f32) {
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 || coverage <= 0.0 {
            return;
        }
        let a = (c.3 as f32 / 255.0) * coverage.min(1.0);
        let i = ((y as u32 * self.width + x as u32) * 4) as usize;
        let p = &mut self.px[i..i + 4];
        let inv = 1.0 - a;
        p[0] = (c.2 as f32 * a + p[0] as f32 * inv).round() as u8;
        p[1] = (c.1 as f32 * a + p[1] as f32 * inv).round() as u8;
        p[2] = (c.0 as f32 * a + p[2] as f32 * inv).round() as u8;
        p[3] = (255.0 * a + p[3] as f32 * inv).round() as u8;
    }

    /// 在包围盒里按"到形状的带符号距离"填色：距离 ≤ -0.5 全覆盖，≥ 0.5 不覆盖
    fn shade(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, c: Rgba, dist: impl Fn(f32, f32) -> f32) {
        let (sx, sy) = ((x0.floor() as i64 - 1).max(0), (y0.floor() as i64 - 1).max(0));
        let (ex, ey) = ((x1.ceil() as i64 + 1).min(self.width as i64), (y1.ceil() as i64 + 1).min(self.height as i64));
        for y in sy..ey {
            for x in sx..ex {
                let d = dist(x as f32 + 0.5, y as f32 + 0.5);
                self.blend(x, y, c, (0.5 - d).clamp(0.0, 1.0));
            }
        }
    }

    pub fn fill_round_rect(&mut self, r: Rect, radius: f32, c: Rgba) {
        self.shade(r.x0, r.y0, r.x1, r.y1, c, |x, y| round_rect(x, y, r, radius));
    }

    /// 沿圆角矩形的边画一圈，线宽 width（线的中心在边上）
    pub fn stroke_round_rect(&mut self, r: Rect, radius: f32, width: f32, c: Rgba) {
        let h = width / 2.0;
        self.shade(r.x0 - h, r.y0 - h, r.x1 + h, r.y1 + h, c, |x, y| round_rect(x, y, r, radius).abs() - h);
    }

    /// 两端圆头的线段
    pub fn line(&mut self, a: (f32, f32), b: (f32, f32), width: f32, c: Rgba) {
        let h = width / 2.0;
        self.shade(a.0.min(b.0) - h, a.1.min(b.1) - h, a.0.max(b.0) + h, a.1.max(b.1) + h, c, |x, y| segment(x, y, a, b) - h);
    }

    /// 凸多边形（顶点按任一方向绕都行），grow 为正时整体外扩（用来画白边）
    pub fn polygon(&mut self, pts: &[(f32, f32)], grow: f32, c: Rgba) {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in pts {
            x0 = x0.min(p.0);
            y0 = y0.min(p.1);
            x1 = x1.max(p.0);
            y1 = y1.max(p.1);
        }
        let area: f32 = (0..pts.len()).map(|i| { let (a, b) = (pts[i], pts[(i + 1) % pts.len()]); a.0 * b.1 - b.0 * a.1 }).sum();
        let sign = if area >= 0.0 { 1.0 } else { -1.0 };
        self.shade(x0 - grow, y0 - grow, x1 + grow, y1 + grow, c, |x, y| {
            let mut d = f32::MIN;
            for i in 0..pts.len() {
                let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
                let (ex, ey) = (b.0 - a.0, b.1 - a.1);
                let len = (ex * ex + ey * ey).sqrt().max(1e-6);
                // 到这条边所在直线的距离，外侧为正
                d = d.max(sign * (ex * (y - a.1) - ey * (x - a.0)) / -len);
            }
            d - grow
        });
    }

    /// 把文字遮罩按颜色画到 (x, y)
    pub fn mask(&mut self, x: i64, y: i64, m: &Mask, c: Rgba) {
        for my in 0..m.height {
            for mx in 0..m.width {
                let v = m.coverage[(my * m.width + mx) as usize];
                if v > 0 {
                    self.blend(x + mx as i64, y + my as i64, c, v as f32 / 255.0);
                }
            }
        }
    }

    #[cfg(test)]
    pub fn at(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [self.px[i], self.px[i + 1], self.px[i + 2], self.px[i + 3]]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x0: x, y0: y, x1: x + w, y1: y + h }
    }
    pub fn w(&self) -> f32 {
        self.x1 - self.x0
    }
    pub fn h(&self) -> f32 {
        self.y1 - self.y0
    }
    pub fn grow(&self, d: f32) -> Self {
        Self { x0: self.x0 - d, y0: self.y0 - d, x1: self.x1 + d, y1: self.y1 + d }
    }
    pub fn moved(&self, dx: f32, dy: f32) -> Self {
        Self { x0: self.x0 + dx, y0: self.y0 + dy, x1: self.x1 + dx, y1: self.y1 + dy }
    }
}

fn round_rect(x: f32, y: f32, r: Rect, radius: f32) -> f32 {
    let radius = radius.min(r.w() / 2.0).min(r.h() / 2.0).max(0.0);
    let (cx, cy) = ((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
    let qx = (x - cx).abs() - (r.w() / 2.0 - radius);
    let qy = (y - cy).abs() - (r.h() / 2.0 - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - radius
}

fn segment(x: f32, y: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (px, py, bx, by) = (x - a.0, y - a.1, b.0 - a.0, b.1 - a.1);
    let t = ((px * bx + py * by) / (bx * bx + by * by).max(1e-6)).clamp(0.0, 1.0);
    ((px - bx * t).powi(2) + (py - by * t).powi(2)).sqrt()
}

// ---------------- 排版 ----------------

/// 不出屏幕：离边至少 8
fn inside(value: f32, max: f32) -> f32 {
    value.min(max - 8.0).max(8.0)
}

/// 文字标签：指针尖端正好在 (x, y)，气泡放在上方；太靠上时放下方。返回 (气泡位置, 是否在下方)
pub fn place_label(x: f32, y: f32, w: f32, h: f32, screen: (f32, f32), offset: f32) -> (Rect, bool) {
    let below = y < h + offset + 8.0 && y < screen.1 / 2.0;
    let left = inside(x - w / 2.0, screen.0 - w);
    let top = inside(if below { y + offset } else { y - offset - h }, screen.1 - h);
    (Rect::new(left, top, w, h), below)
}

/// 框：比目标大一圈，但不出屏幕
pub fn place_box(x: f32, y: f32, w: f32, h: f32, screen: (f32, f32), pad: f32) -> Rect {
    let edge = 4.0;
    Rect {
        x0: (x - pad).max(edge),
        y0: (y - pad).max(edge),
        x1: (x + w + pad).min(screen.0 - edge),
        y1: (y + h + pad).min(screen.1 - edge),
    }
}

/// 框或线的说明：放在下面，靠近屏幕底部时放到上面
pub fn place_caption(mark: Rect, w: f32, h: f32, screen: (f32, f32), gap: f32) -> Rect {
    let under = mark.y1 + gap;
    let top = if under + h <= screen.1 - 8.0 { under } else { mark.y0 - gap - h };
    let left = mark.x0 + (mark.w() - w) / 2.0;
    Rect::new(inside(left, screen.0 - w), inside(top, screen.1 - h), w, h)
}

/// 最多给多少个控件编号
pub const NUMBER_LIMIT: usize = 48;

/// 编号的位置：有地方就放在控件旁边（名字还看得清），否则压在控件的角上；会互相挤的跳过。
/// `half` 是角标的半宽（像素）。返回 (角标中心, 对应的控件)，按从上到下、从左到右
pub fn layout_numbers<'a>(items: &'a [Item], screen: (f32, f32), half: f32) -> Vec<((f32, f32), &'a Item)> {
    let (width, height) = screen;
    let mut ordered: Vec<&Item> = items.iter().collect();
    ordered.sort_by(|a, b| a.top.total_cmp(&b.top).then(a.left.total_cmp(&b.left)));
    let (fw, fh) = (width as f64 / 1000.0, height as f64 / 1000.0);
    let rects: Vec<Rect> = ordered
        .iter()
        .map(|i| Rect { x0: (i.left * fw) as f32, y0: (i.top * fh) as f32, x1: ((i.left + i.w) * fw) as f32, y1: ((i.top + i.h) * fh) as f32 })
        .collect();
    let mut out: Vec<((f32, f32), &Item)> = Vec::new();
    let crowded = |out: &Vec<((f32, f32), &Item)>, x: f32, y: f32| {
        out.iter().any(|((px, py), _)| (px - x).abs() < half * 2.0 + 5.0 && (py - y).abs() < half * 2.0 + 4.0)
    };
    let free = |out: &Vec<((f32, f32), &Item)>, x: f32, y: f32| {
        x >= half + 2.0
            && y >= half + 2.0
            && x <= width - half - 2.0
            && y <= height - half - 2.0
            && !crowded(out, x, y)
            && !rects.iter().any(|r| x + half > r.x0 && x - half < r.x1 && y + half > r.y0 && y - half < r.y1)
    };
    for (i, item) in ordered.iter().enumerate() {
        // 和别的控件重叠、点中心点不唯一的跳过：编号必须只对应一个控件
        if !hit(items, item.x as f64, item.y as f64).is_some_and(|h| std::ptr::eq(h, *item)) {
            continue;
        }
        let r = rects[i];
        let (middle, center) = ((r.y0 + r.y1) / 2.0, (r.x0 + r.x1) / 2.0);
        let beside = [(r.x0 - half - 5.0, middle), (r.x1 + half + 5.0, middle), (center, r.y1 + half + 3.0), (center, r.y0 - half - 3.0)]
            .into_iter()
            .find(|&(x, y)| free(&out, x, y));
        let (x, y) = beside.unwrap_or(((r.x0).clamp(half + 2.0, width - half - 2.0), (r.y0).clamp(half + 2.0, height - half - 2.0)));
        let (x, y) = (x.round(), y.round());
        if beside.is_none() && crowded(&out, x, y) {
            continue;
        }
        out.push(((x, y), item));
        if out.len() == NUMBER_LIMIT {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::map::Control;

    #[test]
    fn shapes_are_antialiased_and_premultiplied() {
        let mut c = Canvas::new(40, 40);
        // 上边落在像素中间，那一行应该是半透明
        c.fill_round_rect(Rect::new(10.0, 10.5, 20.0, 20.0), 4.0, ACCENT);
        let mid = c.at(20, 20);
        assert_eq!(mid, [0x0c, 0x89, 0xe8, 0xff]);
        assert_eq!(c.at(2, 2), [0, 0, 0, 0]);
        // 圆角外面是空的，边上是半透明
        assert_eq!(c.at(10, 10)[3], 0);
        let edge = c.at(20, 10);
        assert!(edge[3] > 60 && edge[3] < 200, "{edge:?}");
        // 预乘：颜色分量不超过 alpha
        assert!(edge[0] <= edge[3] && edge[1] <= edge[3] && edge[2] <= edge[3]);
    }

    #[test]
    fn strokes_lines_and_polygons_cover_only_their_shape() {
        let mut c = Canvas::new(60, 60);
        c.stroke_round_rect(Rect::new(10.0, 10.0, 40.0, 40.0), 6.0, 4.0, ACCENT);
        assert_eq!(c.at(30, 30)[3], 0, "框里面是空的");
        assert_eq!(c.at(30, 10)[3], 255);
        let mut l = Canvas::new(60, 60);
        l.line((5.0, 5.0), (55.0, 55.0), 4.0, INK);
        assert_eq!(l.at(30, 30)[3], 255);
        assert_eq!(l.at(50, 10)[3], 0);
        let mut p = Canvas::new(60, 60);
        p.polygon(&[(30.0, 50.0), (10.0, 10.0), (50.0, 10.0)], 0.0, INK);
        assert_eq!(p.at(30, 20)[3], 255);
        assert_eq!(p.at(5, 50)[3], 0);
        let mut g = Canvas::new(60, 60);
        g.polygon(&[(30.0, 50.0), (50.0, 10.0), (10.0, 10.0)], 3.0, INK);
        assert_eq!(g.at(30, 8)[3], 255, "外扩以后覆盖到原边外面");
    }

    #[test]
    fn text_masks_take_the_color() {
        let mut c = Canvas::new(4, 1);
        c.mask(1, 0, &Mask { width: 2, height: 1, coverage: vec![255, 128] }, INK);
        assert_eq!(c.at(1, 0), [0x18, 0x1b, 0x1c, 0xff]);
        assert_eq!(c.at(2, 0)[3], 128);
        assert_eq!(c.at(0, 0)[3], 0);
    }

    #[test]
    fn labels_sit_above_the_point_unless_it_is_near_the_top() {
        let screen = (1000.0, 800.0);
        let (r, below) = place_label(500.0, 400.0, 120.0, 30.0, screen, 38.0);
        assert!(!below);
        assert_eq!((r.x0, r.y1), (440.0, 362.0));
        let (r, below) = place_label(500.0, 20.0, 120.0, 30.0, screen, 38.0);
        assert!(below);
        assert_eq!(r.y0, 58.0);
        // 贴着右边：气泡挪进屏幕，指针仍指着原处
        let (r, _) = place_label(995.0, 400.0, 120.0, 30.0, screen, 38.0);
        assert_eq!(r.x1, 992.0);
    }

    #[test]
    fn boxes_and_captions_stay_on_screen() {
        let screen = (1000.0, 800.0);
        let b = place_box(0.0, 0.0, 100.0, 50.0, screen, 10.0);
        assert_eq!((b.x0, b.y0, b.x1, b.y1), (4.0, 4.0, 110.0, 60.0));
        let c = place_caption(b, 80.0, 20.0, screen, 12.0);
        assert_eq!(c.y0, 72.0);
        let low = place_box(400.0, 740.0, 100.0, 40.0, screen, 10.0);
        let c = place_caption(low, 80.0, 20.0, screen, 12.0);
        assert!(c.y1 <= low.y0, "靠近底部时说明放到上面");
    }

    fn item(name: &str, left: f64, top: f64, w: f64, h: f64) -> Item {
        Item {
            name: name.into(),
            role: "button".into(),
            left,
            top,
            w,
            h,
            x: (left + w / 2.0).round() as i64,
            y: (top + h / 2.0).round() as i64,
            window: "w".into(),
            control: Control { id: name.into(), role: "button".into(), name: name.into(), x: 0.0, y: 0.0, width: 1.0, height: 1.0 },
        }
    }

    #[test]
    fn numbers_go_beside_controls_in_reading_order_and_skip_ambiguous_ones() {
        let items = vec![
            item("下一步", 300.0, 500.0, 100.0, 40.0),
            item("搜索", 300.0, 100.0, 100.0, 40.0),
            item("发送", 600.0, 100.0, 100.0, 40.0),
            // 和"发送"叠在一起：点中心点不唯一，不编号
            item("发送副本", 610.0, 105.0, 80.0, 30.0),
        ];
        let out = layout_numbers(&items, (1000.0, 1000.0), 14.0);
        let names: Vec<&str> = out.iter().map(|(_, i)| i.name.as_str()).collect();
        assert_eq!(names, ["搜索", "下一步"]);
        // 第一个放在控件左边、竖直居中
        assert_eq!(out[0].0, (281.0, 120.0));
    }

    #[test]
    fn numbers_stop_at_the_limit() {
        let items: Vec<Item> = (0..100).map(|i| item(&format!("b{i}"), (i % 10) as f64 * 100.0 + 30.0, (i / 10) as f64 * 100.0 + 30.0, 40.0, 20.0)).collect();
        let out = layout_numbers(&items, (2000.0, 2000.0), 14.0);
        assert_eq!(out.len(), NUMBER_LIMIT);
    }
}
