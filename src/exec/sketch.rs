//! 把模型写的矢量图变成一笔一笔的鼠标路线。
//!
//! 让模型逐笔算屏幕坐标很容易画歪，写 SVG 则熟练得多。所以它在 0–100 的小画板上写图形，
//! 这里按比例放进画布里的一块地方。只认几种基本图形的轮廓；颜色、文字、变换、引用一概不认。

use std::f64::consts::{PI, TAU};
use std::sync::LazyLock;

use anyhow::{bail, Result};
use regex::Regex;

use super::takeover::{point, Point};

/// 一幅图最多多少笔
pub const STROKES: usize = 80;
pub const TEXT: usize = 8000;

type Stroke = Vec<Point>;

/// 取出图里的每一笔，坐标是 0–100 的小画板
pub fn strokes(svg: &str) -> Result<Vec<Stroke>> {
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<\s*(circle|ellipse|rect|line|polyline|polygon|path)\b([^<>]*)>").unwrap());
    static ATTR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"([A-Za-z][\w-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());
    if svg.len() > TEXT {
        bail!("图太复杂了，最多 {TEXT} 个字符");
    }
    let mut out = Vec::new();
    for tag in TAG.captures_iter(svg) {
        let attrs: Vec<(&str, &str)> =
            ATTR.captures_iter(tag.get(2).map_or("", |m| m.as_str())).map(|c| (c.get(1).unwrap().as_str(), c.get(2).or(c.get(3)).unwrap().as_str())).collect();
        let text = |name: &str| attrs.iter().find(|a| a.0 == name).map(|a| a.1);
        let num = |name: &str| text(name).and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(0.0);
        match &tag[1] {
            "circle" => out.push(oval(num("cx"), num("cy"), num("r"), num("r"))),
            "ellipse" => out.push(oval(num("cx"), num("cy"), num("rx"), num("ry"))),
            "rect" => {
                let (x, y, w, h) = (num("x"), num("y"), num("width"), num("height"));
                out.push(vec![point(x, y), point(x + w, y), point(x + w, y + h), point(x, y + h), point(x, y)]);
            }
            "line" => out.push(vec![point(num("x1"), num("y1")), point(num("x2"), num("y2"))]),
            "path" => out.extend(path(text("d").unwrap_or(""))?),
            kind => {
                let n = numbers(text("points").unwrap_or(""));
                let mut p: Stroke = n.chunks_exact(2).map(|c| point(c[0], c[1])).collect();
                if kind == "polygon" && !p.is_empty() {
                    p.push(p[0]);
                }
                out.push(p);
            }
        }
    }
    out.retain(|s| s.len() > 1);
    if out.is_empty() {
        bail!("图里没有能画的图形，只认 circle、ellipse、rect、line、polyline、polygon、path");
    }
    if out.len() > STROKES {
        bail!("图里有 {} 笔，最多 {STROKES} 笔", out.len());
    }
    if !out.iter().flatten().all(|p| p.x.is_finite() && p.y.is_finite()) {
        bail!("图形的坐标不对");
    }
    if !out.iter().flatten().all(|p| (-5.0..=105.0).contains(&p.x) && (-5.0..=105.0).contains(&p.y)) {
        squeeze(&mut out);
    }
    for p in out.iter_mut().flatten() {
        *p = point(p.x.clamp(0.0, 100.0), p.y.clamp(0.0, 100.0));
    }
    snap(&mut out);
    Ok(out)
}

/// (左, 上, 右, 下)
type Box4 = (f64, f64, f64, f64);

/// 上下两个没挨着的部件：各自的范围，和其中较小的那个由哪些笔组成
struct Gap {
    above: Box4,
    below: Box4,
    small: Vec<usize>,
    small_above: bool,
}

/// 这么小的缝多半是没算准，直接贴上；再大就让模型自己改
const SNAP: f64 = 8.0;

/// 把差一点就挨着的部件贴上：帽檐和头顶之间的细缝
fn snap(strokes: &mut [Stroke]) {
    for _ in 0..6 {
        let Some(g) = gap(strokes, SNAP) else { return };
        let by = (g.below.1 - g.above.3) * if g.small_above { 1.0 } else { -1.0 };
        for i in g.small {
            strokes[i].iter_mut().for_each(|p| p.y += by);
        }
    }
}

/// 有部件悬空（比如离头顶一大截的帽子）时，给模型看的说明
pub fn floating(strokes: &[Stroke]) -> Option<String> {
    let Gap { above: a, below: b, .. } = gap(strokes, 30.0)?;
    Some(format!(
        "Nothing was drawn yet, because a part floats: the part at x {:.0} to {:.0} ends at y {:.0}, and the part below it starts at y {:.0}, a gap of {:.0}. If they belong together, move whole parts so they touch, check that the other parts still keep their places, and send the complete picture again. If the gap is intended, send the same picture again.",
        a.0, a.2, a.3, b.1, b.1 - a.3
    ))
}

/// 上下相叠、隔着一段不超过 `far` 的缝的两个部件。
/// 左右分开的（房子旁边的树）、套在里面的（脸上的眼睛）、离得很远的（天上的太阳）都不算
fn gap(strokes: &[Stroke], far: f64) -> Option<Gap> {
    const TOUCH: f64 = 1.0;
    let dense: Vec<Stroke> = strokes
        .iter()
        .map(|s| {
            let mut out = vec![s[0]];
            for p in s.windows(2) {
                let n = ((p[1].x - p[0].x).hypot(p[1].y - p[0].y)).ceil().max(1.0) as usize;
                out.extend((1..=n).map(|i| i as f64 / n as f64).map(|t| point(p[0].x + (p[1].x - p[0].x) * t, p[0].y + (p[1].y - p[0].y) * t)));
            }
            out
        })
        .collect();
    let bounds = |s: &mut dyn Iterator<Item = &Point>| s.fold((f64::MAX, f64::MAX, f64::MIN, f64::MIN), |b, p| (b.0.min(p.x), b.1.min(p.y), b.2.max(p.x), b.3.max(p.y)));
    let boxes: Vec<_> = strokes.iter().map(|s| bounds(&mut s.iter())).collect();
    let within = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| a.0 >= b.0 && a.1 >= b.1 && a.2 <= b.2 && a.3 <= b.3;
    let joined = |i: usize, j: usize| {
        within(boxes[i], boxes[j]) || within(boxes[j], boxes[i]) || dense[i].iter().any(|p| dense[j].iter().any(|q| (p.x - q.x).hypot(p.y - q.y) <= TOUCH))
    };
    // 挨着的归到一组
    let mut group: Vec<usize> = (0..strokes.len()).collect();
    for i in 0..strokes.len() {
        for j in 0..i {
            if group[i] != group[j] && joined(i, j) {
                let (from, to) = (group[i], group[j]);
                group.iter_mut().filter(|g| **g == from).for_each(|g| *g = to);
            }
        }
    }
    let mut parts: Vec<(Box4, usize)> = Vec::new();
    for g in 0..strokes.len() {
        if group.contains(&g) {
            parts.push((bounds(&mut strokes.iter().zip(&group).filter(|s| *s.1 == g).flat_map(|s| s.0.iter())), g));
        }
    }
    parts.sort_by(|a, b| a.0 .1.total_cmp(&b.0 .1));
    let size = |b: Box4| (b.2 - b.0) * (b.3 - b.1);
    parts.iter().enumerate().find_map(|(i, &(a, ga))| {
        parts[i + 1..].iter().find_map(|&(b, gb)| {
            let (gap, shared) = (b.1 - a.3, a.2.min(b.2) - a.0.max(b.0));
            let wide = (a.2 - a.0).min(b.2 - b.0);
            (gap > TOUCH && gap <= far && wide >= 8.0 && shared >= wide * 0.6).then(|| {
                let small_above = size(a) <= size(b);
                let part = if small_above { ga } else { gb };
                Gap { above: a, below: b, small: (0..strokes.len()).filter(|s| group[*s] == part).collect(), small_above }
            })
        })
    })
}

/// 模型没按 0–100 写坐标（按屏幕位置、按更大的画板）：图本身没错，把整幅等比例缩放到 0–100 里
fn squeeze(out: &mut [Stroke]) {
    let all = || out.iter().flatten();
    let low = all().fold(point(f64::MAX, f64::MAX), |a, p| point(a.x.min(p.x), a.y.min(p.y)));
    let high = all().fold(point(f64::MIN, f64::MIN), |a, p| point(a.x.max(p.x), a.y.max(p.y)));
    let (w, h) = (high.x - low.x, high.y - low.y);
    let k = 100.0 / w.max(h).max(1.0);
    let (dx, dy) = ((100.0 - w * k) / 2.0, (100.0 - h * k) / 2.0);
    for p in out.iter_mut().flatten() {
        *p = point(dx + (p.x - low.x) * k, dy + (p.y - low.y) * k);
    }
}

/// 等比例放进 (x, y, w, h) 这块地方，居中
pub fn fit(strokes: &[Stroke], (x, y, w, h): (f64, f64, f64, f64)) -> Vec<Stroke> {
    let k = w.min(h) / 100.0;
    let (dx, dy) = (x + (w - 100.0 * k) / 2.0, y + (h - 100.0 * k) / 2.0);
    strokes.iter().map(|s| s.iter().map(|p| point(dx + p.x * k, dy + p.y * k)).collect()).collect()
}

fn oval(cx: f64, cy: f64, rx: f64, ry: f64) -> Stroke {
    if rx <= 0.0 || ry <= 0.0 {
        return Vec::new();
    }
    (0..=48).map(|i| TAU * i as f64 / 48.0).map(|a| point(cx + rx * a.cos(), cy + ry * a.sin())).collect()
}

fn numbers(s: &str) -> Vec<f64> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?").unwrap());
    NUMBER.find_iter(s).filter_map(|m| m.as_str().parse().ok()).collect()
}

/// SVG 的 path：M L H V C S Q T A Z，大小写都认
fn path(d: &str) -> Result<Vec<Stroke>> {
    static PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([MmLlHhVvCcSsQqTtAaZz])([^MmLlHhVvCcSsQqTtAaZz]*)").unwrap());
    let mut out: Vec<Stroke> = Vec::new();
    let (mut at, mut start) = (point(0.0, 0.0), point(0.0, 0.0));
    // 上一段的控制点，S 和 T 要用它的对称点
    let mut handle: Option<(char, Point)> = None;
    for c in PART.captures_iter(d) {
        let letter = c[1].chars().next().unwrap();
        let (kind, relative) = (letter.to_ascii_uppercase(), letter.is_ascii_lowercase());
        if kind == 'Z' {
            if let Some(s) = out.last_mut() {
                s.push(start);
            }
            (at, handle) = (start, None);
            continue;
        }
        let n = numbers(&c[2]);
        let size = match kind {
            'H' | 'V' => 1,
            'M' | 'L' | 'T' => 2,
            'S' | 'Q' => 4,
            'C' => 6,
            _ => 7,
        };
        if n.is_empty() || n.len() % size != 0 {
            bail!("图里 {letter} 后面的数字个数不对");
        }
        for (i, v) in n.chunks_exact(size).enumerate() {
            let base = if relative { at } else { point(0.0, 0.0) };
            let p = |i: usize| point(base.x + v[i], base.y + v[i + 1]);
            if kind == 'M' && i == 0 {
                at = p(0);
                start = at;
                out.push(vec![at]);
                handle = None;
                continue;
            }
            if out.is_empty() {
                bail!("图里的 path 要以 M 开头");
            }
            // Z 之后直接接着画：从起点另起一笔
            let stroke = out.last_mut().unwrap();
            if stroke.last() != Some(&at) {
                stroke.push(at);
            }
            let mirror = |kinds: &str| handle.filter(|h| kinds.contains(h.0)).map_or(at, |h| point(2.0 * at.x - h.1.x, 2.0 * at.y - h.1.y));
            let (end, next) = match kind {
                'H' => (point(base.x + v[0], at.y), None),
                'V' => (point(at.x, base.y + v[0]), None),
                'C' | 'S' => {
                    let (a, b, e) = if kind == 'C' { (p(0), p(2), p(4)) } else { (mirror("C"), p(0), p(2)) };
                    bezier(stroke, [at, a, b, e]);
                    (e, Some(('C', b)))
                }
                'Q' | 'T' => {
                    let (q, e) = if kind == 'Q' { (p(0), p(2)) } else { (mirror("Q"), p(0)) };
                    let toward = |o: Point| point(o.x + (q.x - o.x) * 2.0 / 3.0, o.y + (q.y - o.y) * 2.0 / 3.0);
                    bezier(stroke, [at, toward(at), toward(e), e]);
                    (e, Some(('Q', q)))
                }
                'A' => {
                    let e = p(5);
                    arc(stroke, at, e, (v[0].abs(), v[1].abs()), v[2], v[3] != 0.0, v[4] != 0.0);
                    (e, None)
                }
                _ => (p(0), None),
            };
            stroke.push(end);
            (at, handle) = (end, next);
        }
    }
    Ok(out)
}

fn bezier(out: &mut Stroke, p: [Point; 4]) {
    for i in 1..16 {
        let t = i as f64 / 16.0;
        let u = 1.0 - t;
        let k = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
        out.push(point((0..4).map(|i| k[i] * p[i].x).sum(), (0..4).map(|i| k[i] * p[i].y).sum()));
    }
}

/// 椭圆弧，按 SVG 规范从端点换算到圆心
fn arc(out: &mut Stroke, a: Point, b: Point, (mut rx, mut ry): (f64, f64), tilt: f64, large: bool, sweep: bool) {
    if rx == 0.0 || ry == 0.0 || a == b {
        return;
    }
    let (sin, cos) = (tilt * PI / 180.0).sin_cos();
    let (hx, hy) = ((a.x - b.x) / 2.0, (a.y - b.y) / 2.0);
    let (x, y) = (cos * hx + sin * hy, cos * hy - sin * hx);
    // 半径不够长时按规范放大到刚好够
    let grow = (x * x / (rx * rx) + y * y / (ry * ry)).sqrt().max(1.0);
    (rx, ry) = (rx * grow, ry * grow);
    let under = rx * rx * y * y + ry * ry * x * x;
    let k = ((rx * rx * ry * ry - under) / under).max(0.0).sqrt() * if large == sweep { -1.0 } else { 1.0 };
    let (cx, cy) = (k * rx * y / ry, -k * ry * x / rx);
    let (mx, my) = ((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
    let from = ((y - cy) / ry).atan2((x - cx) / rx);
    let mut turn = ((-y - cy) / ry).atan2((-x - cx) / rx) - from;
    if sweep && turn < 0.0 {
        turn += TAU;
    } else if !sweep && turn > 0.0 {
        turn -= TAU;
    }
    for i in 1..24 {
        let (s, c) = (from + turn * i as f64 / 24.0).sin_cos();
        let (ex, ey) = (cx + rx * c, cy + ry * s);
        out.push(point(cos * ex - sin * ey + mx, sin * ex + cos * ey + my));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_shapes_become_strokes() {
        let s = strokes(r#"<svg viewBox="0 0 100 100"><circle cx="50" cy="30" r='20' fill="red"/><line x1="0" y1="0" x2="10" y2="5"/><rect x="1" y="2" width="3" height="4"/><polygon points="1,1 5,1 3,4"/></svg>"#).unwrap();
        assert_eq!(s.iter().map(Vec::len).collect::<Vec<_>>(), [49, 2, 5, 4]);
        assert!(s[0].iter().all(|p| ((p.x - 50.0).hypot(p.y - 30.0) - 20.0).abs() < 1e-9));
        assert_eq!(s[2][2], point(4.0, 6.0));
        assert_eq!(s[3][0], s[3][3]);
    }

    #[test]
    fn paths_follow_svg_rules() {
        let s = strokes(r#"<path d="M10 10h20v-5l-5,5zM50 50 Q60 40 70 50 T90 50"/>"#).unwrap();
        assert_eq!(s[0], [point(10.0, 10.0), point(30.0, 10.0), point(30.0, 5.0), point(25.0, 10.0), point(10.0, 10.0)]);
        // T 用前一个控制点的对称点：第二段往下弯
        assert!(s[1].iter().any(|p| p.y < 46.0 && p.x < 70.0) && s[1].iter().any(|p| p.y > 54.0 && p.x > 70.0));
        // 半圆：从 (30,50) 到 (70,50)，圆心 (50,50)，sweep=1 从上面过
        let a = &strokes(r#"<path d="M30 50 A20 20 0 0 1 70 50"/>"#).unwrap()[0];
        assert!(a.iter().all(|p| ((p.x - 50.0).hypot(p.y - 50.0) - 20.0).abs() < 1e-6 && p.y <= 50.000001));
        assert!(strokes(r#"<path d="M30 50 A20 20 0 0 0 70 50"/>"#).unwrap()[0].iter().all(|p| p.y >= 49.999999));
    }

    #[test]
    fn drawings_that_make_no_sense_are_refused() {
        for bad in ["", "<text>hi</text>", r#"<circle cx="50" cy="50" r="0"/>"#, r#"<path d="L1 1 2 2"/>"#, r#"<path d="M1"/>"#] {
            assert!(strokes(bad).is_err(), "{bad}");
        }
        assert!(strokes(&r#"<line x1="1" y1="1" x2="2" y2="2"/>"#.repeat(STROKES + 1)).is_err());
    }

    #[test]
    fn a_floating_hat_is_noticed() {
        let look = |svg: &str| floating(&strokes(svg).unwrap());
        let body = "<circle cx='50' cy='50' r='12'/><circle cx='50' cy='78' r='16'/><circle cx='46' cy='48' r='1'/>";
        let said = look(&format!("<rect x='40' y='10' width='20' height='12'/>{body}")).unwrap();
        assert!(said.contains("ends at y 22") && said.contains("starts at y 38") && said.contains("gap of 16"), "{said}");
        // 戴好了
        assert_eq!(look(&format!("<rect x='40' y='26' width='20' height='12'/>{body}")), None);
        // 差一点的直接贴上：整个帽子下移 5，身体不动
        let s = strokes(&format!("<rect x='40' y='21' width='20' height='12'/><line x1='36' y1='33' x2='64' y2='33'/>{body}")).unwrap();
        assert_eq!((s[0][0], s[1][0], s[2][12].y), (point(40.0, 26.0), point(36.0, 38.0), 62.0));
        // 旁边的树、天上的太阳、小雪花
        assert_eq!(look(&format!("<rect x='80' y='30' width='15' height='40'/>{body}")), None);
        assert_eq!(look("<circle cx='50' cy='8' r='6'/><rect x='30' y='60' width='40' height='30'/>"), None);
        assert_eq!(look(&format!("<circle cx='50' cy='28' r='2'/>{body}")), None);
    }

    #[test]
    fn other_units_are_scaled_to_the_square() {
        // 按更大的画板写的：比例不变，正好放满
        let s = strokes(r#"<rect x="200" y="400" width="200" height="400"/>"#).unwrap();
        assert_eq!((s[0][0], s[0][2]), (point(25.0, 0.0), point(75.0, 100.0)));
    }

    #[test]
    fn the_drawing_keeps_its_shape() {
        let s = fit(&strokes(r#"<rect x="0" y="0" width="100" height="100"/>"#).unwrap(), (100.0, 50.0, 400.0, 200.0));
        assert_eq!((s[0][0], s[0][2]), (point(200.0, 50.0), point(400.0, 250.0)));
    }
}
