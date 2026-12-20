//! 按住左键沿着一串点拖动：画画、框选、拖滑块。这里只算路线，按下和松开在 native.rs。

use super::takeover::Point;

/// 一次拖动最多给这么多个点
pub const POINTS: usize = 64;

/// 首尾几乎重合就算封闭图形
fn closed(p: &[Point]) -> bool {
    p.len() > 3 && (p[0].x - p[p.len() - 1].x).hypot(p[0].y - p[p.len() - 1].y) < 2.0
}

/// 鼠标要走过的每个位置（物理像素）。`curve` 时用平滑曲线穿过所有点，否则是折线；
/// 每小步的距离按总长调整，一笔最多约 600 小步
pub fn route(points: &[Point], curve: bool) -> Vec<Point> {
    let length: f64 = points.windows(2).map(|w| (w[1].x - w[0].x).hypot(w[1].y - w[0].y)).sum();
    let stride = (length / 600.0).max(6.0);
    let loops = closed(points);
    let n = points.len();
    let at = |i: isize| -> Point {
        let last = n as isize - 1;
        if loops {
            points[i.rem_euclid(last) as usize]
        } else {
            points[i.clamp(0, last) as usize]
        }
    };
    let mut out = vec![points[0]];
    for i in 0..n - 1 {
        let (a, b) = (points[i], points[i + 1]);
        let (before, after) = (at(i as isize - 1), at(i as isize + 2));
        let count = ((b.x - a.x).hypot(b.y - a.y) / stride).ceil().max(1.0) as usize;
        for k in 1..=count {
            let t = k as f64 / count as f64;
            let mix = |p0: f64, p1: f64, p2: f64, p3: f64| {
                if curve && n > 2 {
                    0.5 * (2.0 * p1 + (p2 - p0) * t + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t * t + (3.0 * p1 - p0 - 3.0 * p2 + p3) * t * t * t)
                } else {
                    p1 + (p2 - p1) * t
                }
            };
            out.push(Point { x: mix(before.x, a.x, b.x, after.x), y: mix(before.y, a.y, b.y, after.y) });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::takeover::point;

    #[test]
    fn a_straight_drag_is_walked_in_small_steps() {
        let r = route(&[point(0.0, 0.0), point(120.0, 0.0)], false);
        assert_eq!((r[0], *r.last().unwrap()), (point(0.0, 0.0), point(120.0, 0.0)));
        assert!(r.windows(2).all(|w| w[1].x - w[0].x <= 6.01 && w[1].y == 0.0));
        assert!(route(&[point(0.0, 0.0), point(9000.0, 9000.0)], false).len() < 610);
        assert_eq!(route(&[point(5.0, 5.0), point(5.0, 5.0)], true).len(), 2);
    }

    #[test]
    fn eight_points_make_a_round_circle() {
        let c: Vec<Point> = (0..=8).map(|i| (i % 8) as f64 * std::f64::consts::FRAC_PI_4).map(|a| point(500.0 + 200.0 * a.cos(), 500.0 + 200.0 * a.sin())).collect();
        for p in route(&c, true) {
            let r = (p.x - 500.0).hypot(p.y - 500.0);
            assert!((r - 200.0).abs() < 4.0, "{r}");
        }
        // 不平滑时就是八边形
        assert!(route(&c, false).iter().any(|p| (p.x - 500.0).hypot(p.y - 500.0) < 190.0));
    }
}
