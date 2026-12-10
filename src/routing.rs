use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

pub type Offset = Point;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn right(self) -> i32 {
        self.x + self.width
    }
    fn bottom(self) -> i32 {
        self.y + self.height
    }
    fn shifted(self, offset: Offset) -> Self {
        Self {
            x: self.x + offset.x,
            y: self.y + offset.y,
            ..self
        }
    }
    fn clamp(self, p: Point) -> Point {
        Point {
            x: p.x.clamp(self.x, self.right() - 1),
            y: p.y.clamp(self.y, self.bottom() - 1),
        }
    }
    fn valid(self) -> bool {
        self.width > 0
            && self.width <= 32_768
            && self.height > 0
            && self.height <= 32_768
            && (-131_072..=131_072).contains(&self.x)
            && (-131_072..=131_072).contains(&self.y)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Monitor {
    pub id: String,
    pub rect: Rect,
    pub primary: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Desktop {
    pub monitors: Vec<Monitor>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Position {
    pub monitor: u8,
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
    fn vertical(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
    fn boundary(self, r: Rect) -> i32 {
        match self {
            Self::Left => r.x,
            Self::Right => r.right(),
            Self::Top => r.y,
            Self::Bottom => r.bottom(),
        }
    }
    fn span(self, r: Rect) -> (i32, i32) {
        if self.vertical() {
            (r.y, r.bottom())
        } else {
            (r.x, r.right())
        }
    }
    fn outward(self, dx: i32, dy: i32) -> bool {
        match self {
            Self::Left => dx < 0 && dx.abs() >= dy.abs(),
            Self::Right => dx > 0 && dx.abs() >= dy.abs(),
            Self::Top => dy < 0 && dy.abs() >= dx.abs(),
            Self::Bottom => dy > 0 && dy.abs() >= dx.abs(),
        }
    }
}

#[derive(Clone, Copy)]
struct Seam {
    host: Edge,
    line: i32,
    host_span: (i32, i32),
    peer_span: (i32, i32),
}

impl Seam {
    fn overlap_distance(self, along: i32) -> i32 {
        let start = self.host_span.0.max(self.peer_span.0);
        let end = self.host_span.1.min(self.peer_span.1);
        (start - along).max(along - (end - 1)).max(0)
    }
}

impl Desktop {
    pub fn valid(&self) -> bool {
        self.monitors.len() <= 32
            && self
                .monitors
                .iter()
                .all(|m| m.rect.valid() && m.id.len() <= 256)
    }

    pub fn origin(&self) -> Option<Point> {
        let r = self
            .monitors
            .iter()
            .find(|m| m.primary)
            .or(self.monitors.first())?
            .rect;
        Some(Point {
            x: r.x + r.width / 2,
            y: r.y + r.height / 2,
        })
    }

    pub fn clamp(&self, p: Point) -> Option<Point> {
        self.monitors
            .iter()
            .map(|monitor| monitor.rect.clamp(p))
            .min_by_key(|q| {
                let dx = i64::from(q.x) - i64::from(p.x);
                let dy = i64::from(q.y) - i64::from(p.y);
                dx * dx + dy * dy
            })
    }

    pub fn encode(&self, p: Point) -> Option<Position> {
        let p = self.clamp(p)?;
        let (index, monitor) = self
            .monitors
            .iter()
            .enumerate()
            .find(|(_, m)| m.rect.clamp(p) == p)?;
        let r = monitor.rect;
        let scale =
            |n: i32, span: i32| (i64::from(n) * 65535 / i64::from((span - 1).max(1))) as u16;
        Some(Position {
            monitor: index as u8,
            x: scale(p.x - r.x, r.width),
            y: scale(p.y - r.y, r.height),
        })
    }

    pub fn decode(&self, p: Position) -> Option<Point> {
        let r = self.monitors.get(usize::from(p.monitor))?.rect;
        let scale =
            |n: u16, span: i32| ((i64::from(n) * i64::from(span - 1) + 32767) / 65535) as i32;
        Some(Point {
            x: r.x + scale(p.x, r.width),
            y: r.y + scale(p.y, r.height),
        })
    }

    pub fn bounds(&self) -> Option<Rect> {
        let mut monitors = self.monitors.iter();
        let mut bounds = monitors.next()?.rect;
        for monitor in monitors {
            let r = monitor.rect;
            let x = bounds.x.min(r.x);
            let y = bounds.y.min(r.y);
            bounds = Rect {
                x,
                y,
                width: bounds.right().max(r.right()) - x,
                height: bounds.bottom().max(r.bottom()) - y,
            };
        }
        Some(bounds)
    }
}

fn exposed(monitors: &[Rect], r: Rect, edge: Edge) -> Vec<(i32, i32)> {
    let boundary = edge.boundary(r);
    let mut spans = vec![edge.span(r)];
    for other in monitors {
        if boundary == edge.opposite().boundary(*other) {
            let (cut_start, cut_end) = edge.span(*other);
            spans = spans
                .into_iter()
                .flat_map(|(start, end)| {
                    [(start, end.min(cut_start)), (start.max(cut_end), end)]
                        .into_iter()
                        .filter(|(a, b)| a < b)
                })
                .collect();
        }
    }
    spans
}

pub(crate) fn default_offset(host: &Desktop, peer: &Desktop) -> Offset {
    match (host.bounds(), peer.bounds()) {
        (Some(h), Some(p)) => Offset {
            x: h.right() - p.x,
            y: h.y - p.y,
        },
        _ => Offset::default(),
    }
}

pub(crate) struct Layout {
    pub host: Desktop,
    pub peer: Desktop,
    offset: Offset,
    seams: Vec<Seam>,
}

impl Layout {
    pub fn new(host: Desktop, peer: Desktop, offset: Option<Offset>) -> Self {
        let offset = offset.unwrap_or_else(|| default_offset(&host, &peer));
        let h: Vec<_> = host.monitors.iter().map(|m| m.rect).collect();
        let p: Vec<_> = peer
            .monitors
            .iter()
            .map(|m| m.rect.shifted(offset))
            .collect();
        let mut seams = Vec::new();
        let overlaps = h.iter().any(|a| {
            p.iter()
                .any(|b| a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom())
        });
        if !overlaps {
            for &a in &h {
                for &b in &p {
                    for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
                        let line = edge.boundary(a);
                        if line != edge.opposite().boundary(b) {
                            continue;
                        }
                        for host_span in exposed(&h, a, edge) {
                            for peer_span in exposed(&p, b, edge.opposite()) {
                                if host_span.1.min(peer_span.1) - host_span.0.max(peer_span.0) >= 8
                                {
                                    seams.push(Seam {
                                        host: edge,
                                        line,
                                        host_span,
                                        peer_span,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        Self {
            host,
            peer,
            offset,
            seams,
        }
    }

    pub fn offset(&self) -> Offset {
        self.offset
    }

    pub fn cross(&self, remote: bool, current: Point, dx: i32, dy: i32) -> Option<Point> {
        let (x, y) = if remote {
            (current.x + self.offset.x, current.y + self.offset.y)
        } else {
            (current.x, current.y)
        };
        let mut best = None;
        for seam in &self.seams {
            let edge = if remote {
                seam.host.opposite()
            } else {
                seam.host
            };
            if !edge.outward(dx, dy) {
                continue;
            }
            let (normal, along, tangent) = if edge.vertical() {
                (x, y, dy)
            } else {
                (y, x, dx)
            };
            let last_pixel = seam.line - i32::from(matches!(edge, Edge::Right | Edge::Bottom));
            let (source, destination) = if remote {
                (seam.peer_span, seam.host_span)
            } else {
                (seam.host_span, seam.peer_span)
            };
            if (normal - last_pixel).abs() > 2 || !(source.0..source.1).contains(&along) {
                continue;
            }
            // Prefer the directly opposite screen where several displays share a side.
            let distance = seam.overlap_distance(along);
            if best.is_some_and(|(score, _)| score <= distance) {
                continue;
            }
            let landing = match edge {
                Edge::Left | Edge::Top => seam.line - 4,
                Edge::Right | Edge::Bottom => seam.line + 3,
            };
            let source_length = i64::from(source.1 - source.0 - 1);
            let destination_length = i64::from(destination.1 - destination.0 - 1);
            let shared = self.seams.iter().any(|other| {
                other.host == seam.host
                    && other.line == seam.line
                    && ((other.host_span == seam.host_span && other.peer_span != seam.peer_span)
                        || (other.peer_span == seam.peer_span && other.host_span != seam.host_span))
            });
            let along = if source_length == destination_length || shared {
                (along + tangent).clamp(destination.0, destination.1 - 1)
            } else {
                let progress =
                    i64::from((along + tangent).clamp(source.0, source.1 - 1) - source.0);
                destination.0
                    + ((progress * destination_length + source_length / 2) / source_length) as i32
            };
            let (x, y) = if edge.vertical() {
                (landing, along)
            } else {
                (along, landing)
            };
            let point = if remote {
                Point { x, y }
            } else {
                Point {
                    x: x - self.offset.x,
                    y: y - self.offset.y,
                }
            };
            best = Some((distance, point));
        }
        let (_, point) = best?;
        if remote {
            self.host.clamp(point)
        } else {
            self.peer.clamp(point)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(x: i32, y: i32, width: i32, height: i32) -> Monitor {
        Monitor {
            id: format!("{x}:{y}"),
            primary: x == 0 && y == 0,
            rect: Rect {
                x,
                y,
                width,
                height,
            },
        }
    }

    #[test]
    fn multiple_exposed_edges_and_negative_origins() {
        let host = Desktop {
            monitors: vec![screen(-100, 0, 100, 200), screen(0, 100, 100, 100)],
        };
        let peer = Desktop {
            monitors: vec![screen(0, 0, 100, 100), screen(100, 100, 100, 100)],
        };
        let layout = Layout::new(host, peer, Some(Point { x: 0, y: 0 }));
        assert_eq!(
            layout.cross(false, Point { x: -1, y: 35 }, 4, 0),
            Some(Point { x: 3, y: 35 })
        );
        assert_eq!(
            layout.cross(true, Point { x: 100, y: 135 }, -4, 0),
            Some(Point { x: 96, y: 135 })
        );
        assert!(layout.cross(false, Point { x: -1, y: 135 }, 4, 0).is_none());
    }

    #[test]
    fn screen_positions_round_trip() {
        let desktop = Desktop {
            monitors: vec![screen(-3840, -800, 3840, 2160), screen(0, 0, 1920, 1080)],
        };
        for p in [
            Point { x: -3840, y: -800 },
            Point { x: -11, y: 1340 },
            Point { x: 1919, y: 1079 },
        ] {
            assert_eq!(desktop.decode(desktop.encode(p).unwrap()), Some(p));
        }
    }

    #[test]
    fn unequal_screen_sides_cross_at_both_ends_and_map_proportionally() {
        let host = Desktop {
            monitors: vec![screen(0, 0, 2560, 1440)],
        };
        let peer = Desktop {
            monitors: vec![screen(0, 0, 1920, 1080)],
        };
        let layout = Layout::new(host, peer, Some(Point { x: -1920, y: 200 }));
        assert_eq!(
            layout.cross(false, Point { x: 0, y: 0 }, -4, 0),
            Some(Point { x: 1916, y: 0 })
        );
        assert_eq!(
            layout.cross(false, Point { x: 0, y: 1439 }, -4, 0),
            Some(Point { x: 1916, y: 1079 })
        );
        assert_eq!(
            layout.cross(true, Point { x: 1919, y: 540 }, 4, 0),
            Some(Point { x: 3, y: 720 })
        );
    }

    #[test]
    fn crosses_full_horizontal_edge_and_chooses_the_opposite_monitor() {
        let host = Desktop {
            monitors: vec![screen(0, 0, 100, 100)],
        };
        let peer = Desktop {
            monitors: vec![screen(0, 0, 50, 100), screen(50, 0, 50, 100)],
        };
        let layout = Layout::new(host, peer, Some(Point { x: 0, y: 100 }));
        assert_eq!(
            layout.cross(false, Point { x: 10, y: 99 }, 0, 4),
            Some(Point { x: 10, y: 3 })
        );
        assert_eq!(
            layout.cross(false, Point { x: 90, y: 99 }, 0, 4),
            Some(Point { x: 90, y: 3 })
        );
    }
}
