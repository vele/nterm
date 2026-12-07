//! Split panes: each tab is a binary tree of terminals.

use nterm_render::Rect;
use nterm_term::PaneId;

/// Which way a split goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    /// Side by side; the divider is vertical.
    Right,
    /// Stacked; the divider is horizontal.
    Down,
}

/// Arrow-key directions, for moving focus and resizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toward {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Leaf(PaneId),
    Split { dir: Dir, ratio: f32, a: Box<Node>, b: Box<Node> },
}

/// The gap between two panes, which can be dragged.
#[derive(Debug, Clone, PartialEq)]
pub struct Divider {
    pub rect: Rect,
    pub dir: Dir,
    /// The split it belongs to: false = first child, true = second, from the root.
    pub path: Vec<bool>,
    /// The area that split divides, to turn a mouse position into a ratio.
    pub span: Rect,
}

const MIN_RATIO: f32 = 0.1;

/// A pane's area minus a little padding on the sides that face a divider, so text
/// doesn't sit right against it. (Its right and bottom already get the slack left over
/// from snapping to whole cells.)
pub fn padded(area: Rect, content: Rect, cell_w: f32) -> Rect {
    let pad = (cell_w * 0.6).round();
    let left = if area.x > content.x + 0.5 { pad } else { 0.0 };
    let top = if area.y > content.y + 0.5 { (pad * 0.6).round() } else { 0.0 };
    Rect { x: area.x + left, y: area.y + top, w: (area.w - left).max(cell_w), h: (area.h - top).max(cell_w) }
}

/// Room between split panes, in pixels: a bit more than a cell, so text on either
/// side of the divider has some air.
pub fn gap(cell_w: f32) -> f32 {
    (cell_w * 1.2).round().max(6.0)
}

impl Node {
    /// Split `target` in two; the new pane goes right of or below it.
    pub fn split(&mut self, target: PaneId, new: PaneId, dir: Dir) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                *self = Node::Split { dir, ratio: 0.5, a: Box::new(Node::Leaf(target)), b: Box::new(Node::Leaf(new)) };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.split(target, new, dir) || b.split(target, new, dir),
        }
    }

    /// Remove `target`, letting its sibling take the space. Returns the pane that should
    /// get focus (the nearest pane in the sibling), or None if `target` wasn't found or
    /// is the only pane.
    pub fn remove(&mut self, target: PaneId) -> Option<PaneId> {
        let Node::Split { a, b, .. } = self else { return None };
        let sibling = if matches!(**a, Node::Leaf(id) if id == target) {
            Some(std::mem::replace(&mut **b, Node::Leaf(0)))
        } else if matches!(**b, Node::Leaf(id) if id == target) {
            Some(std::mem::replace(&mut **a, Node::Leaf(0)))
        } else {
            None
        };
        match sibling {
            Some(node) => {
                let focus = node.first();
                *self = node;
                Some(focus)
            }
            None => a.remove(target).or_else(|| b.remove(target)),
        }
    }

    pub fn first(&self) -> PaneId {
        match self {
            Node::Leaf(id) => *id,
            Node::Split { a, .. } => a.first(),
        }
    }

    /// The panes in reading order: left to right, top to bottom.
    pub fn leaves(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<PaneId>) {
        match self {
            Node::Leaf(id) => out.push(*id),
            Node::Split { a, b, .. } => {
                a.collect(out);
                b.collect(out);
            }
        }
    }

    /// Trade the places of two panes; the splits stay as they are.
    pub fn swap(&mut self, x: PaneId, y: PaneId) {
        match self {
            Node::Leaf(id) if *id == x => *id = y,
            Node::Leaf(id) if *id == y => *id = x,
            Node::Leaf(_) => {}
            Node::Split { a, b, .. } => {
                a.swap(x, y);
                b.swap(x, y);
            }
        }
    }

    fn contains(&self, target: PaneId) -> bool {
        match self {
            Node::Leaf(id) => *id == target,
            Node::Split { a, b, .. } => a.contains(target) || b.contains(target),
        }
    }

    /// Lay the panes out in `r`, `gap` pixels apart.
    pub fn layout(&self, r: Rect, gap: f32) -> (Vec<(PaneId, Rect)>, Vec<Divider>) {
        let mut panes = Vec::new();
        let mut dividers = Vec::new();
        self.layout_into(r, gap, &mut Vec::new(), &mut panes, &mut dividers);
        (panes, dividers)
    }

    fn layout_into(&self, r: Rect, gap: f32, path: &mut Vec<bool>, panes: &mut Vec<(PaneId, Rect)>, dividers: &mut Vec<Divider>) {
        match self {
            Node::Leaf(id) => panes.push((*id, r)),
            Node::Split { dir, ratio, a, b } => {
                let (ra, gap_rect, rb) = match dir {
                    Dir::Right => {
                        let wa = ((r.w - gap) * ratio).round();
                        (
                            Rect { w: wa, ..r },
                            Rect { x: r.x + wa, w: gap, ..r },
                            Rect { x: r.x + wa + gap, w: r.w - wa - gap, ..r },
                        )
                    }
                    Dir::Down => {
                        let ha = ((r.h - gap) * ratio).round();
                        (
                            Rect { h: ha, ..r },
                            Rect { y: r.y + ha, h: gap, ..r },
                            Rect { y: r.y + ha + gap, h: r.h - ha - gap, ..r },
                        )
                    }
                };
                dividers.push(Divider { rect: gap_rect, dir: *dir, path: path.clone(), span: r });
                path.push(false);
                a.layout_into(ra, gap, path, panes, dividers);
                path.pop();
                path.push(true);
                b.layout_into(rb, gap, path, panes, dividers);
                path.pop();
            }
        }
    }

    /// Set the ratio of the split at `path`.
    pub fn set_ratio(&mut self, path: &[bool], value: f32) {
        match (self, path.split_first()) {
            (Node::Split { ratio, .. }, None) => *ratio = value.clamp(MIN_RATIO, 1.0 - MIN_RATIO),
            (Node::Split { a, b, .. }, Some((&second, rest))) => {
                if second { b.set_ratio(rest, value) } else { a.set_ratio(rest, value) }
            }
            _ => {}
        }
    }

    /// Move the nearest divider next to `target` toward an arrow direction.
    pub fn resize(&mut self, target: PaneId, toward: Toward, step: f32) -> bool {
        let Node::Split { dir, ratio, a, b } = self else { return false };
        let in_a = a.contains(target);
        if !in_a && !b.contains(target) {
            return false;
        }
        // The deepest matching split wins: try the child first.
        let inner = if in_a { a.resize(target, toward, step) } else { b.resize(target, toward, step) };
        if inner {
            return true;
        }
        let delta = match (*dir, toward) {
            (Dir::Right, Toward::Right) | (Dir::Down, Toward::Down) => step,
            (Dir::Right, Toward::Left) | (Dir::Down, Toward::Up) => -step,
            _ => return false,
        };
        *ratio = (*ratio + delta).clamp(MIN_RATIO, 1.0 - MIN_RATIO);
        true
    }
}

/// The pane next to `from` in an arrow direction: the closest one on that side that
/// overlaps it, preferring the most overlap.
pub fn neighbor(rects: &[(PaneId, Rect)], from: PaneId, toward: Toward) -> Option<PaneId> {
    let &(_, f) = rects.iter().find(|(id, _)| *id == from)?;
    let eps = 1.0;
    rects
        .iter()
        .filter(|(id, _)| *id != from)
        .filter_map(|&(id, r)| {
            let (dist, overlap) = match toward {
                Toward::Right => (r.x - (f.x + f.w), span_overlap(f.y, f.h, r.y, r.h)),
                Toward::Left => (f.x - (r.x + r.w), span_overlap(f.y, f.h, r.y, r.h)),
                Toward::Down => (r.y - (f.y + f.h), span_overlap(f.x, f.w, r.x, r.w)),
                Toward::Up => (f.y - (r.y + r.h), span_overlap(f.x, f.w, r.x, r.w)),
            };
            (dist >= -eps && overlap > 0.0).then_some((id, dist, overlap))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then(b.2.total_cmp(&a.2)))
        .map(|(id, ..)| id)
}

fn span_overlap(a: f32, alen: f32, b: f32, blen: f32) -> f32 {
    ((a + alen).min(b + blen) - a.max(b)).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect { x: 0.0, y: 0.0, w: 1000.0, h: 600.0 };

    #[test]
    fn split_layout_and_remove() {
        let mut t = Node::Leaf(1);
        assert!(t.split(1, 2, Dir::Right));
        assert!(t.split(2, 3, Dir::Down));
        assert_eq!(t.leaves(), [1, 2, 3]);
        t.swap(1, 3);
        assert_eq!(t.leaves(), [3, 2, 1]);
        t.swap(1, 3);
        let (panes, dividers) = t.layout(AREA, 10.0);
        assert_eq!(panes[0], (1, Rect { x: 0.0, y: 0.0, w: 495.0, h: 600.0 }));
        assert_eq!(panes[1].1, Rect { x: 505.0, y: 0.0, w: 495.0, h: 295.0 });
        assert_eq!(panes[2].1, Rect { x: 505.0, y: 305.0, w: 495.0, h: 295.0 });
        assert_eq!(dividers.len(), 2);
        assert_eq!(dividers[1].path, [true]);

        // Closing 2 gives its space to 3, which gets focus.
        assert_eq!(t.remove(2), Some(3));
        assert_eq!(t.leaves(), [1, 3]);
        assert_eq!(t.remove(1), Some(3));
        assert_eq!(t, Node::Leaf(3));
        assert_eq!(t.remove(3), None);
    }

    #[test]
    fn neighbors_and_resizing() {
        let mut t = Node::Leaf(1);
        t.split(1, 2, Dir::Right);
        t.split(2, 3, Dir::Down);
        let (panes, _) = t.layout(AREA, 10.0);
        assert_eq!(neighbor(&panes, 1, Toward::Right), Some(2));
        assert_eq!(neighbor(&panes, 3, Toward::Left), Some(1));
        assert_eq!(neighbor(&panes, 2, Toward::Down), Some(3));
        assert_eq!(neighbor(&panes, 3, Toward::Up), Some(2));
        assert_eq!(neighbor(&panes, 1, Toward::Left), None);

        // Pane 3 can only move the side-by-side divider left/right, and its own up/down.
        assert!(t.resize(3, Toward::Left, 0.1));
        assert!(t.resize(3, Toward::Up, 0.1));
        let Node::Split { ratio, b, .. } = &t else { panic!() };
        assert!((ratio - 0.4).abs() < 1e-6);
        assert!(matches!(**b, Node::Split { ratio, .. } if (ratio - 0.4).abs() < 1e-6));
        t.set_ratio(&[], 0.99);
        assert!(matches!(t, Node::Split { ratio, .. } if ratio == 0.9));
    }
}
